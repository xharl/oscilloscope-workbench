//! `owb render` — text -> scan -> simulator PNG (+ WAV + MP4).
//!
//! ```text
//! owb render --text "HELLO" [--fs 96000] [--fps 60] [--profile ideal-dc]
//! [--frames 3] --out hello.png [--wav hello.wav] [--video hello.mp4]
//! ```
//!
//! The pipeline is the M2 vertical slice end to end:
//!
//! 1. `owb_import::text::hershey` lays the text out as single-stroke geometry
//! (cap height `ImportOptions::height`).
//! 2. `owb_geom::fit::fit` normalises it into the scope frame `[-1, 1]²`
//! with a [`FIT_MARGIN`] margin on every side, and [`to_screen`] reflects it
//! into the frame's screen orientation (`y` down, see [`to_screen`]).
//! 3. `owb_scan::scan_plan` + `owb_scan::scan_with_plan` turn it into `--frames`
//! frames of `n = round(fs / fps)` samples; the plan (order, allocation,
//! blank split) is built once for the steady geometry, and frame `k` carries
//! `index = k`, `generation = 0`.
//! 4. `crate::wav::write_wav` stores the same stream as a 24-bit stereo WAV
//! (`--wav`, optional; left = X, right = Y).
//! 5. `owb_sim::ScopeSim` plays every frame through the analog chain and the
//! phosphor model; the phosphor accumulates across frames, so `--frames` is
//! the exposure time in frame periods. The tube is the photoreal CRT look by
//! default (`--look scope`: `ScopeSim::with_look(&profile, CrtLook::default())`),
//! the same linear beam energy seen through the P31 phosphor, halation and
//! graticule of `owb_sim::crt`.
//! 6. The last rendered frame goes to `--out` — an RGB PNG with `--look scope`
//! (`save_png_rgb`), the grayscale self-test raster with `--look oracle`
//! (`save_png`, the pre-CRT behaviour). `--video` streams every rendered frame
//! to ffmpeg (RGB24 for the scope look, gray8 for the oracle), which encodes
//! the run as an H.264 MP4 at `--fps`. The WAV, the frame naming and the
//! summary line are identical in both looks.
//!
//! Everything is deterministic — the geometry is `f64`, the scanner has no
//! clock or RNG, the simulator's noise generator is seeded from a constant and
//! the default profile has noise off — so two identical invocations produce
//! byte-identical PNGs.
//!
//! Exit codes: `0` success, `2` bad command line, `1` I/O or unknown profile.

use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;

use owb_core::geo::Geo;
use owb_geom::fit::fit;
use owb_import::text::hershey;
use owb_import::ImportOptions;
use owb_scan::{scan_plan, scan_with_plan, Allocation, Blanking, OrderMode, ScanParams};
use owb_sim::{CrtLook, ScopeProfile, ScopeSim};

use crate::wav::write_wav;

use super::args::{
    frame_len, option_value, param_clause, parse_frames, parse_param, parse_rate,
    parse_stream_rate, Fail, Look, ParamOverride, MAX_FRAME_SAMPLES,
};
use super::pipeline::{check_image, render_frame, save_frame, PipeSubject, VideoPipe};

/// Frame rate used when `--fps` is not given.
const DEFAULT_FPS: f64 = 60.0;

/// Stream rate used when `--fs` is not given (the `ideal-dc` preset's rate).
const DEFAULT_FS: f64 = 96_000.0;

/// Frames rendered when `--frames` is not given: enough for the phosphor to
/// build up a steady trace.
const DEFAULT_FRAMES: usize = 3;

/// Margin (fraction of the half-frame) kept free on every side by `geom::fit`.
const FIT_MARGIN: f64 = 0.08;

/// Upper bound on the whole frame list: `frames * n` samples.
///
/// The frames are held in memory (the WAV writer and the simulator both read
/// them), so `2^23` samples — 67 MB of `f32` XY — is the honest ceiling before
/// a command line stops being a command line and becomes an allocation request.
const MAX_TOTAL_SAMPLES: u64 = 1 << 23;

/// Usage text for `--help` and argument errors.
fn usage() -> &'static str {
    "usage: owb render --text \"HELLO\" [--fs <hz>] [--fps <hz>] [--profile <name>]\n\
     \x20              [--frames K] [--look <scope|oracle>] --out <file.png>\n\
     \x20              [--wav <file.wav>] [--video <file.mp4>]\n\
     \x20              [--param <id>=<value>]...\n\n\
     Draws text with the single-stroke Hershey font, scans it into frames and\n\
     renders the last one through the virtual scope — the photoreal CRT look as\n\
     an RGB PNG by default, the grayscale oracle raster with --look oracle.\n\n\
     options:\n  \
     --text <string>   text to draw, `\\n` starts a new line (required)\n  \
     --fs <hz>         stream rate of the scanned frames, default 96000\n  \
     --fps <hz>        frame rate, gives n = round(fs / fps) samples, default 60\n  \
     --profile <name>  scope preset, default ideal-dc\n  \
     --frames <K>      frames to scan and render, default 3\n  \
     --look <name>     scope (photoreal RGB, default) or oracle (grayscale)\n  \
     --out <file.png>  PNG to write (required)\n  \
     --wav <file.wav>  also write the scanned stream as a 24-bit stereo WAV\n  \
     --video <mp4>     also encode every rendered frame to an H.264 MP4 (ffmpeg)\n  \
     --param <id>=<v>  registry parameter override (repeatable; e.g. fit.margin=0.1)"
}

/// What a successful run did; printed as a single line.
#[derive(Debug)]
struct Summary {
    /// The text that was drawn.
    text: String,
    /// Strokes the font produced (before scanning).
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
    /// Raster edge of the written PNG.
    res: u32,
    out: PathBuf,
    /// WAV written alongside the PNG, if `--wav` was given.
    wav: Option<PathBuf>,
    /// MP4 written alongside the PNG, if `--video` was given.
    video: Option<PathBuf>,
    /// The effective `--param` clause (empty without overrides).
    params: String,
}

/// `""` for one, `"s"` for many — the summary lines pluralise (issue #83).
fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `{:?}` quotes and escapes the text, so a multi-line `--text` still
        // produces exactly one line of output.
        write!(
            f,
            "owb render: {:?} ({} stroke{}) -> {} frame{} of {} samples @ {} Hz / {} fps, \
             profile {}{} -> {} ({}x{})",
            self.text,
            self.strokes,
            plural(self.strokes),
            self.frames,
            plural(self.frames),
            self.frame_len,
            self.fs,
            self.fps,
            self.profile,
            self.params,
            self.out.display(),
            self.res,
            self.res
        )?;
        if let Some(wav) = &self.wav {
            write!(f, " + {}", wav.display())?;
        }
        if let Some(video) = &self.video {
            write!(f, " + {}", video.display())?;
        }
        Ok(())
    }
}

