//! `owb convert` — any importer -> scan -> WAV and/or PNG.
//!
//! ```text
//! owb convert <input> [--wav out.wav] [--out out.png] [--fs 96000] [--fps 60]
//! [--frames K] [--res 1024] [--look scope|oracle]
//! [--profile NAME] [--fit margin]
//! ```
//!
//! Until this command existed only `<text>` could be turned into a scope picture
//! without hand-writing a graph JSON for `owb run`; every other importer was
//! reachable from the library but not from the shell. `convert` is the one-liner:
//!
//! 1. **Format by extension** (case-insensitive), through the `owb-import` entry
//! points — `.svg` -> `svg::import`, `.dxf` -> `dxf::import`,
//! `.gcode`/`.nc`/`.gco`/`.ngc` -> `gcode::import`, `.stl`/`.obj`/`.glb`/`.gltf`
//! -> `mesh::import` (with the extension it needs), `.png`/`.jpg`/`.jpeg`/
//! `.bmp` -> `raster::import`, `.csv` -> `waypoints::import`, `.param` ->
//! `parametric::from_spec`, `.txt` -> `text::hershey`. A file extension no
//! importer claims is a *usage* error
//! (exit 2): the command line names a format the tool cannot read, exactly
//! like an unknown `--look`.
//! 2. **Import** with [`ImportOptions::default`]. A missing/unreadable file or
//! an importer error is exit 1 with the importer's own message on stderr —
//! never a panic, and never a blank picture.
//! 3. **Screen orientation**: every importer emits `y` up (the frame's world
//! convention: `raster` flips its scanlines, `hershey` lays text on a
//! baseline), while the frame -> raster mapping in `owb_sim::beam` treats
//! `+y` as *down*. [`to_screen`] is that single reflection, the same one
//! `owb render` performs; a reflection is an isometry, so the scan budget,
//! visit order and seam are untouched.
//! 4. **Fit** into `[-1, 1]²` with `--fit` (fraction of the half-frame, default
//! [`FIT_MARGIN`]) via `owb_geom::fit::fit`.
//! 5. **Scan** `--frames K` frames (default [`DEFAULT_FRAMES`]) of
//! `n = round(fs / fps)` samples with `owb_scan::scan_plan` (once, the
//! geometry is steady) + `owb_scan::scan_with_plan` (per frame); frame `k` is
//! tagged `index = k`, `generation = 0`. The same guards as `owb render`
//! bound the work before anything is allocated: [`args::MAX_FRAME_SAMPLES`]
//! per frame and [`MAX_TOTAL_SAMPLES`] across the list (with a checked
//! multiply, so an absurd `--frames` is a usage error instead of a huge
//! allocation).
//! 6. **Write** `--wav` (24-bit stereo, left = X, right = Y, `crate::wav::write_wav`)
//! and/or `--out` (the last rendered frame: the photoreal CRT RGB PNG for
//! `--look scope` via `ScopeSim::with_look` + `render_rgb` + `save_png_rgb`,
//! the grayscale oracle raster for `--look oracle` via `ScopeSim::new` +
//! `render` + `save_png`). At least one output is required: a run that writes
//! nothing is a usage error, not a silent success. `--res` sizes the raster
//! for both looks (the look's own `res` field for the tube, the profile's for
//! the oracle) and `--profile` picks the analog preset.
//!
//! The summary line on stdout names the source, the stroke count, the frames,
//! the sample budget, the rate pair, the profile and every file written — the
//! same shape `owb render` prints, so a script can read either.
//!
//! Exit codes: `0` success, `2` bad command line, `1` I/O, import failure, empty
//! geometry or unknown profile. A stroke-less import (an empty CSV, a `.txt`
//! with nothing drawable, an SVG with no paths) is exit 1: the input was read
//! fine, there is simply nothing to scan.
//!
//! The helpers this module shares with the rest of the CLI (`Fail`, `Look`,
//! `frame_len`, the `--flag` parsers) live in [`crate::cmd::args`]; `to_screen`
//! and `total_samples` are still local copies of `owb render`'s, whose module is
//! private to the crate. The pipelines cannot drift silently:
//! `convert_text_matches_render_byte_for_byte` renders the same text through both
//! commands and requires identical PNG and WAV bytes.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use owb_core::frame::Frame;
use owb_core::geo::Geo;
use owb_geom::fit::fit;
use owb_import::text::hershey;
use owb_import::{ImportOptions, ImportResult};
use owb_scan::{scan_plan, scan_with_plan, ScanParams};
use owb_sim::{CrtLook, ScopeProfile, ScopeSim};

use crate::wav::write_wav;

use super::args::{
    frame_len, option_value, parse_frames, parse_margin, parse_rate, parse_res, parse_stream_rate,
    refuse_overwriting, Fail, Look,
};
use super::pipeline::{check_image, render_frame, save_frame};

/// Stream rate used when `--fs` is not given (the `ideal-dc` preset's rate).
const DEFAULT_FS: f64 = 96_000.0;

/// Frame rate used when `--fps` is not given.
const DEFAULT_FPS: f64 = 60.0;

/// Frames scanned when `--frames` is not given.
///
/// One frame is the whole picture for a static import: unlike `owb render`
/// (three frames, so the phosphor builds a steady trace on a short text), a
/// converted file has no exposure to build up and the caller asked for *a*
/// picture. Pass `--frames` for a longer exposure.
const DEFAULT_FRAMES: usize = 1;

/// Margin (fraction of the half-frame) kept free on every side by `geom::fit`
/// when `--fit` is not given.
const FIT_MARGIN: f64 = 0.08;

/// Raster edge used when `--res` is not given (the `CrtLook` default).
const DEFAULT_RES: u32 = 1024;

/// Upper bound on the whole frame list: `frames * n` samples (as `owb render`).
///
/// The frames are held in memory (the WAV writer and the simulator both read
/// them), so `2^23` samples — 67 MB of `f32` XY — is the honest ceiling.
const MAX_TOTAL_SAMPLES: u64 = 1 << 23;

/// Extensions `convert` accepts, as printed in usage and error messages.
const SUPPORTED_EXTENSIONS: [&str; 17] = [
    ".svg", ".dxf", ".gcode", ".nc", ".gco", ".ngc", ".stl", ".obj", ".glb", ".gltf", ".png",
    ".jpg", ".jpeg", ".bmp", ".csv", ".param", ".txt",
];

/// Usage text for `--help` and argument errors.
fn usage() -> &'static str {
    "usage: owb convert <input> [--wav <file.wav>] [--out <file.png>] [--fs <hz>]\n\
     \x20                 [--fps <hz>] [--frames K] [--res <px>] [--look <scope|oracle>]\n\
     \x20                 [--profile <name>] [--fit <margin>]\n\n\
     Imports a drawing and scans it into the virtual scope, picking the importer\n\
     by extension: .svg, .dxf, .gcode/.nc/.gco/.ngc, .stl/.obj/.glb/.gltf,\n\
     .png/.jpg/.jpeg/.bmp, .csv (waypoints), .param (a parametric curve spec line\n\
     like `lissajous a=2 b=3 phase=0 n=720`) and .txt (Hershey text). At least\n\
     one of --out / --wav is required.\n\n\
     options:\n  \
     <input>           file to convert (the extension picks the importer)\n  \
     --wav <file.wav>  write the scanned stream as a 24-bit stereo WAV (L = X, R = Y)\n  \
     --out <file.png>  render the last frame: RGB CRT look, or the gray oracle raster\n  \
     --fs <hz>         stream rate of the scanned frames, default 96000\n  \
     --fps <hz>        frame rate, gives n = round(fs / fps) samples, default 60\n  \
     --frames <K>      frames to scan and render, default 1\n  \
     --res <px>        raster edge of the PNG, default 1024 (max 4096)\n  \
     --look <name>     scope (photoreal RGB, default) or oracle (grayscale)\n  \
     --profile <name>  scope preset, default ideal-dc\n  \
     --fit <margin>    margin kept free on every side, 0..1, default 0.08"
}