/// Parsed command line.
struct Args {
    text: String,
    fs: f64,
    fps: f64,
    profile: String,
    frames: usize,
    /// `--look <scope|oracle>`: which raster the simulator produces.
    look: Look,
    out: PathBuf,
    wav: Option<PathBuf>,
    /// `--video <file.mp4>`: stream every rendered frame to ffmpeg.
    video: Option<PathBuf>,
    /// `--param <id>=<value>` overrides, in the order given.
    params: Vec<ParamOverride>,
}

fn parse_args(args: &[String]) -> Result<Args, Fail> {
    let mut text: Option<String> = None;
    let mut fs = DEFAULT_FS;
    let mut fps = DEFAULT_FPS;
    let mut profile: Option<String> = None;
    let mut frames = DEFAULT_FRAMES;
    let mut look = Look::Scope;
    let mut out: Option<PathBuf> = None;
    let mut wav: Option<PathBuf> = None;
    let mut video: Option<PathBuf> = None;
    let mut params: Vec<ParamOverride> = Vec::new();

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
            "--text" => text = Some(option_value(args, &mut i, inline, "--text")?),
            "--fs" => {
                let v = option_value(args, &mut i, inline, "--fs")?;
                fs = parse_stream_rate(&v, "--fs")?;
            }
            "--fps" => {
                let v = option_value(args, &mut i, inline, "--fps")?;
                fps = parse_rate(&v, "--fps")?;
            }
            "--profile" => profile = Some(option_value(args, &mut i, inline, "--profile")?),
            "--frames" => {
                let v = option_value(args, &mut i, inline, "--frames")?;
                frames = parse_frames(&v)?;
            }
            "--look" => {
                let v = option_value(args, &mut i, inline, "--look")?;
                look = Look::parse(&v)?;
            }
            "--out" => out = Some(PathBuf::from(option_value(args, &mut i, inline, "--out")?)),
            "--wav" => wav = Some(PathBuf::from(option_value(args, &mut i, inline, "--wav")?)),
            "--video" => {
                video = Some(PathBuf::from(option_value(
                    args, &mut i, inline, "--video",
                )?))
            }
            "--param" => {
                let v = option_value(args, &mut i, inline, "--param")?;
                params.push(parse_param(&v)?);
            }
            other if other.len() > 1 && other.starts_with('-') => {
                return Err(Fail::usage(format!("unknown option {other:?}")));
            }
            _ => {
                return Err(Fail::usage(format!("unexpected extra argument {raw:?}")));
            }
        }
    }

    let text = match text {
        Some(t) if t.trim().is_empty() => {
            return Err(Fail::usage("--text must not be empty (or whitespace only)"));
        }
        Some(t) => t,
        None => return Err(Fail::usage("missing --text <string>")),
    };
    let out = match out {
        Some(p) if p.as_os_str().is_empty() => return Err(Fail::usage("--out must not be empty")),
        Some(p) => p,
        None => return Err(Fail::usage("missing --out <file.png>")),
    };
    let wav = match wav {
        Some(p) if p.as_os_str().is_empty() => return Err(Fail::usage("--wav must not be empty")),
        other => other,
    };
    let video = match video {
        Some(p) if p.as_os_str().is_empty() => {
            return Err(Fail::usage("--video must not be empty"));
        }
        other => other,
    };

    Ok(Args {
        text,
        fs,
        fps,
        profile: profile.unwrap_or_else(|| ScopeProfile::ideal_dc().name),
        frames,
        look,
        out,
        wav,
        video,
        params,
    })
}

/// Total samples in `frames` frames of `n`, range-checked before anything is
/// allocated.
///
/// The product must be checked: `args.frames as u64 * u64::from(n)` wraps mod
/// 2^64 for a silly `--frames` (`11529215046068470 * 1600 == 384 mod 2^64`),
/// and a wrapped value can slip under [`MAX_TOTAL_SAMPLES`] only to reach
/// `Vec::with_capacity` as a huge request and abort the process. `run` has
/// always used `checked_mul` here; `render` did not.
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
/// The Hershey font is laid out with `y` **up** from the baseline (cap top at
/// `+height`), while the frame -> raster mapping in `owb_sim::beam` treats `+y`
/// as *down*: it deposits at `row = (y * 0.5 + 0.5) * (res - 1)` and row 0 is
/// the top of the PNG. `owb_scan` copies XY through untouched, so the single
/// conversion between the two conventions belongs here, at the import -> frame
/// boundary — without it the text comes out mirrored top-to-bottom.
///
/// A reflection is an isometry: `x`, `z`, ids, weights, groups and the `closed`
/// flag are untouched, so the scan budget, the visit order and the seam behave
/// exactly as they would on the unreflected geometry. The WAV carries the same
/// screen-space samples as the PNG, so replaying it through `owb sim` shows the
/// same upright image.
///
/// If `owb_sim::beam` ever switches to a `y`-up raster, delete this call (and
/// its test) rather than leaving two flips in the chain.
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

/// Scan knobs `owb render` maps from registry ids (the direct text pipeline).
struct RenderScan {
    allocation: Allocation,
    order: OrderMode,
    blank_samples: u32,
    blanking: Blanking,
}

impl Default for RenderScan {
    fn default() -> Self {
        let scan = ScanParams::new(1, 1.0);
        Self {
            allocation: scan.allocation,
            order: scan.order,
            blank_samples: scan.blank_samples,
            blanking: scan.blanking,
        }
    }
}

/// Module parameter spec from the built-in graph registry (the clamping bounds).
fn module_param(kind: &str, name: &str) -> owb_graph::ParamSpec {
    owb_graph::Registry::builtin()
        .describe(kind)
        .and_then(|desc| desc.params.into_iter().find(|spec| spec.name == name))
        .unwrap_or_else(|| panic!("missing built-in {kind} param {name}"))
}