/// Which importer a file goes through (`--` the extension table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// `.svg` — `owb_import::svg`.
    Svg,
    /// `.dxf` — `owb_import::dxf`.
    Dxf,
    /// `.gcode` / `.nc` / `.gco` / `.ngc` — `owb_import::gcode`.
    Gcode,
    /// `.stl` / `.obj` / `.glb` / `.gltf` — `owb_import::mesh`, carrying the
    /// extension the importer needs to pick its parser.
    Mesh(&'static str),
    /// `.png` / `.jpg` / `.jpeg` / `.bmp` — `owb_import::raster`.
    Raster,
    /// `.csv` — `owb_import::waypoints`.
    Waypoints,
    /// `.param` — `owb_import::parametric::from_spec`: a one-line curve spec
    /// (`lissajous|harmonograph|superformula` + `key=value` pairs), the same text
    /// the `import-parametric` graph node carries.
    Parametric,
    /// `.txt` — `owb_import::text::hershey`.
    Text,
}

impl Kind {
    /// The importer for a file extension (with or without a dot, any case).
    fn from_extension(ext: &str) -> Option<Self> {
        let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        match ext.as_str() {
            "svg" => Some(Self::Svg),
            "dxf" => Some(Self::Dxf),
            "gcode" | "nc" | "gco" | "ngc" => Some(Self::Gcode),
            "stl" => Some(Self::Mesh("stl")),
            "obj" => Some(Self::Mesh("obj")),
            "glb" => Some(Self::Mesh("glb")),
            "gltf" => Some(Self::Mesh("gltf")),
            "png" | "jpg" | "jpeg" | "bmp" => Some(Self::Raster),
            "csv" => Some(Self::Waypoints),
            "param" => Some(Self::Parametric),
            "txt" => Some(Self::Text),
            _ => None,
        }
    }

    /// The importer for a path; an unknown or missing extension is a usage error.
    fn of_path(path: &Path) -> Result<Self, Fail> {
        let shown = path.display();
        let list = SUPPORTED_EXTENSIONS.join(", ");
        match path.extension().and_then(|e| e.to_str()) {
            Some(ext) => Self::from_extension(ext).ok_or_else(|| {
                Fail::usage(format!(
                    "unsupported input {shown}: extension {ext:?} is not one of {list}"
                ))
            }),
            None => Err(Fail::usage(format!(
                "cannot tell the format of {shown}: no file extension (expected one of {list})"
            ))),
        }
    }

    /// Short family name for the summary line.
    fn label(self) -> &'static str {
        match self {
            Self::Svg => "svg",
            Self::Dxf => "dxf",
            Self::Gcode => "gcode",
            Self::Mesh(_) => "mesh",
            Self::Raster => "raster",
            Self::Waypoints => "csv",
            Self::Parametric => "parametric",
            Self::Text => "text",
        }
    }

    /// `label` plus the concrete mesh format, for the summary line.
    fn describe(self) -> String {
        match self {
            Self::Mesh(ext) => format!("mesh ({ext})"),
            other => other.label().to_string(),
        }
    }
}

/// Run the importer `kind` names on the file's bytes.
///
/// This is the whole format table in one place: every arm is a direct call into
/// `owb-import`, so an importer's own diagnostics reach the user unchanged.
fn import(kind: Kind, bytes: &[u8], opts: &ImportOptions) -> ImportResult {
    match kind {
        Kind::Svg => owb_import::svg::import(bytes, opts),
        Kind::Dxf => owb_import::dxf::import(bytes, opts),
        Kind::Gcode => owb_import::gcode::import(bytes, opts),
        Kind::Mesh(ext) => owb_import::mesh::import(bytes, ext, opts),
        Kind::Raster => owb_import::raster::import(bytes, opts),
        Kind::Waypoints => owb_import::waypoints::import(bytes, opts),
        // A `.param` file *is* the curve spec: one line, decoded lossily so an odd
        // encoding cannot panic, parsed by the same grammar the graph node uses.
        Kind::Parametric => owb_import::parametric::from_spec(&String::from_utf8_lossy(bytes)),
        // A text file is its own drawing: the bytes are the `--text` string,
        // decoded lossily so an odd encoding cannot panic.
        Kind::Text => hershey(&String::from_utf8_lossy(bytes), opts),
    }
}

/// Parsed command line.
struct Args {
    input: PathBuf,
    /// Importer chosen from the input's extension.
    kind: Kind,
    fs: f64,
    fps: f64,
    frames: usize,
    /// Raster edge of the PNG (`--res`).
    res: u32,
    look: Look,
    profile: String,
    /// `--fit`: margin on every side, a fraction of the half-frame.
    margin: f64,
    /// `--wav`: 24-bit stereo stream of the scanned frames.
    wav: Option<PathBuf>,
    /// `--out`: the last rendered frame.
    out: Option<PathBuf>,
}

fn parse_args(args: &[String]) -> Result<Args, Fail> {
    let mut input: Option<PathBuf> = None;
    let mut fs = DEFAULT_FS;
    let mut fps = DEFAULT_FPS;
    let mut frames = DEFAULT_FRAMES;
    let mut res = DEFAULT_RES;
    let mut look = Look::Scope;
    let mut profile: Option<String> = None;
    let mut margin = FIT_MARGIN;
    let mut wav: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let raw = args[i].clone();
        i += 1;
        // `--name=value` splits into flag + inline value; a bare word that
        // happens to contain '=' is not a long option and is left whole.
        let (flag, inline) = match raw.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (raw.clone(), None),
        };

        match flag.as_str() {
            "--fs" => {
                let v = option_value(args, &mut i, inline, "--fs")?;
                fs = parse_stream_rate(&v, "--fs")?;
            }
            "--fps" => {
                let v = option_value(args, &mut i, inline, "--fps")?;
                fps = parse_rate(&v, "--fps")?;
            }
            "--frames" => {
                let v = option_value(args, &mut i, inline, "--frames")?;
                frames = parse_frames(&v)?;
            }
            "--res" => {
                let v = option_value(args, &mut i, inline, "--res")?;
                res = parse_res(&v)?;
            }
            "--look" => {
                let v = option_value(args, &mut i, inline, "--look")?;
                look = Look::parse(&v)?;
            }
            "--profile" => profile = Some(option_value(args, &mut i, inline, "--profile")?),
            "--fit" => {
                let v = option_value(args, &mut i, inline, "--fit")?;
                margin = parse_margin(&v)?;
            }
            "--wav" => wav = Some(PathBuf::from(option_value(args, &mut i, inline, "--wav")?)),
            "--out" => out = Some(PathBuf::from(option_value(args, &mut i, inline, "--out")?)),
            other if other.len() > 1 && other.starts_with('-') => {
                return Err(Fail::usage(format!("unknown option {other:?}")));
            }
            _ => {
                if input.is_some() {
                    return Err(Fail::usage(format!("unexpected extra argument {raw:?}")));
                }
                input = Some(PathBuf::from(raw));
            }
        }
    }

    let input = match input {
        Some(p) if p.as_os_str().is_empty() => {
            return Err(Fail::usage("<input> must not be empty"));
        }
        Some(p) => p,
        None => return Err(Fail::usage("missing <input>")),
    };
    let out = match out {
        Some(p) if p.as_os_str().is_empty() => return Err(Fail::usage("--out must not be empty")),
        other => other,
    };
    let wav = match wav {
        Some(p) if p.as_os_str().is_empty() => return Err(Fail::usage("--wav must not be empty")),
        other => other,
    };
    if out.is_none() && wav.is_none() {
        return Err(Fail::usage(
            "nothing to write: give --out <file.png> and/or --wav <file.wav>",
        ));
    }
    // An output equal to the input would replace the source with the result and exit 0
    // (issue #60); refuse before the read.
    refuse_overwriting(
        &input,
        &[("--out", out.as_deref()), ("--wav", wav.as_deref())],
    )?;

    Ok(Args {
        kind: Kind::of_path(&input)?,
        input,
        fs,
        fps,
        frames,
        res,
        look,
        profile: profile.unwrap_or_else(|| ScopeProfile::ideal_dc().name),
        margin,
        wav,
        out,
    })
}

/// Total samples in `frames` frames of `n`, range-checked before anything is
/// allocated (the `owb render` guard, `checked_mul` included: a silly `--frames`
/// must not wrap mod 2^64 into a value that slips under the budget and then
/// reaches `Vec::with_capacity` as a huge request).
fn total_samples(frames: usize, n: u32) -> Result<u64, Fail> {
    let total = (frames as u64).checked_mul(u64::from(n)).ok_or_else(|| {
        Fail::usage(format!(
            "--frames {frames} x {n} samples per frame overflows a u64 sample count"
        ))
    })?;
    if total > MAX_TOTAL_SAMPLES {
        return Err(Fail::usage(format!(
            "--frames {frames} x {n} samples per frame = {total} samples (limit {MAX_TOTAL_SAMPLES})"
        )));
    }
    Ok(total)
}

/// Reflect the fitted geometry into the frame's screen orientation (`y` down).
///
/// Identical to `owb render`'s helper (whose module-private copy this command
/// cannot reach): every importer emits `y` up, `owb_sim::beam` deposits at
/// `row = (y * 0.5 + 0.5) * (res - 1)` with row 0 at the top of the PNG, and
/// `owb_scan` copies XY through untouched — so the one conversion between the
/// two conventions belongs here, at the import -> frame boundary. Without it
/// every picture comes out mirrored top-to-bottom.
///
/// A reflection is an isometry: `x`, `z`, ids, weights, groups and the `closed`
/// flag are untouched, so the scan budget, visit order and seam behave exactly
/// as they would on the unreflected geometry, and the WAV carries the same
/// screen-space samples as the PNG.
///
/// If `owb_sim::beam` ever switches to a `y`-up raster, delete this call rather
/// than leaving two flips in the chain.
fn to_screen(geo: &Geo) -> Geo {
    let mut out = geo.clone();
    for stroke in &mut out.strokes {
        for p in &mut stroke.pts {
            p[1] = -p[1];
        }
    }
    out.bump();
    out
}

/// Scan `count` copies of a steady geometry: frame `k` carries `index = k`,
/// `generation = 0` (the import is static, so only the index differs).
///
/// The plan (order, allocation, blank split) does not depend on `k`, so it is
/// built once and every frame is emitted from it: `scan_plan` + `scan_with_plan`
/// instead of a `scan_frame` per frame. `geo` and `params` are fixed for the
/// whole loop, so no plan key changes between frames.
fn scan_frames(geo: &Geo, n: u32, fs: f64, count: usize) -> Vec<Frame> {
    let params = ScanParams::new(n, fs);
    let plan = scan_plan(geo, &params);
    let mut frames = Vec::with_capacity(count);
    for k in 0..count as u64 {
        frames.push(scan_with_plan(geo, &params, &plan, k, 0));
    }
    frames
}

/// What a successful run did; printed as a single line.
#[derive(Debug)]
struct Summary {
    /// Importer family, e.g. `svg` or `mesh (stl)`.
    kind: String,
    /// The file that was converted.
    input: PathBuf,
    /// Strokes the importer produced (before scanning).
    strokes: usize,
    /// Frames scanned and rendered.
    frames: usize,
    /// Samples per frame, `n = round(fs / fps)`.
    frame_len: u32,
    /// Stream rate of the scanned frames.
    fs: f64,
    /// Frame rate, `n = round(fs / fps)`.
    fps: f64,
    profile: String,
    /// Raster edge of the written PNG (the simulator's own `res`).
    res: u32,
    /// PNG written, if `--out` was given.
    out: Option<PathBuf>,
    /// WAV written, if `--wav` was given.
    wav: Option<PathBuf>,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "owb convert: {} {} ({} stroke{}) -> {} frame{} of {} samples @ {} Hz / {} fps, \
             profile {} -> ",
            self.kind,
            self.input.display(),
            self.strokes,
            if self.strokes == 1 { "" } else { "s" },
            self.frames,
            if self.frames == 1 { "" } else { "s" },
            self.frame_len,
            self.fs,
            self.fps,
            self.profile,
        )?;
        let mut written: Vec<String> = Vec::new();
        if let Some(out) = &self.out {
            written.push(format!("{} ({}x{})", out.display(), self.res, self.res));
        }
        if let Some(wav) = &self.wav {
            written.push(wav.display().to_string());
        }
        write!(f, "{}", written.join(" + "))
    }
}

/// Do the work; `Err` carries the exit code and the message.
fn execute(args: &[String]) -> Result<Summary, Fail> {
    let args = parse_args(args)?;

    let mut profile = match ScopeProfile::by_name(&args.profile) {
        Some(p) => p,
        None => {
            let known: Vec<String> = ScopeProfile::presets()
                .into_iter()
                .map(|p| p.name)
                .collect();
            return Err(Fail::failed(format!(
                "unknown profile {:?}; known profiles: {}",
                args.profile,
                known.join(", ")
            )));
        }
    };

    let n = frame_len(args.fs, args.fps, "stream")?;
    // The budget is checked before the first allocation: a `--frames` count that
    // overflows `frames * n` must be a usage error, never an allocation request
    // that aborts the process.
    total_samples(args.frames, n)?;

    // 1-3. File -> strokes -> screen space. The read and the parse are the only
    // places a user's file can reach this command, and both failures are exit 1
    // with the source's own words.
    let bytes = fs::read(&args.input)
        .map_err(|e| Fail::failed(format!("cannot read {}: {e}", args.input.display())))?;
    let geo = import(args.kind, &bytes, &ImportOptions::default())
        .map_err(|e| Fail::failed(format!("cannot import {}: {e}", args.input.display())))?;
    if geo.is_empty() {
        return Err(Fail::failed(format!(
            "{} holds no geometry: the {} importer produced no strokes, nothing to scan",
            args.input.display(),
            args.kind.describe()
        )));
    }
    let fitted = to_screen(&fit(&geo, args.margin));
    let strokes = fitted.strokes.len();

    // 4. One frame per index; the import is static, so only `index` differs.
    let frames = scan_frames(&fitted, n, args.fs, args.frames);

    // 5. Optional WAV of the exact stream the scope is about to play.
    if let Some(wav) = &args.wav {
        write_wav(wav, &frames, args.fs)
            .map_err(|e| Fail::failed(format!("cannot write {}: {e}", wav.display())))?;
    }

    // 6. Optional PNG. The scan ran at `args.fs`, so the profile derives its
    // filters and the beam `dt` from that rate; `--res` sizes the raster of both
    // looks (the look owns the tube's, the profile owns the oracle's).
    profile.fs = args.fs;
    profile.res = args.res;
    let mut sim = match args.look {
        Look::Scope => {
            let mut look = CrtLook::default();
            look.res = args.res;
            ScopeSim::with_look(&profile, look)
        }
        Look::Oracle => ScopeSim::new(&profile),
    };

    if let Some(out) = &args.out {
        // The phosphor accumulates across frames, so the last one carries the
        // whole exposure — the same convention as `owb render --frames`.
        let mut image = Vec::new();
        for frame in &frames {
            image = render_frame(&mut sim, frame, args.look);
        }
        // `save_png` / `save_png_rgb` assert the buffer size; fail as an error
        // instead of a panic.
        check_image(&image, sim.res, args.look)?;
        save_frame(out, sim.res, args.look, &image)?;
    }

    Ok(Summary {
        kind: args.kind.describe(),
        input: args.input,
        strokes,
        frames: frames.len(),
        frame_len: n,
        fs: args.fs,
        fps: args.fps,
        profile: profile.name,
        res: sim.res,
        out: args.out,
        wav: args.wav,
    })
}