/// Apply `--param` overrides to `owb render`'s direct pipeline.
///
/// `owb render` has no graph document: it lays text out directly. The ids that map onto
/// that pipeline are `source.height`, `fit.margin`, the scan fields and `scan.samples`;
/// any other registry id is refused with "not a render parameter" (exit 2). Effective
/// clamped values replace `param.value` in the order given.
fn apply_render_params(
    params: &mut [ParamOverride],
    options: &mut ImportOptions,
    margin: &mut f64,
    scan: &mut RenderScan,
    n_override: &mut Option<u32>,
) -> Result<(), Fail> {
    for param in params.iter_mut() {
        let id = param.id.as_str();
        let raw = param.value;
        match id {
            "source.height" => {
                let spec = module_param("text", "height");
                let value = spec.resolve(Some(raw));
                options.height = value;
                param.value = value;
            }
            "fit.margin" => {
                let spec = module_param("fit", "margin");
                let value = spec.resolve(Some(raw));
                *margin = value;
                param.value = value;
            }
            "scan.order" => {
                let spec = module_param("scan", "order");
                let value = spec.resolve(Some(raw));
                scan.order = if value.round() as i64 == 0 {
                    OrderMode::Solve
                } else {
                    OrderMode::Preserve
                };
                param.value = value;
            }
            "scan.budget" => {
                let spec = module_param("scan", "allocation");
                let value = spec.resolve(Some(raw));
                scan.allocation = match value.round() as i64 {
                    0 => Allocation::Length,
                    1 => Allocation::TimeWeight,
                    _ => Allocation::Uniform,
                };
                param.value = value;
            }
            "scan.blank_samples" => {
                let spec = module_param("scan", "blank_samples");
                let value = spec.resolve(Some(raw));
                scan.blank_samples = value.round() as u32;
                param.value = value;
            }
            "scan.blanking" => {
                let spec = module_param("scan", "blanking");
                let value = spec.resolve(Some(raw));
                scan.blanking = if value.round() as i64 == 0 {
                    Blanking::HardJump
                } else {
                    Blanking::ZBlank
                };
                param.value = value;
            }
            "scan.samples" => {
                let spec = module_param("scan", "n");
                let value = spec.resolve(Some(raw));
                let n = value.round();
                if !(1.0..=f64::from(MAX_FRAME_SAMPLES)).contains(&n) {
                    return Err(Fail::usage(format!(
                        "--param \"scan.samples\" must be between 1 and {MAX_FRAME_SAMPLES}, got {value}"
                    )));
                }
                *n_override = Some(n as u32);
                param.value = n;
            }
            _ => {
                return Err(Fail::usage(format!(
                    "--param {id:?} is not a render parameter"
                )))
            }
        }
    }
    Ok(())
}