pub fn run(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    match execute(args) {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(fail) => {
            eprintln!("owb convert: {}", fail.msg);
            if fail.code == 2 {
                eprintln!("{}", usage());
            }
            ExitCode::from(fail.code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hound::{SampleFormat, WavReader};
    use owb_scan::scan_frame;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// `\x89PNG\r\n\x1a\n`.
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

    /// A tiny CSV trajectory: one header line (skipped by the importer) and a
    /// square walked point by point.
    const CSV: &str = "# waypoints\nx,y\n0,0\n10,0\n10,10\n0,10\n";

    /// A tiny SVG: one closed, stroked square. `fill="none"` keeps it a pure
    /// outline, which is what the beam draws.
    const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
  <path d="M10 10 L90 10 L90 90 L10 90 Z" fill="none" stroke="#000" stroke-width="2"/>
</svg>
"##;

    /// The committed `.param` fixture (repo `tests/data/parametric/lissajous.param`):
    /// one spec line, `lissajous a=2 b=3 phase=0 n=720`.
    const PARAM_FIXTURE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/data/parametric/lissajous.param"
    );

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// Temp files named with the process id, removed when the guard drops.
    struct Scratch {
        base: String,
        paths: Vec<PathBuf>,
    }

    impl Scratch {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            Self {
                base: format!("owb-cli-convert-{}-{seq}-{tag}", std::process::id()),
                paths: Vec::new(),
            }
        }

        /// A fresh unique path with `ext`, registered for cleanup.
        fn path(&mut self, ext: &str) -> PathBuf {
            let mut p = std::env::temp_dir();
            p.push(format!("{}-{}.{ext}", self.base, self.paths.len()));
            self.paths.push(p.clone());
            p
        }

        /// A fresh unique directory, registered for cleanup. A path that names a
        /// directory is how the I/O-failure tests make a write fail.
        fn dir(&mut self) -> PathBuf {
            let mut p = std::env::temp_dir();
            p.push(format!("{}-dir-{}", self.base, self.paths.len()));
            std::fs::create_dir_all(&p).expect("create scratch dir");
            self.paths.push(p.clone());
            p
        }

        /// A scratch file with `ext` holding `body`.
        fn file(&mut self, ext: &str, body: &str) -> PathBuf {
            let p = self.path(ext);
            std::fs::write(&p, body)
                .unwrap_or_else(|e| panic!("cannot write {}: {e}", p.display()));
            p
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            for p in &self.paths {
                let _ = std::fs::remove_file(p);
                let _ = std::fs::remove_dir(p);
            }
        }
    }

    /// `run`/`execute` take `&[String]`; keep the call sites readable.
    fn args(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    /// Std has no `PartialEq` for `ExitCode`, so compare the platform rendering.
    fn assert_exit(code: ExitCode, want: u8) {
        assert_eq!(
            format!("{code:?}"),
            format!("{:?}", ExitCode::from(want)),
            "expected exit code {want}, got {code:?}"
        );
    }

    /// Read a written PNG and check its signature; returns the bytes.
    fn read_png(path: &Path) -> Vec<u8> {
        let bytes = std::fs::read(path)
            .unwrap_or_else(|e| panic!("{} is not readable: {e}", path.display()));
        assert!(
            bytes.len() >= 33,
            "{} is too short to be a PNG ({} bytes)",
            path.display(),
            bytes.len()
        );
        assert_eq!(
            &bytes[..8],
            &PNG_MAGIC,
            "{} does not start with the PNG signature",
            path.display()
        );
        assert_eq!(
            &bytes[12..16],
            b"IHDR",
            "{}: first chunk must be IHDR",
            path.display()
        );
        bytes
    }

    /// Width/height from the IHDR chunk.
    fn png_size(bytes: &[u8]) -> (u32, u32) {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        (w, h)
    }

    /// Colour type from the IHDR chunk (byte 25): 0 = gray, 2 = RGB.
    fn png_color_type(bytes: &[u8]) -> u8 {
        bytes[25]
    }

    /// The import -> fit -> screen half of `execute`, for the tests that assert
    /// on geometry rather than on a picture.
    fn prepare(kind: Kind, bytes: &[u8], margin: f64) -> Result<Geo, String> {
        let geo = import(kind, bytes, &ImportOptions::default()).map_err(|e| e.to_string())?;
        Ok(to_screen(&fit(&geo, margin)))
    }

    #[test]
    fn convert_detects_the_importer_by_extension() {
        let cases: [(&str, Kind); 17] = [
            ("svg", Kind::Svg),
            ("SVG", Kind::Svg),
            (".svg", Kind::Svg),
            ("dxf", Kind::Dxf),
            ("gcode", Kind::Gcode),
            ("nc", Kind::Gcode),
            ("gco", Kind::Gcode),
            ("ngc", Kind::Gcode),
            ("stl", Kind::Mesh("stl")),
            ("obj", Kind::Mesh("obj")),
            ("glb", Kind::Mesh("glb")),
            ("gltf", Kind::Mesh("gltf")),
            ("png", Kind::Raster),
            ("JPEG", Kind::Raster),
            ("csv", Kind::Waypoints),
            ("param", Kind::Parametric),
            ("txt", Kind::Text),
        ];
        for (ext, want) in cases {
            assert_eq!(
                Kind::from_extension(ext),
                Some(want),
                "extension {ext:?} must map to {want:?}"
            );
        }
        // `.bmp` and a mixed-case long extension, the shapes the table hides.
        assert_eq!(Kind::from_extension("bmp"), Some(Kind::Raster));
        assert_eq!(Kind::from_extension("GCode"), Some(Kind::Gcode));

        // Unknown and empty extensions are *not* a format: usage error, exit 2.
        for ext in ["xyz", "", "sv", "svgz", "json"] {
            assert_eq!(Kind::from_extension(ext), None, "{ext:?} is not a format");
        }
    }

    #[test]
    fn convert_extension_table_covers_the_importer_registry() {
        // Every extension `owb_import::importer_for` knows must also be a
        // `convert` format, so the CLI never lags the registry.
        for ext in [
            "svg", "dxf", "gcode", "nc", "stl", "obj", "glb", "png", "jpg", "jpeg", "csv",
        ] {
            assert!(
                owb_import::importer_for(ext).is_some(),
                "registry no longer knows {ext:?}: update this table"
            );
            assert!(
                Kind::from_extension(ext).is_some(),
                "{ext:?} is known to the registry but missing from convert"
            );
        }
    }

    #[test]
    fn convert_csv_waypoints_writes_wav_and_png() {
        let mut scratch = Scratch::new("csv");
        let input = scratch.file("csv", CSV);
        let out = scratch.path("png");
        let wav = scratch.path("wav");

        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("a CSV waypoint list must convert");

        assert_eq!(summary.kind, "csv", "the summary names the importer");
        assert_eq!(summary.input, input);
        assert_eq!(summary.strokes, 1, "one waypoint polyline -> one stroke");
        assert_eq!(summary.frames, 1, "--frames defaults to 1 for convert");
        assert_eq!(summary.frame_len, 1600, "n = round(96000 / 60)");
        assert_eq!(summary.res, 1024, "--res defaults to 1024");
        assert_eq!(summary.to_string().lines().count(), 1, "one summary line");
        assert!(summary.to_string().contains("1 frame of 1600 samples"));
        assert!(summary.to_string().contains(&out.display().to_string()));

        let bytes = read_png(&out);
        assert_eq!(png_size(&bytes), (1024, 1024));
        assert_eq!(
            png_color_type(&bytes),
            2,
            "the default --look scope writes an RGB PNG"
        );
        assert!(
            bytes.len() > 4_000,
            "the PNG must carry drawn ink, got {} bytes",
            bytes.len()
        );

        let reader = WavReader::open(&wav).expect("the written WAV must open");
        let spec = reader.spec();
        assert_eq!(spec.channels, 2, "stereo, left = X, right = Y");
        assert_eq!(spec.bits_per_sample, 24, "24-bit PCM");
        assert_eq!(spec.sample_format, SampleFormat::Int, "integer PCM");
        assert_eq!(spec.sample_rate, 96_000, "the --fs default");
        assert_eq!(
            reader.len() as u64,
            1600 * 2,
            "frames * n * channels for one frame"
        );
    }

    #[test]
    fn convert_svg_writes_a_picture_and_keeps_the_frame_contract() {
        let mut scratch = Scratch::new("svg");
        let input = scratch.file("svg", SVG);
        let out = scratch.path("png");

        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--frames",
            "2",
            "--fps",
            "120",
            "--fs",
            "48000",
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("an SVG outline must convert");

        assert_eq!(summary.kind, "svg");
        assert!(summary.strokes > 0, "the square must import as strokes");
        assert_eq!(summary.frames, 2);
        assert_eq!(summary.frame_len, 400, "n = round(48000 / 120)");
        assert_eq!(summary.wav, None, "no --wav, no WAV");
        read_png(&out);
    }

    #[test]
    fn convert_param_fixture_round_trips_to_wav_and_png_deterministically() {
        let mut scratch = Scratch::new("param");
        let input = Path::new(PARAM_FIXTURE);
        let body = std::fs::read_to_string(input).expect("the committed .param fixture reads");
        assert_eq!(
            body.trim(),
            "lissajous a=2 b=3 phase=0 n=720",
            "the fixture holds exactly the documented spec line"
        );
        assert!(
            SUPPORTED_EXTENSIONS.contains(&".param"),
            ".param is an advertised format"
        );

        let (png_a, wav_a) = (scratch.path("png"), scratch.path("wav"));
        let run_once = |png: &Path, wav: &Path| {
            execute(&args(&[
                input.to_str().expect("fixture path is utf-8"),
                "--res",
                "64",
                "--out",
                png.to_str().unwrap(),
                "--wav",
                wav.to_str().unwrap(),
            ]))
            .expect("a .param spec must convert")
        };

        let (png_b, wav_b) = (scratch.path("png"), scratch.path("wav"));
        let summary = run_once(&png_a, &wav_a);
        assert_eq!(summary.kind, "parametric", "the summary names the importer");
        assert_eq!(summary.strokes, 1, "one one-stroke curve");
        assert_eq!(summary.frames, 1, "--frames still defaults to 1");
        assert_eq!(summary.frame_len, 1600, "n = round(96000 / 60)");
        assert_eq!(summary.res, 64, "--res sized the raster");

        let first_png = read_png(&png_a);
        assert_eq!(png_size(&first_png), (64, 64));
        assert_eq!(
            png_color_type(&first_png),
            2,
            "the default --look scope writes an RGB PNG"
        );

        let reader = WavReader::open(&wav_a).expect("the written WAV must open");
        assert_eq!(reader.spec().sample_rate, 96_000, "the --fs default");
        assert_eq!(reader.len() as u64, 1600 * 2, "frames * n * channels");

        // A second, identical run writes the same bytes: the generator is pure and the
        // scanner is deterministic, so `.param` conversion is reproducible.
        run_once(&png_b, &wav_b);
        assert_eq!(
            first_png,
            std::fs::read(&png_b).expect("read the second PNG"),
            "the second render must be byte-identical"
        );
        let first_wav = std::fs::read(&wav_a).expect("read the first WAV");
        assert_eq!(
            first_wav,
            std::fs::read(&wav_b).expect("read the second WAV"),
            "the second WAV must be byte-identical"
        );

        // The frame is the documented generator call, carried through the same
        // import -> fit -> screen path the csv/svg tests use.
        let geo = prepare(Kind::Parametric, body.as_bytes(), FIT_MARGIN).expect("import the spec");
        let expected = to_screen(&fit(
            &owb_import::parametric::lissajous(2.0, 3.0, 0.0, 720),
            FIT_MARGIN,
        ));
        assert_eq!(
            geo, expected,
            "convert must import exactly the documented generator call"
        );
        let frame = scan_frame(&geo, &ScanParams::new(1600, DEFAULT_FS), 0, 0);
        assert_eq!(frame.xy.len(), 2 * 1600, "interleaved x/y, 2 * n");
        assert!(
            frame.xy.iter().any(|&v| v != 0.0),
            "the curve leaves ink on the frame"
        );
    }

    #[test]
    fn scan_frames_planned_loop_equals_a_scan_frame_per_index() {
        // #57: `scan_frames` builds one plan for the steady geometry and emits
        // every frame from it. That must stay frame-for-frame identical to a
        // `scan_frame` per index, which is what the loop did before.
        let geo = to_screen(&fit(
            &owb_import::parametric::lissajous(2.0, 3.0, 0.0, 720),
            FIT_MARGIN,
        ));
        let planned = scan_frames(&geo, 1600, DEFAULT_FS, 3);
        assert_eq!(planned.len(), 3, "one frame per requested index");
        for (k, frame) in planned.iter().enumerate() {
            let params = ScanParams::new(1600, DEFAULT_FS);
            assert_eq!(
                *frame,
                scan_frame(&geo, &params, k as u64, 0),
                "frame {k} must equal the per-frame scan"
            );
            assert_eq!(frame.index, k as u64, "frame k carries index k");
            assert_eq!(frame.generation, 0, "a static import is generation 0");
        }
        // The plan is frame-independent: the sample stream is the same for every
        // index, only the `index` tag differs (the seam/phase work lives in the
        // project engine, not here).
        assert_eq!(
            planned[0].xy, planned[1].xy,
            "the planned stream must not depend on the frame index"
        );
        assert_ne!(
            planned[0].index, planned[1].index,
            "frames must still be tagged with their own index"
        );
    }

    #[test]
    fn convert_bad_param_spec_is_exit_1_with_the_parser_message() {
        let mut scratch = Scratch::new("bad-param");
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();

        for (what, body, needle) in [
            ("unknown generator", "spiral n=10\n", "spiral"),
            ("unknown key", "lissajous radius=2\n", "radius"),
            ("not a number", "lissajous a=wide\n", "number"),
            ("empty spec", "", "empty spec"),
        ] {
            let input = scratch.file("param", body);
            let argv = args(&[input.to_str().unwrap(), "--out", &o]);
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 1, "{what} is an exit-1 failure: {fail:?}");
            assert!(
                fail.msg.contains("cannot import"),
                "{what}: message names the failed step: {}",
                fail.msg
            );
            assert!(
                fail.msg.contains(needle),
                "{what}: the parser's own words reach the user: {}",
                fail.msg
            );
            assert_exit(run(&argv), 1);
        }
        assert!(!out.exists(), "a bad spec must not write a PNG");
    }

    #[test]
    fn convert_wav_only_and_png_only_both_work() {
        let mut scratch = Scratch::new("one-output");
        let input = scratch.file("txt", "HI");
        let out = scratch.path("png");
        let wav = scratch.path("wav");

        let only_wav = execute(&args(&[
            input.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("--wav alone is a complete request");
        assert_eq!(only_wav.out, None);
        assert_eq!(only_wav.wav.as_deref(), Some(wav.as_path()));
        assert!(
            WavReader::open(&wav).is_ok(),
            "the WAV must be written without a PNG"
        );
        assert!(!out.exists());

        let only_png = execute(&args(&[
            input.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("--out alone is a complete request");
        assert_eq!(only_png.wav, None);
        assert_eq!(only_png.out.as_deref(), Some(out.as_path()));
        read_png(&out);
    }

    #[test]
    fn convert_missing_out_and_wav_is_a_usage_error() {
        let mut scratch = Scratch::new("no-output");
        let input = scratch.file("csv", CSV);
        let i = input.to_str().unwrap().to_string();

        let argv = args(&[&i]);
        let fail = execute(&argv).expect_err("no output requested must be refused");
        assert_eq!(fail.code, 2, "a run that writes nothing is a usage error");
        assert!(
            fail.msg.contains("--out") && fail.msg.contains("--wav"),
            "message names both outputs: {}",
            fail.msg
        );
        assert_exit(run(&argv), 2);

        // Empty output paths are refused too, not turned into directories.
        for flag in ["--out", "--wav"] {
            let argv = args(&[&i, flag, ""]);
            let fail = execute(&argv).expect_err("an empty output path must be refused");
            assert_eq!(fail.code, 2, "{flag} \"\": {fail:?}");
            assert_exit(run(&argv), 2);
        }
    }

    #[test]
    fn convert_unknown_extension_is_exit_2() {
        let mut scratch = Scratch::new("extension");
        let input = scratch.file("xyz", "1,2\n");
        let i = input.to_str().unwrap().to_string();
        let out = scratch.path("png");

        let argv = args(&[&i, "--out", out.to_str().unwrap()]);
        let fail = execute(&argv).expect_err("an unclaimed extension must be a usage error");
        assert_eq!(fail.code, 2, "unknown extension: {fail:?}");
        assert!(
            fail.msg.contains(".svg") && fail.msg.contains(".csv"),
            "message lists the formats: {}",
            fail.msg
        );
        assert_exit(run(&argv), 2);
        assert!(!out.exists());

        // A file with no extension at all is the same mistake.
        let mut bare = std::env::temp_dir();
        bare.push(format!("{}-noext", scratch.base));
        std::fs::write(&bare, "1,2\n").expect("write bare file");
        scratch.paths.push(bare.clone());
        let fail = execute(&args(&[
            bare.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect_err("a missing extension must be a usage error");
        assert_eq!(fail.code, 2);
        assert!(
            fail.msg.contains("no file extension"),
            "message explains the missing extension: {}",
            fail.msg
        );
    }

    #[test]
    fn convert_empty_import_is_exit_1_not_a_blank_picture() {
        let mut scratch = Scratch::new("empty");
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();

        let cases = [
            ("header-only csv", scratch.file("csv", "x,y\n")),
            ("empty csv", scratch.file("csv", "")),
            ("undrawable text", scratch.file("txt", " \n\t")),
        ];
        for (what, input) in cases {
            let argv = args(&[input.to_str().unwrap(), "--out", &o]);
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 1, "{what} is an exit-1 failure: {fail:?}");
            assert!(
                fail.msg.contains("no geometry"),
                "{what}: message explains the empty import: {}",
                fail.msg
            );
            assert_exit(run(&argv), 1);
        }
        assert!(!out.exists(), "an empty import must not write a PNG");
    }

    #[test]
    fn convert_failed_import_is_exit_1_not_panic() {
        let mut scratch = Scratch::new("bad-import");
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();

        let cases = [
            (
                "malformed svg",
                scratch.file("svg", "<svg><path d=\"M0 0 L"),
            ),
            ("malformed csv", scratch.file("csv", "0,0\n1,0\n1,oops\n")),
            ("malformed dxf", scratch.file("dxf", "not a dxf at all\n")),
            ("empty gcode", scratch.file("gcode", "hello world\n")),
        ];
        for (what, input) in cases {
            let argv = args(&[input.to_str().unwrap(), "--out", &o]);
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 1, "{what} is an exit-1 failure: {fail:?}");
            assert!(
                fail.msg.contains("cannot import"),
                "{what}: message names the failed step: {}",
                fail.msg
            );
            assert_exit(run(&argv), 1);
        }
        assert!(!out.exists(), "a failed import must not write a PNG");
    }

    #[test]
    fn convert_missing_input_file_is_exit_1() {
        let mut scratch = Scratch::new("missing");
        let missing = scratch.path("svg");
        let out = scratch.path("png");

        let argv = args(&[missing.to_str().unwrap(), "--out", out.to_str().unwrap()]);
        let fail = execute(&argv).expect_err("a missing file must be an error");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("cannot read") && fail.msg.contains("svg"),
            "message names the file: {}",
            fail.msg
        );
        assert_exit(run(&argv), 1);
        assert!(!out.exists());
    }

    #[test]
    fn convert_defaults_are_96k_60fps_one_frame_ideal_dc() {
        let mut scratch = Scratch::new("defaults");
        let input = scratch.file("csv", CSV);
        let out = scratch.path("png");

        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("the defaults must convert");

        assert_eq!(summary.fs, 96_000.0, "--fs defaults to 96000");
        assert_eq!(summary.fps, 60.0, "--fps defaults to 60");
        assert_eq!(summary.frame_len, 1600, "n = round(96000 / 60)");
        assert_eq!(summary.frames, 1, "--frames defaults to 1");
        assert_eq!(summary.profile, "ideal-dc", "profile defaults to ideal-dc");
        assert_eq!(summary.res, 1024, "--res defaults to 1024");
        assert_eq!(
            parse_args(&args(&[
                input.to_str().unwrap(),
                "--out",
                out.to_str().unwrap()
            ]))
            .expect("the defaults must parse")
            .look,
            Look::Scope,
            "--look defaults to scope"
        );
        read_png(&out);
    }

    #[test]
    fn convert_look_and_res_drive_the_written_raster() {
        let mut scratch = Scratch::new("look-res");
        let input = scratch.file("csv", CSV);
        let rgb = scratch.path("png");
        let gray = scratch.path("png");

        execute(&args(&[
            input.to_str().unwrap(),
            "--res",
            "512",
            "--out",
            rgb.to_str().unwrap(),
        ]))
        .expect("--res must size the scope raster");
        let bytes = read_png(&rgb);
        assert_eq!(png_size(&bytes), (512, 512), "--res 512 is a 512x512 PNG");
        assert_eq!(png_color_type(&bytes), 2);

        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--res",
            "256",
            "--look",
            "oracle",
            "--out",
            gray.to_str().unwrap(),
        ]))
        .expect("--look oracle must size the oracle raster too");
        assert_eq!(summary.res, 256, "the summary reports the raster it wrote");
        let bytes = read_png(&gray);
        assert_eq!(png_size(&bytes), (256, 256));
        assert_eq!(
            png_color_type(&bytes),
            0,
            "--look oracle writes the grayscale self-test raster"
        );
    }

    #[test]
    fn convert_flips_y_into_screen_space() {
        // The CSV's last point is the top of the square in file space (y up);
        // after the screen flip it must be the *lowest* y of the fitted geometry
        // (screen `+y` is the bottom of the PNG).
        let geo = prepare(Kind::Waypoints, CSV.as_bytes(), FIT_MARGIN).expect("import the CSV");
        let (lo, hi) = geo.bbox().expect("the square has points");
        let last = geo.strokes[0].pts.last().copied().expect("points");
        assert!(
            (last[1] - lo[1]).abs() < 1e-12,
            "the file's top point (y=10) must be the screen's bottom: last y = {}, lo = {}, hi = {}",
            last[1],
            lo[1],
            hi[1]
        );
        assert!(lo[1] < hi[1]);

        // `fit` centres on the origin and keeps the geometry inside
        // [-(1-margin), 1-margin] on both axes.
        let lim = 1.0 - FIT_MARGIN + 1e-12;
        for p in geo.strokes.iter().flat_map(|s| s.pts.iter()) {
            assert!(
                p[0].abs() <= lim && p[1].abs() <= lim,
                "point {p:?} escaped"
            );
        }
    }

    #[test]
    fn convert_text_matches_render_byte_for_byte() {
        // The strongest statement this task can make about "same pipeline": a
        // `.txt` file and `owb render --text` with the same content, rate, frame
        // count and profile must produce the same bytes — PNG and WAV.
        let mut scratch = Scratch::new("same-as-render");
        let input = scratch.file("txt", "HELLO");
        let (png_a, wav_a) = (scratch.path("png"), scratch.path("wav"));
        let (png_b, wav_b) = (scratch.path("png"), scratch.path("wav"));

        execute(&args(&[
            input.to_str().unwrap(),
            "--frames",
            "3",
            "--out",
            png_a.to_str().unwrap(),
            "--wav",
            wav_a.to_str().unwrap(),
        ]))
        .expect("convert a text file");

        let code = crate::cmd::render::run(&args(&[
            "--text",
            "HELLO",
            "--frames",
            "3",
            "--out",
            png_b.to_str().unwrap(),
            "--wav",
            wav_b.to_str().unwrap(),
        ]));
        assert_exit(code, 0);

        let a = std::fs::read(&png_a).expect("read the converted PNG");
        let b = std::fs::read(&png_b).expect("read the rendered PNG");
        assert!(a == b, "convert and render must write the same PNG bytes");

        let a = std::fs::read(&wav_a).expect("read the converted WAV");
        let b = std::fs::read(&wav_b).expect("read the rendered WAV");
        assert!(a == b, "convert and render must write the same WAV bytes");
    }

    #[test]
    fn convert_frames_and_fps_control_the_wav_length() {
        let mut scratch = Scratch::new("budget");
        let input = scratch.file("csv", CSV);
        let wav = scratch.path("wav");

        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--fs",
            "48000",
            "--fps",
            "120",
            "--frames",
            "5",
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("a 400-sample frame at 120 fps must scan");
        assert_eq!(summary.fs, 48_000.0);
        assert_eq!(summary.fps, 120.0);
        assert_eq!(summary.frame_len, 400, "n = round(48000 / 120)");
        assert_eq!(summary.frames, 5);

        let reader = WavReader::open(&wav).expect("open the WAV");
        assert_eq!(reader.len() as u64, 5 * 400 * 2, "frames * n * channels");
        assert_eq!(reader.spec().sample_rate, 48_000);
    }

    #[test]
    fn convert_bad_arguments_exit_2() {
        let mut scratch = Scratch::new("usage");
        let input = scratch.file("csv", CSV);
        let i = input.to_str().unwrap().to_string();
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();

        let cases: [(&str, Vec<String>); 17] = [
            ("missing input", args(&["--out", &o])),
            ("unknown option", args(&[&i, "--out", &o, "--bogus"])),
            ("extra positional", args(&[&i, "--out", &o, "stray.csv"])),
            ("--frames 0", args(&[&i, "--out", &o, "--frames", "0"])),
            (
                "--frames not a number",
                args(&[&i, "--out", &o, "--frames", "many"]),
            ),
            (
                "--frames too many",
                args(&[&i, "--out", &o, "--frames", "100000"]),
            ),
            (
                "--frames overflowing the budget",
                args(&[&i, "--out", &o, "--frames", "11529215046068470"]),
            ),
            ("--fs 0", args(&[&i, "--out", &o, "--fs", "0"])),
            ("--fs negative", args(&[&i, "--out", &o, "--fs", "-96000"])),
            (
                "--fs not a number",
                args(&[&i, "--out", &o, "--fs", "fast"]),
            ),
            ("--fps 0", args(&[&i, "--out", &o, "--fps", "0"])),
            ("--fps too low", args(&[&i, "--out", &o, "--fps", "1e-300"])),
            ("--res 0", args(&[&i, "--out", &o, "--res", "0"])),
            ("--res too big", args(&[&i, "--out", &o, "--res", "8192"])),
            (
                "--res not a number",
                args(&[&i, "--out", &o, "--res", "big"]),
            ),
            ("--fit 1", args(&[&i, "--out", &o, "--fit", "1"])),
            ("--fit negative", args(&[&i, "--out", &o, "--fit", "-0.1"])),
        ];

        for (what, argv) in cases {
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
            assert_exit(run(&argv), 2);
        }
        assert!(!out.exists(), "no PNG for any bad command line");
    }

    #[test]
    fn convert_dangling_options_are_exit_2() {
        let mut scratch = Scratch::new("missing-value");
        let input = scratch.file("csv", CSV);
        let i = input.to_str().unwrap().to_string();
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();
        let base = args(&[&i, "--out", &o]);

        for flag in [
            "--fs",
            "--fps",
            "--frames",
            "--res",
            "--look",
            "--profile",
            "--fit",
            "--out",
            "--wav",
        ] {
            let mut argv = base.clone();
            argv.push(flag.to_string());
            let fail = execute(&argv).expect_err("a dangling option must be a usage error");
            assert_eq!(fail.code, 2, "{flag} without a value: {fail:?}");
            assert_exit(run(&argv), 2);
        }
        assert!(!out.exists());
    }

    #[test]
    fn convert_unknown_profile_is_exit_1() {
        let mut scratch = Scratch::new("profile");
        let input = scratch.file("csv", CSV);
        let out = scratch.path("png");

        let argv = args(&[
            input.to_str().unwrap(),
            "--profile",
            "no-such-scope",
            "--out",
            out.to_str().unwrap(),
        ]);
        let fail = execute(&argv).expect_err("an unknown profile must be an error");
        assert_eq!(fail.code, 1, "an unknown profile is an exit-1 failure");
        assert!(
            fail.msg.contains("no-such-scope") && fail.msg.contains("ideal-dc"),
            "message names the profile and the known ones: {}",
            fail.msg
        );
        assert_exit(run(&argv), 1);
        assert!(!out.exists(), "a failed run must not leave a PNG behind");
    }

    #[test]
    fn convert_unwritable_output_is_exit_1_not_panic() {
        let mut scratch = Scratch::new("unwritable");
        let input = scratch.file("csv", CSV);
        let dir = scratch.dir();
        let out = scratch.path("png");

        // A directory where the PNG should go: `save_png` cannot create it.
        let argv = args(&[input.to_str().unwrap(), "--out", dir.to_str().unwrap()]);
        let fail = execute(&argv).expect_err("writing into a directory must be an error");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("cannot write"),
            "message explains the failure: {}",
            fail.msg
        );
        assert_exit(run(&argv), 1);

        // The same for the WAV.
        let argv = args(&[
            input.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--wav",
            dir.to_str().unwrap(),
        ]);
        let fail = execute(&argv).expect_err("a WAV path that is a directory must be an error");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("cannot write"),
            "message explains the failure: {}",
            fail.msg
        );
        assert_exit(run(&argv), 1);
    }

    #[test]
    fn convert_help_is_a_successful_query() {
        assert_exit(run(&["--help".to_string()]), 0);
        assert_exit(run(&["-h".to_string()]), 0);
        // The usage text itself names the command and every format it reads.
        let text = usage();
        assert!(text.contains("usage: owb convert <input>"));
        for ext in SUPPORTED_EXTENSIONS {
            assert!(text.contains(ext), "usage must mention {ext}");
        }
        assert!(text.contains("--res") && text.contains("--fit"));
    }

    #[test]
    fn issue_59_convert_res_one_writes_a_one_pixel_png() {
        // `--res` is documented as `1..=4096` and `--res 2..=16` always worked, but `--res 1`
        // panicked in the blur's interior range in a debug build (exit 101, issue #59).
        let mut scratch = Scratch::new("res1");
        let input = scratch.file("csv", CSV);
        let out = scratch.path("png");

        let argv = args(&[
            input.to_str().unwrap(),
            "--res",
            "1",
            "--out",
            out.to_str().unwrap(),
        ]);
        let summary = execute(&argv).expect("--res 1 must render a frame, not panic");
        assert_eq!(summary.res, 1);
        let bytes = read_png(&out);
        assert_eq!(png_size(&bytes), (1, 1), "the raster is a single pixel");
        // And the same through the CLI entry point, which is what exits 0 or 101.
        assert_exit(run(&argv), 0);
    }

    #[test]
    fn issue_60_convert_refuses_to_overwrite_its_input() {
        // `owb convert v.csv --out v.csv` replaced the source with the PNG and exited 0
        // (issue #60). The refusal is a usage error and happens before the read.
        let mut scratch = Scratch::new("clobber");
        let input = scratch.file("csv", CSV);
        let out = scratch.path("png");
        let i = input.to_str().unwrap().to_string();
        let o = out.to_str().unwrap().to_string();

        for (what, argv) in [
            ("--out", args(&[&i, "--out", &i])),
            ("--wav", args(&[&i, "--wav", &i])),
            ("--wav beside --out", args(&[&i, "--out", &o, "--wav", &i])),
        ] {
            let fail = execute(&argv).expect_err("an output equal to the input must be refused");
            assert_eq!(fail.code, 2, "{what}: a usage error, not a write");
            assert!(
                fail.msg.contains("would overwrite the input file") && fail.msg.contains(&i),
                "{what}: the message names the option and the source: {}",
                fail.msg
            );
            // The CLI entry point exits 2 as well.
            assert_exit(run(&argv), 2);
        }

        assert_eq!(
            std::fs::read_to_string(&input).expect("the source still reads"),
            CSV,
            "the source must be untouched"
        );
        assert!(
            !out.exists(),
            "a refused run must not write the other output"
        );
    }

    // ---- issue #82: a rate the WAV header cannot hold is a usage error ----

    #[test]
    fn issue_82_fractional_sample_rate_is_refused() {
        // `owb convert sq.csv --fs 0.5 --fps 0.5 --wav o/half.wav` printed "0.5 Hz" while
        // the WAV header said 1 Hz: `write_wav` rounds, the summary did not (issue #82).
        let mut scratch = Scratch::new("fractional-fs");
        let input = scratch.file("csv", CSV);
        let o = scratch.path("wav");
        let i = input.to_str().unwrap().to_string();
        let w = o.to_str().unwrap().to_string();

        for fs in ["0.5", "1.5", "96000.5", "0.0001"] {
            let argv = args(&[&i, "--fs", fs, "--wav", &w]);
            let fail = execute(&argv).expect_err("a fractional rate must be refused");
            assert_eq!(fail.code, 2, "--fs {fs} is a usage error");
            assert!(
                fail.msg.contains("whole number of Hz, at least 1"),
                "--fs {fs}: the message says what a WAV header can hold: {}",
                fail.msg
            );
            assert!(
                fail.msg.contains(fs),
                "--fs {fs}: the message quotes the rate: {}",
                fail.msg
            );
            assert_exit(run(&argv), 2);
            assert!(!o.exists(), "--fs {fs} must not write the WAV");
        }

        // A whole rate still works, and the header agrees with the summary exactly.
        let summary = execute(&args(&[&i, "--fs", "48000", "--fps", "60", "--wav", &w]))
            .expect("a whole rate renders");
        assert_eq!(summary.fs, 48_000.0);
        let reader = WavReader::open(&o).expect("open the written WAV");
        assert_eq!(reader.spec().sample_rate, 48_000);
        assert!(
            summary.to_string().contains("48000 Hz"),
            "the summary prints the rate the header stores: {summary}"
        );
    }

    // ---- issue #86: a binary file renamed .csv is a parse error, not an empty CSV ----

    #[test]
    fn issue_86_binary_csv_is_a_parse_error() {
        // `cp r16.png bin.csv && owb convert bin.csv --out z.png` said "bin.csv holds no
        // geometry: the csv importer produced no strokes" — as if a CSV had been read and
        // found empty (issue #86). A file that is not text at all names the parse problem.
        let mut scratch = Scratch::new("binary-csv");
        let png = read_png_fixture();
        let input = scratch.path("csv");
        std::fs::write(&input, &png).expect("write the binary csv");
        let out = scratch.path("png");
        let i = input.to_str().unwrap().to_string();
        let o = out.to_str().unwrap().to_string();

        let argv = args(&[&i, "--out", &o, "--res", "16"]);
        let fail = execute(&argv).expect_err("a binary .csv must be refused");
        assert_eq!(fail.code, 1, "the file was read, its content is not CSV");
        assert!(
            fail.msg.contains("cannot import"),
            "the importer's own message is reported: {}",
            fail.msg
        );
        assert!(
            fail.msg.contains("no numeric rows"),
            "the message names the parse problem: {}",
            fail.msg
        );
        assert!(
            !fail.msg.contains("holds no geometry"),
            "the message must not claim the importer found an empty file: {}",
            fail.msg
        );
        assert_exit(run(&argv), 1);
        assert!(!out.exists(), "a refused import writes no PNG");

        // An empty (or header-only) text CSV keeps its documented exit 1 with the
        // "nothing to scan" wording: it really is empty.
        let empty = scratch.file("csv", "x,y\n");
        let w = scratch.path("png");
        let fail = execute(&args(&[
            empty.to_str().unwrap(),
            "--out",
            w.to_str().unwrap(),
        ]))
        .expect_err("a header-only csv has no geometry");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("holds no geometry"),
            "an empty text file keeps the empty-geometry wording: {}",
            fail.msg
        );
    }

    /// A PNG's bytes, for the binary-input test: the smallest real PNG is a file the
    /// CSV importer cannot read as text at all.
    fn read_png_fixture() -> Vec<u8> {
        let mut scratch = Scratch::new("png-fixture");
        let input = scratch.file("svg", SVG);
        let out = scratch.path("png");
        execute(&args(&[
            input.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--res",
            "16",
        ]))
        .expect("the SVG fixture renders a PNG");
        read_png(&out)
    }
}