/// Do the work; `Err` carries the exit code and the message.
fn execute(args: &[String]) -> Result<Summary, Fail> {
    let args = parse_args(args)?;
    let mut params = args.params.clone();
    let mut import_options = ImportOptions::default();
    let mut margin = FIT_MARGIN;
    let mut scan_tuning = RenderScan::default();
    let mut n_override: Option<u32> = None;
    apply_render_params(
        &mut params,
        &mut import_options,
        &mut margin,
        &mut scan_tuning,
        &mut n_override,
    )?;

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

    let (n, fps) = match n_override {
        Some(n) => (n, args.fs / f64::from(n)),
        None => (frame_len(args.fs, args.fps, "stream")?, args.fps),
    };
    // The budget is checked before the first allocation: a `--frames` count
    // that overflows `frames * n` must be a usage error, never an allocation
    // request that aborts the process.
    total_samples(args.frames, n)?;

    // 1-2. Text -> strokes -> scope frame. Default options: height 1.0, and
    // `fit` is what decides the final size, so the height is only a scale.
    let geo = hershey(&args.text, &import_options)
        .map_err(|e| Fail::failed(format!("cannot lay out --text: {e}")))?;
    if geo.is_empty() {
        return Err(Fail::usage(format!(
            "--text {:?} draws nothing (no glyph in the font)",
            args.text
        )));
    }
    let fitted = to_screen(&fit(&geo, margin));
    let strokes = fitted.strokes.len();

    // 3. One frame per index; the geometry is steady, so only `index` differs.
    // The plan is the frame-independent half of a scan (order, allocation, blank
    // split): build it once here and emit every frame from it. Neither `fitted`
    // nor `scan_params` changes across `k`, so one plan stays valid for the whole loop
    // (`scan_with_plan` rebuilds rather than trusts a plan that stopped fitting).
    let mut scan_params = ScanParams::new(n, args.fs);
    scan_params.allocation = scan_tuning.allocation;
    scan_params.order = scan_tuning.order;
    scan_params.blank_samples = scan_tuning.blank_samples;
    scan_params.blanking = scan_tuning.blanking;
    let plan = scan_plan(&fitted, &scan_params);
    let mut frames = Vec::with_capacity(args.frames);
    for k in 0..args.frames as u64 {
        frames.push(scan_with_plan(&fitted, &scan_params, &plan, k, 0));
    }

    // 4. Optional WAV of the exact stream the scope is about to play.
    if let Some(wav) = &args.wav {
        write_wav(wav, &frames, args.fs)
            .map_err(|e| Fail::failed(format!("cannot write {}: {e}", wav.display())))?;
    }

    // 5. Play the frames. The scan ran at `args.fs`, so the profile must derive
    // its filters and the beam `dt` from that rate — the preset's own rate is
    // only a default for the no-`--fs` case. `--look scope` builds the tube from
    // `CrtLook::default()` (the look owns its own res, spot and phosphor
    // timing); `--look oracle` is `ScopeSim::new` exactly as before.
    profile.fs = args.fs;
    let mut sim = match args.look {
        Look::Scope => ScopeSim::with_look(&profile, CrtLook::default()),
        Look::Oracle => ScopeSim::new(&profile),
    };

    // The MP4 is streamed frame by frame, so the encoder starts before the
    // first render and is reaped after the last one. `sim.res` is known here.
    let mut video = match &args.video {
        Some(path) => Some(VideoPipe::spawn(
            path,
            sim.res,
            fps,
            args.look,
            PipeSubject::Simulator,
        )?),
        None => None,
    };

    let mut image = Vec::new();
    for frame in &frames {
        image = render_frame(&mut sim, frame, args.look);
        if let Some(pipe) = video.as_mut() {
            pipe.write_frame(&image)?;
        }
    }
    // `save_png` / `save_png_rgb` assert the buffer size; fail as an error
    // instead of a panic.
    check_image(&image, sim.res, args.look)?;

    // Finalise the MP4 before the PNG: a failing encoder should not leave a
    // "successful" PNG behind, and ffmpeg gets to exit while the run is hot.
    if let Some(pipe) = video {
        pipe.finish()?;
    }

    // 6. Last frame -> PNG: RGB through the CRT look, gray from the oracle.
    save_frame(&args.out, sim.res, args.look, &image)?;

    Ok(Summary {
        text: args.text,
        strokes,
        frames: frames.len(),
        frame_len: n,
        fs: args.fs,
        fps,
        profile: profile.name,
        res: sim.res,
        out: args.out,
        wav: args.wav,
        video: args.video,
        params: param_clause(&params),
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
            eprintln!("owb render: {}", fail.msg);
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
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// `\x89PNG\r\n\x1a\n`.
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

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
                base: format!("owb-cli-render-{}-{seq}-{tag}", std::process::id()),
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

    /// The import -> fit -> screen half of `execute`, for tests that assert on
    /// the geometry rather than on the PNG.
    fn prepare(text: &str) -> Geo {
        let geo = hershey(text, &ImportOptions::default()).expect("lay out text");
        to_screen(&fit(&geo, FIT_MARGIN))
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

    /// Bit depth per channel from the IHDR chunk (byte 24).
    fn png_bit_depth(bytes: &[u8]) -> u8 {
        bytes[24]
    }

    /// Colour type from the IHDR chunk (byte 25): 0 = gray, 2 = RGB, 6 = RGBA.
    ///
    /// The CLI's test suite has no PNG decoder of its own (`owb-cli` does not
    /// depend on `png`), and IHDR is the authoritative statement of the file's
    /// pixel format — the encoder in `owb_sim::render` writes exactly the bytes
    /// it is given, which `owb-sim` tests decode and compare.
    fn png_color_type(bytes: &[u8]) -> u8 {
        bytes[25]
    }

    /// The brightest pixel of an RGB8 buffer as `(r, g, b)`.
    fn brightest_pixel(rgb: &[u8]) -> (u8, u8, u8) {
        assert_eq!(
            rgb.len() % 3,
            0,
            "an RGB8 buffer is a whole number of pixels"
        );
        let mut best = (0u8, 0u8, 0u8);
        let mut best_sum = 0u32;
        for px in rgb.chunks_exact(3) {
            let sum = u32::from(px[0]) + u32::from(px[1]) + u32::from(px[2]);
            if sum > best_sum {
                best_sum = sum;
                best = (px[0], px[1], px[2]);
            }
        }
        best
    }

    /// The look the CLI builds for `--look scope` at `fs`, rendering frame 0 of
    /// the same scanned text: the pixels behind the RGB PNG.
    fn scope_image(text: &str, fs: f64) -> Vec<u8> {
        let geo = prepare(text);
        let frame = scan_frame(&geo, &ScanParams::new(1600, fs), 0, 0);
        let mut profile = ScopeProfile::ideal_dc();
        profile.fs = fs;
        let mut sim = ScopeSim::with_look(&profile, CrtLook::default());
        sim.render_rgb(&frame)
    }

    #[test]
    fn issue_8_render_frames_overflow_is_a_usage_error() {
        let mut scratch = Scratch::new("frames-overflow");
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();

        // `11529215046068470 * 1600` is 384 mod 2^64: the wrapped product used
        // to slip under MAX_TOTAL_SAMPLES and reach `Vec::with_capacity` as a
        // 7.4e17-byte request, aborting the process (SIGABRT, exit 134).
        let argv = args(&["--text", "HI", "--frames", "11529215046068470", "--out", &o]);
        let fail = execute(&argv)
            .expect_err("a --frames count that overflows the sample budget must be refused");
        assert_eq!(
            fail.code, 2,
            "an overflowing --frames is a usage error: {fail:?}"
        );
        assert!(
            fail.msg.contains("--frames"),
            "message names the option: {}",
            fail.msg
        );
        assert!(
            fail.msg.contains("11529215046068470"),
            "message quotes the value: {}",
            fail.msg
        );
        assert!(
            fail.msg.contains("overflow"),
            "message explains the overflow: {}",
            fail.msg
        );
        assert_exit(run(&argv), 2);
        assert!(!out.exists(), "a refused command line must not write a PNG");

        // The inline form takes the same path.
        let argv = args(&["--text", "HI", "--frames=11529215046068470", "--out", &o]);
        assert_exit(run(&argv), 2);
        assert!(!out.exists());

        // The other absurd numeric inputs are already bounded before any
        // allocation: a per-frame sample count past MAX_FRAME_SAMPLES and a
        // rate pair whose ratio is not even finite.
        let cases: [(&str, Vec<String>); 2] = [
            (
                "--fps too low",
                args(&["--text", "HI", "--out", &o, "--fps", "1e-300"]),
            ),
            (
                "--fs overflowing the frame",
                args(&["--text", "HI", "--out", &o, "--fs", "1e300"]),
            ),
        ];
        for (what, argv) in cases {
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
            assert_exit(run(&argv), 2);
        }
        assert!(!out.exists(), "no PNG for an absurd rate either");
    }

    #[test]
    fn render_text_writes_png_and_wav() {
        let mut scratch = Scratch::new("png-wav");
        let out = scratch.path("png");
        let wav = scratch.path("wav");

        let code = run(&args(&[
            "--text",
            "HELLO",
            "--out",
            out.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
        ]));
        assert_exit(code, 0);

        let bytes = read_png(&out);
        assert_eq!(
            png_size(&bytes),
            (1024, 1024),
            "raster edge must be ScopeProfile::res"
        );
        assert_eq!(
            png_color_type(&bytes),
            2,
            "the default --look scope writes an RGB PNG, not the grayscale oracle"
        );
        assert_eq!(png_bit_depth(&bytes), 8, "8 bits per channel");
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
        // 3 frames (the --frames default) of round(96000/60) = 1600 samples.
        assert_eq!(reader.len() as u64, 3 * 1600 * 2, "frames * n * channels");
    }

    #[test]
    fn render_two_runs_are_byte_identical() {
        let mut scratch = Scratch::new("deterministic");
        let first = scratch.path("png");
        let second = scratch.path("png");
        let argv = |out: &Path| {
            args(&[
                "--text",
                "HELLO",
                "--fs",
                "48000",
                "--fps",
                "50",
                "--out",
                out.to_str().unwrap(),
            ])
        };

        assert_exit(run(&argv(&first)), 0);
        assert_exit(run(&argv(&second)), 0);

        let a = read_png(&first);
        let b = read_png(&second);
        assert_eq!(
            a.len(),
            b.len(),
            "two runs must write the same number of bytes"
        );
        assert!(a == b, "two identical invocations must be byte-identical");
    }

    #[test]
    fn render_defaults_are_96k_60fps_ideal_dc_three_frames() {
        let mut scratch = Scratch::new("defaults");
        let out = scratch.path("png");

        let summary = execute(&args(&["--text", "HELLO", "--out", out.to_str().unwrap()]))
            .expect("the defaults must parse and render");

        assert_eq!(summary.fs, 96_000.0, "--fs defaults to 96000");
        assert_eq!(summary.fps, 60.0, "--fps defaults to 60");
        assert_eq!(summary.frame_len, 1600, "n = round(96000 / 60)");
        assert_eq!(summary.frames, 3, "--frames defaults to 3");
        assert_eq!(summary.profile, "ideal-dc", "profile defaults to ideal-dc");
        assert_eq!(summary.out, out);
        assert!(summary.strokes > 0, "HELLO must produce strokes");
        assert_eq!(summary.wav, None, "no --wav, no WAV");
        assert_eq!(
            parse_args(&args(&["--text", "HELLO", "--out", out.to_str().unwrap()]))
                .expect("the defaults must parse")
                .look,
            Look::Scope,
            "--look defaults to scope"
        );
        assert_eq!(
            summary.to_string().lines().count(),
            1,
            "summary is one line"
        );
        read_png(&out);
    }

    #[test]
    fn render_multiline_text_keeps_the_summary_on_one_line() {
        let mut scratch = Scratch::new("multiline");
        let out = scratch.path("png");

        let summary = execute(&args(&["--text", "A\nB", "--out", out.to_str().unwrap()]))
            .expect("a newline in --text must be accepted");
        assert_eq!(
            summary.to_string().lines().count(),
            1,
            "a multi-line text must not break the one-line summary: {summary}"
        );
        let single = hershey("A", &ImportOptions::default()).expect("lay out one line");
        assert!(
            summary.strokes > single.strokes.len(),
            "two lines ({} strokes) must draw more than one ({} strokes)",
            summary.strokes,
            single.strokes.len()
        );
        read_png(&out);
    }

    #[test]
    fn render_bad_arguments_exit_2() {
        let mut scratch = Scratch::new("usage");
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();

        let cases: [(&str, Vec<String>); 13] = [
            ("missing --text", args(&["--out", &o])),
            ("missing --out", args(&["--text", "HI"])),
            (
                "unknown option",
                args(&["--text", "HI", "--out", &o, "--bogus"]),
            ),
            (
                "extra positional",
                args(&["--text", "HI", "--out", &o, "stray.png"]),
            ),
            ("empty --text", args(&["--text", "", "--out", &o])),
            ("whitespace --text", args(&["--text", "   ", "--out", &o])),
            (
                "undrawable --text",
                args(&["--text", "\u{20ac}", "--out", &o]),
            ),
            (
                "--frames 0",
                args(&["--text", "HI", "--out", &o, "--frames", "0"]),
            ),
            (
                "--frames not a number",
                args(&["--text", "HI", "--out", &o, "--frames", "many"]),
            ),
            (
                "--frames too many",
                args(&["--text", "HI", "--out", &o, "--frames", "100000"]),
            ),
            ("--fs 0", args(&["--text", "HI", "--out", &o, "--fs", "0"])),
            (
                "--fs not a number",
                args(&["--text", "HI", "--out", &o, "--fs", "fast"]),
            ),
            (
                "--fps 0",
                args(&["--text", "HI", "--out", &o, "--fps", "0"]),
            ),
        ];

        for (what, argv) in cases {
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
            assert_exit(run(&argv), 2);
        }
        assert!(!out.exists(), "no PNG for any bad command line");
    }

    #[test]
    fn render_missing_value_for_an_option_is_exit_2() {
        let mut scratch = Scratch::new("missing-value");
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();
        let base = args(&["--text", "HI", "--out", &o]);

        for flag in [
            "--text",
            "--fs",
            "--fps",
            "--profile",
            "--frames",
            "--look",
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
    fn render_unknown_profile_is_exit_1() {
        let mut scratch = Scratch::new("profile");
        let out = scratch.path("png");

        let argv = args(&[
            "--text",
            "HI",
            "--profile",
            "no-such-scope",
            "--out",
            out.to_str().unwrap(),
        ]);
        assert_exit(run(&argv), 1);
        assert!(!out.exists(), "a failed run must not leave a PNG behind");

        let fail = execute(&argv).expect_err("an unknown profile must be an error");
        assert_eq!(fail.code, 1, "an unknown profile is an exit-1 failure");
        assert!(
            fail.msg.contains("no-such-scope"),
            "message names the profile: {}",
            fail.msg
        );
        assert!(
            fail.msg.contains("ideal-dc"),
            "message lists the known profiles: {}",
            fail.msg
        );
    }

    #[test]
    fn render_unwritable_output_is_exit_1_not_panic() {
        let mut scratch = Scratch::new("unwritable");
        let dir = scratch.dir();
        let out = scratch.path("png");

        // A directory where the PNG should go: `save_png` cannot create it.
        let argv = args(&["--text", "HI", "--out", dir.to_str().unwrap()]);
        assert_exit(run(&argv), 1);
        let fail = execute(&argv).expect_err("writing into a directory must be an error");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("cannot write"),
            "message explains the failure: {}",
            fail.msg
        );

        // The same for the WAV.
        let argv = args(&[
            "--text",
            "HI",
            "--out",
            out.to_str().unwrap(),
            "--wav",
            dir.to_str().unwrap(),
        ]);
        assert_exit(run(&argv), 1);
        let fail = execute(&argv).expect_err("a WAV path that is a directory must be an error");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("cannot write"),
            "message explains the failure: {}",
            fail.msg
        );
    }

    #[test]
    fn render_frames_and_fps_control_the_frame_size() {
        let mut scratch = Scratch::new("budget");
        let out = scratch.path("png");

        let summary = execute(&args(&[
            "--text",
            "HI",
            "--fs",
            "48000",
            "--fps",
            "120",
            "--frames",
            "5",
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("a 400-sample frame at 120 fps must render");
        assert_eq!(summary.fs, 48_000.0);
        assert_eq!(summary.fps, 120.0);
        assert_eq!(summary.frame_len, 400, "n = round(48000 / 120)");
        assert_eq!(summary.frames, 5);

        // The scanner really lays out `frames` frames of `frame_len` samples,
        // with frame `k` tagged `index = k` and `generation = 0`.
        let params = ScanParams::new(summary.frame_len, summary.fs);
        let geo = prepare("HI");
        let frame = scan_frame(&geo, &params, 4, 0);
        assert_eq!(frame.n, 400);
        assert_eq!(frame.index, 4);
        assert_eq!(frame.generation, 0);
        read_png(&out);
    }

    #[test]
    fn planned_frames_equal_a_scan_frame_per_index() {
        // #57: the render loop builds one plan for the steady geometry and emits
        // every frame from it. The WAV stores those frames verbatim, so a WAV
        // written from a `scan_frame` per index must be the same bytes — that is
        // what pins the planned loop, frame for frame (`owb-scan` pins the plan
        // arithmetic itself in `scan_with_plan_matches_scan_byte_for_byte`).
        let mut scratch = Scratch::new("plan-vs-frame");
        let out = scratch.path("png");
        let wav = scratch.path("wav");
        let code = run(&args(&[
            "--text",
            "HI",
            "--frames",
            "3",
            "--out",
            out.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
        ]));
        assert_exit(code, 0);

        let geo = prepare("HI");
        let params = ScanParams::new(1600, 96_000.0);
        let mut per_frame = Vec::new();
        for k in 0..3u64 {
            per_frame.push(scan_frame(&geo, &params, k, 0));
        }
        let expected = scratch.path("expected-wav");
        write_wav(&expected, &per_frame, 96_000.0).expect("write the per-frame WAV");

        assert_eq!(
            std::fs::read(&wav).unwrap(),
            std::fs::read(&expected).unwrap(),
            "planned frames must equal a scan_frame per index, byte for byte"
        );
    }

    #[test]
    fn render_text_is_upright_in_screen_coordinates() {
        // Hershey draws `L` as a stem plus a foot on the baseline (its lowest
        // point in `y`-up font space). In the frame's screen space, where `+y`
        // is the bottom of the PNG, the foot must therefore be the *largest*
        // `y` of the whole glyph; without the reflection it would be the
        // smallest and the raster would be mirrored top-to-bottom.
        let l = prepare("L");
        let (lo, hi) = l.bbox().expect("L has points");
        let foot = l
            .strokes
            .iter()
            .find(|s| s.pts.iter().all(|p| (p[1] - s.pts[0][1]).abs() < 1e-12))
            .expect("L has one horizontal foot stroke");
        assert_eq!(l.strokes.len(), 2, "L is a stem plus a foot");
        assert!(
            (foot.pts[0][1] - hi[1]).abs() < 1e-12,
            "the foot must sit at the bottom (max y = {}), it is at {}",
            hi[1],
            foot.pts[0][1]
        );
        assert!(
            lo[1] < foot.pts[0][1],
            "the stem must reach above the foot ({} vs {})",
            lo[1],
            foot.pts[0][1]
        );
        // `A` carries the same statement: its crossbar is a horizontal stroke
        // strictly between the apex (min y) and the feet (max y).
        let a = prepare("A");
        let (a_lo, a_hi) = a.bbox().expect("A has points");
        let crossbar = a
            .strokes
            .iter()
            .find(|s| s.pts.iter().all(|p| (p[1] - s.pts[0][1]).abs() < 1e-12))
            .expect("A has a horizontal crossbar");
        let y = crossbar.pts[0][1];
        assert!(
            a_lo[1] < y && y < a_hi[1],
            "the crossbar ({y}) must sit between the apex ({}) and the feet ({})",
            a_lo[1],
            a_hi[1]
        );
    }

    #[test]
    fn render_to_screen_negates_y_and_keeps_everything_else() {
        let geo = hershey("A", &ImportOptions::default()).expect("lay out A");
        let flipped = to_screen(&geo);
        assert_eq!(flipped.strokes.len(), geo.strokes.len());
        assert_eq!(flipped.version, geo.version + 1, "a Geo -> Geo op bumps");
        for (a, b) in flipped.strokes.iter().zip(geo.strokes.iter()) {
            assert_eq!(a.id, b.id);
            assert_eq!(a.weight, b.weight);
            assert_eq!(a.group, b.group);
            assert_eq!(a.closed, b.closed);
            assert_eq!(a.pts.len(), b.pts.len());
            for (p, q) in a.pts.iter().zip(b.pts.iter()) {
                assert_eq!(p[0], q[0], "x is untouched");
                assert_eq!(p[1], -q[1], "y is negated");
                assert_eq!(p[2], q[2], "z is untouched");
            }
        }
        // A reflection is an isometry: the total ink length cannot change.
        assert!((flipped.total_length() - geo.total_length()).abs() < 1e-12);
    }

    /// ffmpeg on PATH? The video tests skip when the encoder is not installed.
    fn ffmpeg_available() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Read a written MP4, check the `ftyp` box and the closed `moov`; returns
    /// the bytes. `ftyp` is the first box (4-byte size, then the tag) and a
    /// finalised file always carries `moov` — ffmpeg writes it last when
    /// streaming, so its presence proves stdin was closed and the process
    /// reaped.
    fn read_mp4(path: &Path) -> Vec<u8> {
        let bytes = std::fs::read(path)
            .unwrap_or_else(|e| panic!("{} is not readable: {e}", path.display()));
        assert!(
            bytes.len() > 32,
            "{} is too short to be an MP4 ({} bytes)",
            path.display(),
            bytes.len()
        );
        assert_eq!(
            &bytes[4..8],
            b"ftyp",
            "{} does not start with an MP4 ftyp box",
            path.display()
        );
        assert!(
            bytes.windows(4).any(|w| w == b"moov"),
            "{} has no moov box: ffmpeg did not finalise the container",
            path.display()
        );
        bytes
    }

    #[test]
    fn render_video_export_writes_mp4_and_keeps_the_png() {
        if !ffmpeg_available() {
            eprintln!("skipping render_video_export_writes_mp4_and_keeps_the_png: no ffmpeg");
            return;
        }
        let mut scratch = Scratch::new("video");
        let out = scratch.path("png");
        let mp4 = scratch.path("mp4");

        let summary = execute(&args(&[
            "--text",
            "HI",
            "--frames",
            "3",
            "--out",
            out.to_str().unwrap(),
            "--video",
            mp4.to_str().unwrap(),
        ]))
        .expect("--video must write an MP4");

        assert_eq!(summary.frames, 3, "three frames go to the encoder");
        assert_eq!(
            summary.video,
            Some(mp4.clone()),
            "the summary names the MP4"
        );
        assert!(
            summary.to_string().contains(&mp4.display().to_string()),
            "the summary line must mention the MP4: {summary}"
        );
        assert_eq!(summary.to_string().lines().count(), 1);

        // The PNG is still written: --video adds to the existing behaviour.
        read_png(&out);
        let bytes = read_mp4(&mp4);
        assert!(
            bytes.len() > 1_000,
            "the MP4 must carry encoded frames, got {} bytes",
            bytes.len()
        );
    }

    #[test]
    fn render_video_bad_values_are_exit_2() {
        let mut scratch = Scratch::new("video-usage");
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();

        let cases: [(&str, Vec<String>); 2] = [
            (
                "dangling --video",
                args(&["--text", "HI", "--out", &o, "--video"]),
            ),
            (
                "empty --video",
                args(&["--text", "HI", "--out", &o, "--video", ""]),
            ),
        ];

        for (what, argv) in cases {
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
            assert_exit(run(&argv), 2);
        }
        assert!(!out.exists(), "no PNG for a bad --video command line");
    }

    #[test]
    fn render_video_failure_is_exit_1_not_panic() {
        if !ffmpeg_available() {
            eprintln!("skipping render_video_failure_is_exit_1_not_panic: no ffmpeg");
            return;
        }
        let mut scratch = Scratch::new("video-fail");
        let out = scratch.path("png");
        let dir = scratch.dir(); // a directory where the MP4 should go

        let argv = args(&[
            "--text",
            "HI",
            "--out",
            out.to_str().unwrap(),
            "--video",
            dir.to_str().unwrap(),
        ]);

        assert_exit(run(&argv), 1);
        let fail = execute(&argv).expect_err("ffmpeg cannot write an MP4 over a directory");
        assert_eq!(fail.code, 1, "a failing encoder is an exit-1 failure");
        assert!(
            fail.msg.contains("ffmpeg"),
            "message names the encoder: {}",
            fail.msg
        );
    }

    #[test]
    fn render_default_look_writes_an_rgb_png_with_a_green_trace() {
        let mut scratch = Scratch::new("look-scope");
        let out = scratch.path("png");

        let summary = execute(&args(&["--text", "HI", "--out", out.to_str().unwrap()]))
            .expect("the default look must render");
        assert_eq!(summary.frames, 3, "the default --frames");

        let bytes = read_png(&out);
        assert_eq!(png_size(&bytes), (1024, 1024));
        assert_eq!(
            png_color_type(&bytes),
            2,
            "the default look writes RGB (3 bytes/px), not a grayscale PNG"
        );
        assert_eq!(png_bit_depth(&bytes), 8);
        assert!(
            bytes.len() > 4_000,
            "the RGB PNG must carry the CRT picture, got {} bytes",
            bytes.len()
        );

        // The pixels behind that PNG: the CLI's `--look scope` is
        // `ScopeSim::with_look(profile, CrtLook::default())` -> `render_rgb`, so
        // the same call on the same text must show a P31-green trace.
        let img = scope_image("HI", 96_000.0);
        assert_eq!(
            img.len(),
            3 * 1024 * 1024,
            "RGB8 at the default look's 1024 raster"
        );
        let (r, g, b) = brightest_pixel(&img);
        assert!(
            g > r && g > b,
            "the brightest trace pixel must be P31 green, got ({r}, {g}, {b})"
        );
    }

    #[test]
    fn render_look_oracle_keeps_the_grayscale_png_and_the_summary() {
        let mut scratch = Scratch::new("look-oracle");
        let gray_out = scratch.path("png");
        let rgb_out = scratch.path("png");

        let gray = execute(&args(&[
            "--text",
            "HI",
            "--look",
            "oracle",
            "--out",
            gray_out.to_str().unwrap(),
        ]))
        .expect("--look oracle must render");
        let bytes = read_png(&gray_out);
        assert_eq!(
            png_color_type(&bytes),
            0,
            "--look oracle writes the grayscale self-test raster"
        );
        assert_eq!(png_bit_depth(&bytes), 8);
        assert!(bytes.len() > 1_000, "the oracle PNG must carry the trace");

        let rgb = execute(&args(&["--text", "HI", "--out", rgb_out.to_str().unwrap()]))
            .expect("the default look must render");
        assert_eq!(
            png_color_type(&read_png(&rgb_out)),
            2,
            "the default stays RGB"
        );

        // The summary line is the same apart from the output path: --look only
        // changes the raster, never what the command reports.
        let head = |s: &str| s.split(" -> ").next().unwrap_or_default().to_string();
        assert_eq!(
            head(&gray.to_string()),
            head(&rgb.to_string()),
            "the summary prefix must not mention the look"
        );
    }

    #[test]
    fn render_look_keeps_the_wav_byte_identical() {
        let mut scratch = Scratch::new("look-wav");
        let (scope_png, scope_wav) = (scratch.path("png"), scratch.path("wav"));
        let (oracle_png, oracle_wav) = (scratch.path("png"), scratch.path("wav"));

        execute(&args(&[
            "--text",
            "HI",
            "--out",
            scope_png.to_str().unwrap(),
            "--wav",
            scope_wav.to_str().unwrap(),
        ]))
        .expect("the default look must write the WAV");
        execute(&args(&[
            "--text",
            "HI",
            "--look",
            "oracle",
            "--out",
            oracle_png.to_str().unwrap(),
            "--wav",
            oracle_wav.to_str().unwrap(),
        ]))
        .expect("the oracle look must write the WAV");

        let a = std::fs::read(&scope_wav).expect("read the scope WAV");
        let b = std::fs::read(&oracle_wav).expect("read the oracle WAV");
        assert_eq!(a.len(), b.len(), "the WAV length is look-independent");
        assert!(
            a == b,
            "the WAV is the same scanned audio stream in both looks"
        );
    }

    #[test]
    fn render_look_bogus_is_exit_2() {
        let mut scratch = Scratch::new("look-bogus");
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();

        let cases: [(&str, &str); 3] = [
            ("unknown look", "bogus"),
            ("empty look", ""),
            ("look names are lowercase", "Scope"),
        ];

        for (what, value) in cases {
            let argv = args(&["--text", "HI", "--out", &o, "--look", value]);
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
            assert!(
                fail.msg.contains("--look"),
                "{what}: message names the option: {}",
                fail.msg
            );
            assert!(
                fail.msg.contains("scope") && fail.msg.contains("oracle"),
                "{what}: message lists both looks: {}",
                fail.msg
            );
            assert_exit(run(&argv), 2);
        }
        assert!(!out.exists(), "a bad --look must not write a PNG");
    }

    #[test]
    fn render_look_scope_video_is_an_rgb_mp4() {
        if !ffmpeg_available() {
            eprintln!("skipping render_look_scope_video_is_an_rgb_mp4: no ffmpeg");
            return;
        }
        let mut scratch = Scratch::new("look-video");
        let out = scratch.path("png");
        let mp4 = scratch.path("mp4");

        let summary = execute(&args(&[
            "--text",
            "HI",
            "--frames",
            "3",
            "--out",
            out.to_str().unwrap(),
            "--video",
            mp4.to_str().unwrap(),
        ]))
        .expect("--video with the default look must encode");

        assert_eq!(summary.frames, 3, "three RGB frames go to the encoder");
        read_png(&out);
        let bytes = read_mp4(&mp4);
        assert!(
            bytes.len() > 1_000,
            "the RGB MP4 must carry encoded frames, got {} bytes",
            bytes.len()
        );
    }

    // ---- issues #82 / #83: rates the WAV header can hold, counts that read right ----

    #[test]
    fn issue_82_render_refuses_a_fractional_sample_rate() {
        // `--fs 0.5` scanned at 0.5 Hz while `write_wav` rounded the header to 1 Hz, so the
        // summary and the file disagreed (issue #82). The rate is a whole number of Hz.
        let mut scratch = Scratch::new("fractional-fs");
        let out = scratch.path("png");
        let wav = scratch.path("wav");
        for fs in ["0.5", "96000.5"] {
            let argv = args(&[
                "--text",
                "HI",
                "--fs",
                fs,
                "--out",
                out.to_str().unwrap(),
                "--wav",
                wav.to_str().unwrap(),
            ]);
            let fail = execute(&argv).expect_err("a fractional --fs must be refused");
            assert_eq!(fail.code, 2, "--fs {fs} is a usage error");
            assert!(
                fail.msg.contains("whole number of Hz, at least 1"),
                "--fs {fs}: {}",
                fail.msg
            );
            assert_exit(run(&argv), 2);
            assert!(!out.exists() && !wav.exists(), "--fs {fs} writes nothing");
        }
        // A whole rate still round-trips: header == summary.
        let summary = execute(&args(&[
            "--text",
            "HI",
            "--fs",
            "48000",
            "--out",
            out.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("--fs 48000 must render");
        assert_eq!(summary.fs, 48_000.0);
        let reader = hound::WavReader::open(&wav).expect("open the written WAV");
        assert_eq!(reader.spec().sample_rate, 48_000);
        assert!(summary.to_string().contains("48000 Hz"), "{summary}");
    }

    #[test]
    fn issue_83_render_summary_pluralises() {
        // `owb render` printed "1 frames of 1600 samples" and "(1 strokes)" (issue #83).
        let mut scratch = Scratch::new("plural");
        let out = scratch.path("png");
        let summary = execute(&args(&[
            "--text",
            "HI",
            "--frames",
            "1",
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("--frames 1 must render");

        let text = summary.to_string();
        assert_eq!(summary.frames, 1);
        assert!(
            text.contains("-> 1 frame of 1600 samples"),
            "one frame reads as `1 frame of …`: {text}"
        );
        assert!(
            !text.contains("1 frames"),
            "the summary must not print `1 frames`: {text}"
        );
        // The stroke count pluralises with the same rule.
        if summary.strokes == 1 {
            assert!(text.contains("(1 stroke)"), "{text}");
        } else {
            assert!(
                text.contains(&format!("({} strokes)", summary.strokes)),
                "{text}"
            );
        }

        // Many frames keep the plural.
        let many = execute(&args(&[
            "--text",
            "HI",
            "--frames",
            "3",
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("--frames 3 must render");
        assert!(many.to_string().contains("-> 3 frames of"), "{many}");
    }

    // ---- s2b-10: CLI --param id=value on `owb render` ----

    #[test]
    fn param_fit_margin_changes_the_render_and_echoes_clamped_value() {
        let mut scratch = Scratch::new("param-margin");
        let base_png = scratch.path("png");
        let base_wav = scratch.path("wav");
        let with_png = scratch.path("png");
        let with_wav = scratch.path("wav");

        let plain = execute(&args(&[
            "--text",
            "HELLO",
            "--frames",
            "1",
            "--out",
            base_png.to_str().unwrap(),
            "--wav",
            base_wav.to_str().unwrap(),
        ]))
        .expect("plain render");
        assert!(!plain.to_string().contains("param "), "{plain}");

        let over = execute(&args(&[
            "--text",
            "HELLO",
            "--frames",
            "1",
            "--out",
            with_png.to_str().unwrap(),
            "--wav",
            with_wav.to_str().unwrap(),
            "--param",
            "fit.margin=0.01",
        ]))
        .expect("fit.margin render");
        assert!(
            over.to_string().contains("param fit.margin=0.01"),
            "header echoes the effective override: {over}"
        );
        assert_eq!(over.to_string().lines().count(), 1, "one summary line");
        assert_ne!(
            std::fs::read(&base_wav).expect("base wav reads"),
            std::fs::read(&with_wav).expect("margin wav reads"),
            "fit.margin=0.01 must change the rendered WAV"
        );

        // Out-of-range clamps and is echoed clamped; inline form accepted.
        let clamped = execute(&args(&[
            "--text",
            "HELLO",
            "--frames",
            "1",
            "--out",
            with_png.to_str().unwrap(),
            "--wav",
            with_wav.to_str().unwrap(),
            "--param=fit.margin=99",
        ]))
        .expect("clamped margin render");
        assert!(
            clamped.to_string().contains("param fit.margin=0.5"),
            "clamped value echoed: {clamped}"
        );
    }

    #[test]
    fn param_bad_id_and_unmapped_id_exit_2() {
        let mut scratch = Scratch::new("param-bad");
        let png = scratch.path("png");
        for (text, needle) in [
            ("nope.x=1", "nope.x"),
            ("xform.rx", "xform.rx"),
            ("fit.margin=NaN", "fit.margin"),
            ("xform.rx=15", "xform.rx"),
        ] {
            let argv = args(&[
                "--text",
                "HI",
                "--frames",
                "1",
                "--out",
                png.to_str().unwrap(),
                "--param",
                text,
            ]);
            let fail = execute(&argv).expect_err("bad --param must fail");
            assert_eq!(fail.code, 2, "{}", fail.msg);
            assert!(fail.msg.contains(needle), "{}", fail.msg);
            assert!(!png.exists(), "--param {text} must not write a PNG");
        }
    }
}
