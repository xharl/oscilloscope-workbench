//! `owb run` — evaluate a project graph headlessly.
//!
//! ```text
//! owb run <project.json> --frames N [--out DIR] [--wav FILE]
//! [--profile NAME] [--fps 60] [--fs 96000]
//! ```
//!
//! The project file is a serialised [`Graph`] (architecture §4). The runner
//! loads it (`Graph::from_json`), validates and instantiates it against the
//! built-in module catalogue (`Registry::builtin` -> `Graph::compile`), and
//! evaluates `N` frames of `n = round(fs / fps)` samples each (unless a `scan`
//! node's `n` parameter overrides the budget) through
//! `Plan::eval_frame(FrameCtx { frame: k, n, fs })`.
//!
//! Two honesty rules keep the reported and written geometry equal to what ran:
//!
//! - **Import paths mean what the graph file meant.** A project JSON is a graph
//! document, so a relative `import-*` path in it is relative to the graph
//! file's own directory — not to the process CWD. The path is resolved with
//! `owb_graph::modules::find_import_path` before the graph is compiled, so
//! `owb run /somewhere/graph.json` plays the same from any directory
//! (issue #104), exactly as `owb project render` does for a `.owb`/`.osc`
//! (issue #90). Absolute paths and `import-parametric`'s path-free spec are
//! left as written.
//! - **Imports are checked before any frame is evaluated.** `ImportModule`
//! stores a failed read or parse in `last_error()` and degrades `eval` to an
//! empty `Geo` (so a bad path renders a blank node instead of panicking), and
//! the plan does not expose its modules. `owb run` therefore re-reads each
//! file-backed `import-*` node with `owb_graph::modules::check_import` — the
//! same reader, same options, same message — and turns a failure into exit 1
//! naming the node and the importer's error, before a single PNG is written.
//! A valid-but-empty import is not an error.
//! - **`n` is taken from the evaluated frames.** A `scan` node's `n` parameter
//! overrides the requested budget (`SCAN_PARAMS[0]`), so the summary reports
//! the frame length the plan really produced (and `fs / n` as the frame
//! rate), never the CLI default; the WAV already writes each `Frame::n`.
//!
//! Optional outputs:
//!
//! - `--wav FILE` collects the evaluated frames and writes them as a 24-bit
//! stereo WAV (left = X, right = Y) with `crate::wav::write_wav`.
//! - `--out DIR` plays the same frames through `owb_sim::ScopeSim` (the
//! `--profile` preset, `ideal-dc` by default, running at `--fs`) and writes
//! one PNG per frame: `DIR/frame_0000.png`, `DIR/frame_0001.png`, … The
//! phosphor accumulates across frames, so `frame_k` shows the exposure up
//! to and including frame `k` — the same convention as `owb render`'s
//! `--frames` exposure. The PNGs are the photoreal CRT look by default
//! (`--look scope`: `ScopeSim::with_look` + `render_rgb` + `save_png_rgb`,
//! RGB); `--look oracle` writes the grayscale self-test raster instead
//! (`render` + `save_png`, the pre-CRT behaviour).
//!
//! No outputs requested is a valid dry run: the graph is still evaluated for
//! every frame, which is what the UI harness needs to exercise a project
//! without writing files.
//!
//! Exit codes: `0` success, `2` bad command line, `1` I/O, malformed project,
//! compile error, failed import, evaluation error or unknown profile.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use owb_core::frame::Frame;
use owb_graph::modules::{check_import, find_import_path, is_file_import_kind};
use owb_graph::{FrameCtx, Graph, Registry};
use owb_sim::render::{save_png, save_png_rgb};
use owb_sim::{CrtLook, ScopeProfile, ScopeSim};

use crate::wav::write_wav;

use super::args::{
    frame_len, option_value, parse_frames, parse_rate, parse_stream_rate, refuse_overwriting, Fail,
    Look,
};
use super::pipeline::render_frame;

/// Frame rate used when `--fps` is not given.
const DEFAULT_FPS: f64 = 60.0;

/// Stream rate used when `--fs` is not given (the `ideal-dc` preset's rate).
const DEFAULT_FS: f64 = 96_000.0;

/// Upper bound on the whole frame list (`frames * n` samples).
///
/// With `--wav` the frames are held in memory (the WAV writer reads them), so
/// `2^23` samples — 67 MB of `f32` XY — is the honest ceiling before a command
/// line stops being a command line and becomes an allocation request.
const MAX_TOTAL_SAMPLES: u64 = 1 << 23;

/// Usage text for `--help` and argument errors.
fn usage() -> &'static str {
    "usage: owb run <project.json> --frames N [--out DIR] [--wav FILE]\n\
     \x20              [--profile NAME] [--fps 60] [--fs 96000]\n\
     \x20              [--look <scope|oracle>]\n\n\
     Loads a project graph, evaluates N frames headlessly and optionally writes\n\
     a WAV of the stream and one PNG per frame (frame_0000.png ...) — the\n\
     photoreal CRT look as RGB PNGs by default, the grayscale oracle raster with\n\
     --look oracle.\n\n\
     options:\n  \
     --frames N        frames to evaluate (required)\n  \
     --out DIR         write one PNG per evaluated frame into DIR\n  \
     --wav FILE        write the evaluated frames as a 24-bit stereo WAV\n  \
     --profile NAME    scope preset for the PNGs, default ideal-dc\n  \
     --fps <hz>        frame rate, gives n = round(fs / fps), default 60\n  \
     --fs <hz>         stream rate of the evaluated frames, default 96000\n  \
     --look <name>     scope (photoreal RGB, default) or oracle (grayscale)\n\n\
     A scan node's n parameter overrides the frame budget: the summary reports\n\
     the frame length that was actually evaluated.\n\n\
     A relative import-* path in the graph means a file beside the graph itself:\n\
     it resolves against the graph file's directory, not the current one."
}

/// What a successful run did; printed as a single line.
#[derive(Debug)]
struct Summary {
    /// Nodes in the compiled plan.
    nodes: usize,
    /// Frames evaluated.
    frames: usize,
    /// Samples per frame as evaluated: `n = round(fs / fps)`, unless a `scan`
    /// node's `n` parameter overrode the budget.
    n: u32,
    /// Stream rate of the evaluated frames.
    fs: f64,
    /// Frame rate the evaluated frames play at, `fs / n` (not the requested
    /// `--fps`, which a `scan` node's `n` can override).
    fps: f64,
    /// Preset the PNGs were rendered with.
    profile: String,
    /// Directory holding `frame_0000.png` …, if `--out` was given.
    out: Option<PathBuf>,
    /// WAV written alongside the frames, if `--wav` was given.
    wav: Option<PathBuf>,
}

/// A rate as the summary prints it: whole numbers bare, otherwise three decimals
/// with trailing zeros trimmed (`96000 / 1574` -> `60.991`).
fn rate_text(rate: f64) -> String {
    let mut text = format!("{rate:.3}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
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
        let total = (self.frames as u64) * u64::from(self.n);
        write!(
            f,
            "owb run: {} node{}, {} frame{} of {} samples ({} total) @ {} Hz / {} fps, profile {}",
            self.nodes,
            plural(self.nodes),
            self.frames,
            plural(self.frames),
            self.n,
            total,
            self.fs,
            rate_text(self.fps),
            self.profile
        )?;
        match (&self.out, &self.wav) {
            (None, None) => f.write_str(", no outputs"),
            (Some(out), None) => write!(
                f,
                ", {} PNG{} -> {}",
                self.frames,
                plural(self.frames),
                out.display()
            ),
            (None, Some(wav)) => write!(f, ", wav -> {}", wav.display()),
            (Some(out), Some(wav)) => write!(
                f,
                ", {} PNG{} -> {} + wav -> {}",
                self.frames,
                plural(self.frames),
                out.display(),
                wav.display()
            ),
        }
    }
}

/// Parsed command line.
struct Args {
    project: PathBuf,
    frames: usize,
    out: Option<PathBuf>,
    wav: Option<PathBuf>,
    profile: String,
    fps: f64,
    fs: f64,
    /// `--look <scope|oracle>`: which raster the `--out` PNGs carry.
    look: Look,
}

fn parse_args(args: &[String]) -> Result<Args, Fail> {
    let mut project: Option<PathBuf> = None;
    let mut frames: Option<usize> = None;
    let mut out: Option<PathBuf> = None;
    let mut wav: Option<PathBuf> = None;
    let mut profile: Option<String> = None;
    let mut fps = DEFAULT_FPS;
    let mut fs = DEFAULT_FS;
    let mut look = Look::Scope;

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
            "--frames" => {
                let v = option_value(args, &mut i, inline, "--frames")?;
                frames = Some(parse_frames(&v)?);
            }
            "--out" => out = Some(PathBuf::from(option_value(args, &mut i, inline, "--out")?)),
            "--wav" => wav = Some(PathBuf::from(option_value(args, &mut i, inline, "--wav")?)),
            "--profile" => profile = Some(option_value(args, &mut i, inline, "--profile")?),
            "--fps" => {
                let v = option_value(args, &mut i, inline, "--fps")?;
                fps = parse_rate(&v, "--fps")?;
            }
            "--fs" => {
                let v = option_value(args, &mut i, inline, "--fs")?;
                fs = parse_stream_rate(&v, "--fs")?;
            }
            "--look" => {
                let v = option_value(args, &mut i, inline, "--look")?;
                look = Look::parse(&v)?;
            }
            other if other.len() > 1 && other.starts_with('-') => {
                return Err(Fail::usage(format!("unknown option {other:?}")));
            }
            _ => {
                if project.is_some() {
                    return Err(Fail::usage(format!("unexpected extra argument {raw:?}")));
                }
                project = Some(PathBuf::from(&raw));
            }
        }
    }

    let project = match project {
        Some(p) if p.as_os_str().is_empty() => {
            return Err(Fail::usage("<project.json> must not be empty"));
        }
        Some(p) => p,
        None => return Err(Fail::usage("missing <project.json> argument")),
    };
    let frames = match frames {
        Some(f) => f,
        None => return Err(Fail::usage("missing --frames N")),
    };
    let out = match out {
        Some(p) if p.as_os_str().is_empty() => return Err(Fail::usage("--out must not be empty")),
        other => other,
    };
    let wav = match wav {
        Some(p) if p.as_os_str().is_empty() => return Err(Fail::usage("--wav must not be empty")),
        other => other,
    };
    // `--wav` equal to the input would replace the project with the stream and exit 0
    // (issue #60); refuse before the read. `--out` is a directory of frames, not a file.
    refuse_overwriting(&project, &[("--wav", wav.as_deref())])?;

    Ok(Args {
        project,
        frames,
        out,
        wav,
        profile: profile.unwrap_or_else(|| ScopeProfile::ideal_dc().name),
        fps,
        fs,
        look,
    })
}

/// Total samples for `frames` frames of `n`, range-checked against the budget.
fn total_samples(frames: usize, n: u32) -> Result<u64, Fail> {
    let total = (frames as u64).checked_mul(u64::from(n)).ok_or_else(|| {
        Fail::usage(format!(
            "--frames {frames} x {n} samples per frame overflows"
        ))
    })?;
    if total > MAX_TOTAL_SAMPLES {
        return Err(Fail::usage(format!(
            "--frames {frames} x {n} samples per frame = {total} samples \
             (limit {MAX_TOTAL_SAMPLES})"
        )));
    }
    Ok(total)
}

/// Resolve every file-backed `import-*` node of `graph` against `base`.
///
/// `base` is the graph file's own directory — the anchor a relative import path in a
/// graph document means (issue #104). [`find_import_path`] returns the directory-relative
/// file when it exists, otherwise the longest trailing sub-path that does (so a graph
/// authored against a project root keeps working), otherwise the path as written, which
/// is what [`check_imports`] then reports. Absolute paths, an empty `base` (a graph named
/// in the current directory) and `import-parametric`'s path-free spec are left alone, so a
/// graph with no file imports — and one that already stores absolute paths — runs exactly
/// as before, and resolving twice is the same as resolving once.
fn resolve_import_paths(graph: &mut Graph, base: &Path) {
    for node in &mut graph.nodes {
        if is_file_import_kind(&node.kind) {
            node.text = find_import_path(&node.text, base);
        }
    }
}

/// Fail when a file-backed `import-*` node of `graph` could not read or parse its file.
///
/// [`ImportModule`](owb_graph::modules::ImportModule) reads the file once, at construction,
/// and keeps the failure in `last_error`; its `eval` then returns an empty `Geo`. The
/// [`Plan`](owb_graph::Plan) owns those modules without exposing them, so the only way to
/// hear the error is to read the file again: [`check_import`] is the same reader with the
/// same `ImportOptions` and the same message, so this check cannot disagree with what the
/// plan swallowed. The cost is one extra read per import node in a one-shot CLI run.
///
/// The node list is the graph's own [`is_file_import_kind`] set — the catalogue's
/// definition of "reads a file" — so no importer list is duplicated here and
/// `import-parametric`, whose `text` is a curve spec rather than a path, is not
/// misdiagnosed as a missing file.
fn check_imports(graph: &Graph) -> Result<(), Fail> {
    for node in &graph.nodes {
        if !is_file_import_kind(&node.kind) {
            continue;
        }
        if let Err(err) = check_import(&node.kind, &node.text) {
            return Err(Fail::failed(format!(
                "import node {:?} failed: {err}",
                node.id
            )));
        }
    }
    Ok(())
}

/// Prepare `--out` for one PNG per frame (issues #79, #80).
///
/// Three things used to go wrong with a directory of frames:
///
/// - `--out` naming an existing *file* composed `o/r.png/frame_0000.png` and reported
/// `File exists (os error 17)` about a path that never existed (#80). A file where a
/// directory belongs is a bad command line: exit 2, and the message says so.
/// - the directory was never created, so `--out fresh/dir` failed on the first write.
/// - a second, shorter run left the longer run's `frame_*.png` behind (#79), and a
/// consumer globbing `frame_*.png` silently read stale frames. Remove them before
/// the first write, so the directory afterwards holds exactly this run's frames.
fn prepare_out_dir(dir: &Path) -> Result<(), Fail> {
    match std::fs::metadata(dir) {
        Ok(meta) if !meta.is_dir() => {
            return Err(Fail::usage(format!(
                "--out {} is a file, not a directory",
                dir.display()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir)
                .map_err(|e| Fail::failed(format!("cannot create --out {}: {e}", dir.display())))?;
        }
        Err(e) => {
            return Err(Fail::failed(format!(
                "cannot read --out {}: {e}",
                dir.display()
            )));
        }
    }

    let entries = std::fs::read_dir(dir)
        .map_err(|e| Fail::failed(format!("cannot read --out {}: {e}", dir.display())))?;
    for entry in entries {
        let entry =
            entry.map_err(|e| Fail::failed(format!("cannot read --out {}: {e}", dir.display())))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_frame_png(name) {
            continue;
        }
        // A stale frame this run will overwrite is removed too: the frame count can
        // shrink, and a stale file that is still there is the bug being fixed.
        let path = entry.path();
        if path.is_dir() {
            continue;
        }
        std::fs::remove_file(&path)
            .map_err(|e| Fail::failed(format!("cannot remove stale {}: {e}", path.display())))?;
    }
    Ok(())
}

/// Whether `name` is one of the frame PNGs this command writes: `frame_<digits>.png`.
///
/// Only files this command could have written are removed from `--out`; anything else
/// the user keeps there (`notes.txt`, `thumb.png`, a subdirectory) is left alone.
fn is_frame_png(name: &str) -> bool {
    match name
        .strip_prefix("frame_")
        .and_then(|r| r.strip_suffix(".png"))
    {
        Some(digits) => !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// Write one frame's raster, with the buffer-size check that keeps `save_png`'s
/// / `save_png_rgb`'s `assert_eq!` unreachable from the CLI.
fn write_frame_png(
    dir: &Path,
    k: u64,
    sim_res: u32,
    look: Look,
    image: &[u8],
) -> Result<PathBuf, Fail> {
    let want = look.frame_bytes(sim_res);
    if image.len() != want {
        return Err(Fail::failed(format!(
            "simulator returned {} bytes for a {}x{} {} raster (frame {k})",
            image.len(),
            sim_res,
            sim_res,
            look.name()
        )));
    }
    let path = dir.join(format!("frame_{k:04}.png"));
    let written = match look {
        Look::Scope => save_png_rgb(&path, sim_res, image),
        Look::Oracle => save_png(&path, sim_res, image),
    };
    written.map_err(|e| Fail::failed(format!("cannot write {}: {e}", path.display())))?;
    Ok(path)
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

    // `--fs`/`--fps` give the *requested* frame budget; a `scan` node's `n` may
    // override it, so `n` is taken from the frames that were actually evaluated
    // (below) and only the early range checks use the requested value.
    let requested_n = frame_len(args.fs, args.fps, "stream")?;
    total_samples(args.frames, requested_n)?;

    // Load -> resolve -> validate. Both failure modes name the project file.
    let src = fs::read_to_string(&args.project)
        .map_err(|e| Fail::failed(format!("cannot read {}: {e}", args.project.display())))?;
    let mut graph = Graph::from_json(&src)
        .map_err(|e| Fail::failed(format!("cannot load {}: {e}", args.project.display())))?;
    // A relative `import-*` path in the graph means "beside this graph file", not "beside
    // the shell that invoked owb" (issue #104): resolve before `compile` builds the
    // importers, so the plan reads the same files the check below reads. `path.parent()` is
    // `""` for a graph named in the current directory, which leaves the paths as written.
    resolve_import_paths(
        &mut graph,
        args.project.parent().unwrap_or_else(|| Path::new("")),
    );
    let registry = Registry::builtin();
    let mut plan = graph
        .compile(&registry)
        .map_err(|e| Fail::failed(format!("cannot compile {}: {e}", args.project.display())))?;
    // Before evaluating anything: a broken import is an operator error, not a
    // blank frame (issue #25). Compile ran first so structural errors win.
    check_imports(&graph)?;

    // The frame directory is prepared once, after the load (a failed load must not leave
    // an empty `--out` behind): created if missing, refused if it is a file, and cleared
    // of the previous run's `frame_*.png` (issues #79, #80).
    if let Some(dir) = &args.out {
        prepare_out_dir(dir)?;
    }

    let profile_name = profile.name.clone();
    // The frame stream is the evaluated stream: the analog chain derives its
    // filters and the beam its `dt` from `profile.fs`, so hand it `--fs`.
    // `--look scope` builds the tube from `CrtLook::default()`; `--look oracle`
    // is `ScopeSim::new`, the grayscale self-test raster.
    profile.fs = args.fs;
    let mut sim = args.out.as_ref().map(|_| match args.look {
        Look::Scope => ScopeSim::with_look(&profile, CrtLook::default()),
        Look::Oracle => ScopeSim::new(&profile),
    });

    let mut wav_frames: Vec<Frame> = Vec::new();
    let mut n = requested_n;
    let mut evaluated = 0usize;
    for k in 0..args.frames as u64 {
        let ctx = FrameCtx::new(k, requested_n, args.fs);
        let frame = plan
            .eval_frame(&ctx)
            .map_err(|e| Fail::failed(format!("frame {k}: {e}")))?;

        // `Frame::n` is the truth about what this frame holds (a `scan` node's
        // `n` wins over `FrameCtx::n`). The first frame also re-checks the
        // memory budget against the length the graph really allocated; a later
        // frame that disagrees would make the stream — and its WAV — unreadable
        // at any single `n`, so that is an error rather than a mixed report.
        if evaluated == 0 {
            if frame.n == 0 {
                return Err(Fail::failed(format!(
                    "frame {k} holds no samples: the graph produced an empty frame"
                )));
            }
            if frame.n != requested_n {
                total_samples(args.frames, frame.n)?;
                n = frame.n;
            }
        } else if frame.n != n {
            return Err(Fail::failed(format!(
                "frame {k} holds {} samples but frame 0 held {n}: the graph changed \
                 its frame length mid-run",
                frame.n
            )));
        }
        evaluated += 1;

        if let Some(sim) = sim.as_mut() {
            let image = render_frame(sim, &frame, args.look);
            if let Some(dir) = &args.out {
                write_frame_png(dir, k, sim.res, args.look, &image)?;
            }
        }
        if args.wav.is_some() {
            wav_frames.push(frame);
        }
    }

    if let Some(wav) = &args.wav {
        write_wav(wav, &wav_frames, args.fs)
            .map_err(|e| Fail::failed(format!("cannot write {}: {e}", wav.display())))?;
    }

    Ok(Summary {
        nodes: plan.len(),
        frames: evaluated,
        n,
        fs: args.fs,
        // `n` samples at `--fs` is the rate these frames play at; `--fps` only
        // proposed the budget.
        fps: args.fs / f64::from(n),
        profile: profile_name,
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
            eprintln!("owb run: {}", fail.msg);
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
    use owb_graph::Node;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// `\x89PNG\r\n\x1a\n`.
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// A temp directory named with the process id, removed when the guard drops.
    struct Scratch {
        base: PathBuf,
    }

    impl Scratch {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let mut p = std::env::temp_dir();
            p.push(format!("owb-cli-run-{}-{seq}-{tag}", std::process::id()));
            std::fs::create_dir_all(&p).expect("create scratch dir");
            Self { base: p }
        }

        fn file(&self, name: &str) -> PathBuf {
            self.base.join(name)
        }

        /// Write `body` to `name` inside the scratch dir and return its path.
        fn write(&self, name: &str, body: &str) -> PathBuf {
            let p = self.file(name);
            std::fs::write(&p, body).expect("write scratch file");
            p
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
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

    /// The smallest graph that reaches a frame sink: text -> fit -> scan.
    fn text_fit_scan() -> Graph {
        let mut graph = Graph::new();
        let text = graph.add_node(Node::new("text", "text").with_text("HI"));
        let fit = graph.add_node(Node::new("fit", "fit"));
        let scan = graph.add_node(Node::new("scan", "scan"));
        graph.connect((text, 0), (fit, 0));
        graph.connect((fit, 0), (scan, 0));
        graph
    }

    /// Serialise `graph` into the scratch dir as a project file.
    fn project_file(scratch: &Scratch, graph: &Graph) -> PathBuf {
        scratch.write("project.json", &graph_json(graph))
    }

    /// `graph` as the JSON a project/graph file holds.
    fn graph_json(graph: &Graph) -> String {
        graph.to_json_pretty().expect("serialise the test graph")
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
    /// `owb-cli` has no PNG decoder of its own (no `png` dependency), and IHDR
    /// is the authoritative statement of the file's pixel format: the encoder in
    /// `owb_sim::render` writes the bytes it is given verbatim, which the
    /// `owb-sim` tests decode and compare.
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

    /// The look the CLI builds for `--look scope`, rendering frame 0 of the
    /// project's graph: the pixels behind the RGB PNGs.
    fn scope_image(project: &Path, n: u32, fs: f64) -> Vec<u8> {
        let src = std::fs::read_to_string(project).expect("read the project for the green check");
        let graph = Graph::from_json(&src).expect("load the project for the green check");
        let registry = Registry::builtin();
        let mut plan = graph
            .compile(&registry)
            .expect("compile the project for the green check");
        let frame = plan
            .eval_frame(&FrameCtx::new(0, n, fs))
            .expect("evaluate frame 0 for the green check");
        let mut profile = ScopeProfile::ideal_dc();
        profile.fs = fs;
        let mut sim = ScopeSim::with_look(&profile, CrtLook::default());
        sim.render_rgb(&frame)
    }

    /// Number of files in `dir` (0 when it does not exist).
    fn file_count(dir: &Path) -> usize {
        std::fs::read_dir(dir).map_or(0, |entries| entries.filter_map(Result::ok).count())
    }

    /// The smallest graph that reaches a frame sink through a file import:
    /// `import-<kind>` -> fit -> scan.
    fn import_fit_scan(kind: &str, path: &Path) -> Graph {
        let mut graph = Graph::new();
        let import = graph
            .add_node(Node::new("drawing", kind).with_text(path.to_string_lossy().to_string()));
        let fit = graph.add_node(Node::new("fit", "fit"));
        let scan = graph.add_node(Node::new("scan", "scan"));
        graph.connect((import, 0), (fit, 0));
        graph.connect((fit, 0), (scan, 0));
        graph
    }

    #[test]
    fn run_project_writes_frame_pngs_and_wav() {
        let scratch = Scratch::new("frames-wav");
        let graph = text_fit_scan();
        let project = project_file(&scratch, &graph);
        let out = scratch.file("frames");
        let wav = scratch.file("stream.wav");
        let frames = 4usize;

        let summary = execute(&args(&[
            project.to_str().unwrap(),
            "--frames",
            "4",
            "--out",
            out.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("the temp project must run");

        assert_eq!(summary.nodes, 3, "text -> fit -> scan is three nodes");
        assert_eq!(summary.frames, frames);
        assert_eq!(summary.n, 1600, "n = round(96000 / 60)");
        assert_eq!(summary.fs, 96_000.0, "--fs defaults to 96000");
        assert_eq!(summary.fps, 60.0, "--fps defaults to 60");
        assert_eq!(summary.profile, "ideal-dc", "profile defaults to ideal-dc");
        assert_eq!(summary.out.as_deref(), Some(out.as_path()));
        assert_eq!(summary.wav.as_deref(), Some(wav.as_path()));
        assert_eq!(
            summary.to_string().lines().count(),
            1,
            "summary is one line: {summary}"
        );

        // frame_0000.png .. frame_0003.png, and nothing else in the dir.
        for k in 0..frames as u64 {
            let path = out.join(format!("frame_{k:04}.png"));
            let bytes = read_png(&path);
            assert_eq!(
                png_size(&bytes),
                (1024, 1024),
                "raster edge must be ScopeProfile::res"
            );
            assert_eq!(
                png_color_type(&bytes),
                2,
                "the default --look scope writes RGB PNGs, not the grayscale oracle"
            );
            assert_eq!(png_bit_depth(&bytes), 8, "8 bits per channel");
            assert!(
                bytes.len() > 500,
                "{} must carry image data, got {} bytes",
                path.display(),
                bytes.len()
            );
        }
        assert_eq!(
            file_count(&out),
            frames,
            "one PNG per frame, no other files"
        );

        // The WAV carries the same frames: frames * n * 2 channel samples.
        let reader = WavReader::open(&wav).expect("the written WAV must open");
        let spec = reader.spec();
        assert_eq!(spec.channels, 2, "stereo, left = X, right = Y");
        assert_eq!(spec.bits_per_sample, 24, "24-bit PCM");
        assert_eq!(spec.sample_format, SampleFormat::Int, "integer PCM");
        assert_eq!(spec.sample_rate, 96_000, "the --fs default");
        assert_eq!(
            reader.len() as u64,
            frames as u64 * 1600 * 2,
            "frames * n * channels"
        );
    }

    #[test]
    fn run_without_outputs_is_a_dry_run() {
        let scratch = Scratch::new("dry");
        let graph = text_fit_scan();
        let project = project_file(&scratch, &graph);
        let p = project.to_str().unwrap().to_string();

        // Inline `--flag=value` forms and a non-default clock.
        let summary = execute(&args(&[&p, "--frames=2", "--fs=48000", "--fps=120"]))
            .expect("a run without outputs must still evaluate the graph");
        assert_eq!(summary.frames, 2);
        assert_eq!(summary.n, 400, "n = round(48000 / 120)");
        assert_eq!(summary.fs, 48_000.0);
        assert_eq!(summary.fps, 120.0);
        assert_eq!(summary.out, None, "no --out, no PNGs");
        assert_eq!(summary.wav, None, "no --wav, no WAV");
        assert!(
            summary.to_string().contains("no outputs"),
            "summary names the missing outputs: {summary}"
        );

        assert_exit(run(&args(&[&p, "--frames", "1"])), 0);
    }

    #[test]
    fn run_malformed_json_is_exit_1() {
        let scratch = Scratch::new("malformed");
        let project = scratch.write("project.json", "{ this is not a graph ");
        let out = scratch.file("frames");
        let argv = args(&[
            project.to_str().unwrap(),
            "--frames",
            "1",
            "--out",
            out.to_str().unwrap(),
        ]);

        assert_exit(run(&argv), 1);
        assert!(!out.exists(), "a failed load must not create the --out dir");

        let fail = execute(&argv).expect_err("malformed JSON must be an error, not a panic");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("cannot load"),
            "message explains the failure: {}",
            fail.msg
        );
        assert!(
            fail.msg.contains("json"),
            "message names the JSON error: {}",
            fail.msg
        );
    }

    #[test]
    fn run_missing_project_file_is_exit_1_not_panic() {
        let scratch = Scratch::new("missing");
        let project = scratch.file("does-not-exist.json");

        let argv = args(&[project.to_str().unwrap(), "--frames", "1"]);
        assert_exit(run(&argv), 1);

        let fail = execute(&argv).expect_err("a missing project must be an error");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("cannot read"),
            "message explains the failure: {}",
            fail.msg
        );
    }

    #[test]
    fn run_compile_and_eval_errors_are_exit_1() {
        let scratch = Scratch::new("compile");

        // Empty graph -> EmptyGraph at compile.
        let empty = scratch.write("empty.json", "{\"nodes\":[],\"edges\":[]}");
        let argv = args(&[empty.to_str().unwrap(), "--frames", "1"]);
        assert_exit(run(&argv), 1);
        let fail = execute(&argv).expect_err("an empty graph must not compile");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("cannot compile"),
            "message explains the failure: {}",
            fail.msg
        );

        // A geometry sink compiles but carries no frame -> NoFrame at eval.
        let mut graph = Graph::new();
        let text = graph.add_node(Node::new("text", "text").with_text("HI"));
        let fit = graph.add_node(Node::new("fit", "fit"));
        graph.connect((text, 0), (fit, 0));
        let project = project_file(&scratch, &graph);
        let argv = args(&[project.to_str().unwrap(), "--frames", "1"]);
        assert_exit(run(&argv), 1);
        let fail = execute(&argv).expect_err("a geometry sink must not yield a frame");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("frame 0"),
            "message names the failing frame: {}",
            fail.msg
        );
        assert!(
            fail.msg.contains("no frame"),
            "message explains the failure: {}",
            fail.msg
        );
    }

    #[test]
    fn run_unknown_profile_is_exit_1() {
        let scratch = Scratch::new("profile");
        let graph = text_fit_scan();
        let project = project_file(&scratch, &graph);
        let out = scratch.file("frames");
        let argv = args(&[
            project.to_str().unwrap(),
            "--frames",
            "1",
            "--profile",
            "no-such-scope",
            "--out",
            out.to_str().unwrap(),
        ]);

        assert_exit(run(&argv), 1);
        assert!(!out.exists(), "a failed run must not create the --out dir");

        let fail = execute(&argv).expect_err("an unknown profile must be an error");
        assert_eq!(fail.code, 1, "unknown profile is an exit-1 failure");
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
    fn run_bad_arguments_exit_2() {
        let scratch = Scratch::new("usage");
        let graph = text_fit_scan();
        let project = project_file(&scratch, &graph);
        let p = project.to_str().unwrap().to_string();
        let out = scratch.file("frames");

        let cases: [(&str, Vec<String>); 13] = [
            ("missing project", args(&[])),
            ("missing --frames", args(&[&p])),
            ("unknown option", args(&[&p, "--frames", "2", "--bogus"])),
            (
                "extra positional",
                args(&[&p, "stray.json", "--frames", "2"]),
            ),
            ("--frames 0", args(&[&p, "--frames", "0"])),
            ("--frames not a number", args(&[&p, "--frames", "many"])),
            ("--frames too many", args(&[&p, "--frames", "1000000"])),
            ("--fs 0", args(&[&p, "--frames", "2", "--fs", "0"])),
            ("--fps 0", args(&[&p, "--frames", "2", "--fps", "0"])),
            ("dangling --out", args(&[&p, "--frames", "2", "--out"])),
            ("empty --out", args(&[&p, "--frames", "2", "--out", ""])),
            ("dangling --look", args(&[&p, "--frames", "2", "--look"])),
            ("empty --look", args(&[&p, "--frames", "2", "--look", ""])),
        ];

        for (what, argv) in cases {
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
            assert_exit(run(&argv), 2);
        }
        assert!(!out.exists(), "no PNGs for any bad command line");
    }

    #[test]
    fn run_default_look_writes_rgb_pngs_with_a_green_trace() {
        let scratch = Scratch::new("look-scope");
        let graph = text_fit_scan();
        let project = project_file(&scratch, &graph);
        let out = scratch.file("frames");

        let summary = execute(&args(&[
            project.to_str().unwrap(),
            "--frames",
            "2",
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("the default look must render");
        assert_eq!(summary.frames, 2);

        for k in 0..2u64 {
            let path = out.join(format!("frame_{k:04}.png"));
            let bytes = read_png(&path);
            assert_eq!(png_size(&bytes), (1024, 1024));
            assert_eq!(
                png_color_type(&bytes),
                2,
                "the default look writes RGB frame PNGs, not the grayscale oracle"
            );
            assert_eq!(png_bit_depth(&bytes), 8);
            assert!(
                bytes.len() > 500,
                "{} must carry the CRT picture, got {} bytes",
                path.display(),
                bytes.len()
            );
        }
        assert_eq!(file_count(&out), 2, "one PNG per frame, no other files");

        // The pixels behind frame_0000.png: `--look scope` is
        // `with_look(.., CrtLook::default())` -> `render_rgb` on the graph's
        // frame 0, and that trace must be P31 green.
        let img = scope_image(&project, 1600, 96_000.0);
        assert_eq!(img.len(), 3 * 1024 * 1024, "RGB8 at the look's 1024 raster");
        let (r, g, b) = brightest_pixel(&img);
        assert!(
            g > r && g > b,
            "the brightest trace pixel must be P31 green, got ({r}, {g}, {b})"
        );
    }

    #[test]
    fn run_look_oracle_writes_grayscale_pngs() {
        let scratch = Scratch::new("look-oracle");
        let graph = text_fit_scan();
        let project = project_file(&scratch, &graph);
        let out = scratch.file("frames");

        execute(&args(&[
            project.to_str().unwrap(),
            "--frames",
            "2",
            "--look",
            "oracle",
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("--look oracle must render");

        for k in 0..2u64 {
            let path = out.join(format!("frame_{k:04}.png"));
            let bytes = read_png(&path);
            assert_eq!(
                png_color_type(&bytes),
                0,
                "{}: --look oracle writes the grayscale self-test raster",
                path.display()
            );
            assert_eq!(png_bit_depth(&bytes), 8);
        }
        assert_eq!(file_count(&out), 2, "one PNG per frame, no other files");
    }

    #[test]
    fn run_look_bogus_is_exit_2() {
        let scratch = Scratch::new("look-bogus");
        let graph = text_fit_scan();
        let project = project_file(&scratch, &graph);
        let out = scratch.file("frames");
        let p = project.to_str().unwrap().to_string();

        for (what, value) in [
            ("unknown look", "bogus"),
            ("look names are lowercase", "Scope"),
        ] {
            let argv = args(&[
                &p,
                "--frames",
                "1",
                "--out",
                out.to_str().unwrap(),
                "--look",
                value,
            ]);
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
        assert!(!out.exists(), "a bad --look must not create the --out dir");
    }

    #[test]
    fn run_look_keeps_the_wav_byte_identical() {
        let scratch = Scratch::new("look-wav");
        let graph = text_fit_scan();
        let project = project_file(&scratch, &graph);

        execute(&args(&[
            project.to_str().unwrap(),
            "--frames",
            "2",
            "--wav",
            scratch.file("scope.wav").to_str().unwrap(),
        ]))
        .expect("the default look must write the WAV");
        execute(&args(&[
            project.to_str().unwrap(),
            "--frames",
            "2",
            "--look",
            "oracle",
            "--wav",
            scratch.file("oracle.wav").to_str().unwrap(),
        ]))
        .expect("the oracle look must write the WAV");

        let a = std::fs::read(scratch.file("scope.wav")).expect("read the scope WAV");
        let b = std::fs::read(scratch.file("oracle.wav")).expect("read the oracle WAV");
        assert!(a == b, "the WAV is the same evaluated stream in both looks");
    }

    /// Issue #25: an `import-*` node that cannot read or parse its file used to
    /// degrade to empty geometry, so `owb run` wrote a blank frame and exited 0.
    #[test]
    fn issue_25_bad_import_is_exit_1_with_the_importer_error() {
        let scratch = Scratch::new("issue-25");
        let out = scratch.file("frames");
        let missing = scratch.file("nope.svg");
        let broken = scratch.write("bad.svg", "this is not svg <<<");

        for (what, path, needle) in [
            ("missing file", missing, "cannot read"),
            ("malformed file", broken, "bad.svg"),
        ] {
            let graph = import_fit_scan("import-svg", &path);
            let project = project_file(&scratch, &graph);
            let argv = args(&[
                project.to_str().unwrap(),
                "--frames",
                "1",
                "--out",
                out.to_str().unwrap(),
            ]);

            assert_exit(run(&argv), 1);
            let fail = execute(&argv).expect_err("a broken import must fail the run");
            assert_eq!(
                fail.code, 1,
                "{what}: an import failure is an exit-1 failure"
            );
            assert!(
                fail.msg.contains("drawing"),
                "{what}: message names the import node: {}",
                fail.msg
            );
            assert!(
                fail.msg.contains("import-svg"),
                "{what}: message names the node kind: {}",
                fail.msg
            );
            assert!(
                fail.msg.contains(needle),
                "{what}: message carries the importer error: {}",
                fail.msg
            );
            assert!(
                !out.exists(),
                "{what}: a broken import must not leave a blank success frame"
            );
        }
    }

    /// Issue #27: a `scan` node's `n` overrides the CLI's `round(fs / fps)`, so the
    /// summary and the WAV must report the frame length that was actually evaluated.
    #[test]
    fn issue_27_scan_n_override_reports_the_real_frame_geometry() {
        let scratch = Scratch::new("issue-27");
        let mut graph = text_fit_scan();
        let scan = graph
            .node_index("scan")
            .expect("the fixture has a scan node");
        graph.nodes[scan].params = vec![800.0];
        let project = project_file(&scratch, &graph);
        let out = scratch.file("frames");
        let wav = scratch.file("sp_n.wav");

        let summary = execute(&args(&[
            project.to_str().unwrap(),
            "--frames",
            "2",
            "--out",
            out.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("a scan node with n = 800 must run");

        assert_eq!(summary.frames, 2, "two frames were evaluated");
        assert_eq!(
            summary.n, 800,
            "the summary reports the evaluated frame length, not round(fs / fps)"
        );
        assert_eq!(
            summary.fps, 120.0,
            "96000 Hz / 800 samples per frame is 120 fps"
        );
        assert!(
            summary.to_string().contains("2 frames of 800 samples"),
            "summary states the real geometry: {summary}"
        );

        // The WAV holds exactly the evaluated frames: 2 x 800 stereo samples.
        let reader = WavReader::open(&wav).expect("the written WAV must open");
        assert_eq!(reader.spec().sample_rate, 96_000);
        assert_eq!(
            reader.len() as u64,
            2 * 800 * 2,
            "two 800-sample frames x 2 channels"
        );

        // `owb sim` splits the stream on n: at the reported n this is two frames.
        let (frames, fs) = crate::wav::read_wav(&wav, summary.n).expect("read the WAV back");
        assert_eq!(fs, 96_000.0);
        assert_eq!(
            frames.len(),
            2,
            "the reported n splits the WAV into 2 frames"
        );
        for (k, frame) in frames.iter().enumerate() {
            assert_eq!(frame.n, 800, "frame {k} holds 800 samples");
            assert_eq!(frame.xy.len(), 2 * 800, "frame {k} is interleaved 2*n");
            assert_eq!(frame.index, k as u64, "frame {k} keeps its index");
        }
        assert_eq!(file_count(&out), 2, "one PNG per frame, no other files");
    }

    #[test]
    fn issue_60_run_refuses_to_overwrite_its_input() {
        // `owb run project.json --wav project.json` replaced the graph with the stream and
        // exited 0 (issue #60).
        let scratch = Scratch::new("clobber");
        let input = project_file(&scratch, &text_fit_scan());
        let before = std::fs::read(&input).expect("the project reads");
        let i = input.to_str().unwrap().to_string();

        let argv = args(&[&i, "--frames", "1", "--wav", &i]);
        let fail = execute(&argv).expect_err("--wav equal to the input must be refused");
        assert_eq!(fail.code, 2, "a usage error, not a write");
        assert!(
            fail.msg.contains("would overwrite the input file") && fail.msg.contains(&i),
            "the message names the option and the source: {}",
            fail.msg
        );
        assert_exit(run(&argv), 2);

        assert_eq!(
            std::fs::read(&input).expect("the source still reads"),
            before,
            "the project must be untouched"
        );
    }

    // ---- issues #79 / #80: the frame directory is cleaned and never a file ----

    #[test]
    fn issue_79_shorter_run_leaves_no_stale_frames() {
        // `owb run g.json --frames 5 --out d` then `--frames 2 --out d` said "2 PNGs" while
        // d still held frame_0002..0004 from the longer run: a consumer globbing
        // `frame_*.png` silently read stale frames (issue #79).
        let scratch = Scratch::new("stale-frames");
        let project = project_file(&scratch, &text_fit_scan());
        let out = scratch.file("frames");
        let p = project.to_str().unwrap().to_string();
        let o = out.to_str().unwrap().to_string();

        execute(&args(&[&p, "--frames", "5", "--out", &o]))
            .expect("the long run writes five frames");
        assert_eq!(file_count(&out), 5, "five frames after the long run");
        assert!(out.join("frame_0004.png").exists());

        // A file of the user's own in the same directory is not a frame and is not touched.
        let keep = out.join("notes.txt");
        std::fs::write(&keep, "keep me").expect("write the decoy file");

        let summary = execute(&args(&[&p, "--frames", "2", "--out", &o]))
            .expect("the short run writes two frames");
        assert_eq!(
            summary.to_string().matches("2 PNGs").count(),
            1,
            "the summary reports two PNGs: {summary}"
        );

        // Exactly this run's frames remain: the old frame_0002..0004 are gone.
        assert_eq!(
            file_count(&out),
            3,
            "two frame PNGs + the decoy, nothing else: {:?}",
            std::fs::read_dir(&out)
                .map(|entries| entries
                    .filter_map(Result::ok)
                    .map(|e| e.file_name())
                    .collect::<Vec<_>>())
                .unwrap_or_default()
        );
        for k in 0..2u64 {
            assert!(
                out.join(format!("frame_{k:04}.png")).exists(),
                "frame {k} of the short run is written"
            );
        }
        assert!(
            !out.join("frame_0002.png").exists(),
            "frame 2 of the long run must be gone"
        );
        assert!(keep.exists(), "the user's own file is left alone");

        // A fresh directory is created rather than failing on the first write.
        let fresh = scratch.file("fresh/nested");
        execute(&args(&[
            &p,
            "--frames",
            "1",
            "--out",
            fresh.to_str().unwrap(),
        ]))
        .expect("--out must create a missing directory");
        assert!(
            fresh.join("frame_0000.png").exists(),
            "--out nested/dirs holds the frame"
        );
    }

    #[test]
    fn issue_80_out_naming_a_file_is_a_usage_error() {
        // `owb run g.json --out o/r.png` (o/r.png an existing file) composed
        // `o/r.png/frame_0000.png` and reported `File exists (os error 17)` about a path
        // that never existed, exit 1 (issue #80). A file where a directory belongs is a
        // bad command line.
        let scratch = Scratch::new("out-is-file");
        let project = project_file(&scratch, &text_fit_scan());
        let p = project.to_str().unwrap().to_string();
        let file = scratch.file("r.png");
        std::fs::write(&file, "not a directory").expect("write the file");
        let f = file.to_str().unwrap().to_string();

        let fail = execute(&args(&[&p, "--frames", "2", "--out", &f]))
            .expect_err("--out naming a file must be refused");
        assert_eq!(fail.code, 2, "a usage error, not an I/O failure");
        assert_eq!(
            fail.msg,
            format!("--out {f} is a file, not a directory"),
            "the message names the path and what it is"
        );
        assert_exit(run(&args(&[&p, "--frames", "2", "--out", &f])), 2);
        assert_eq!(
            std::fs::read_to_string(&file).expect("the file still reads"),
            "not a directory",
            "the refused run must not touch the file"
        );
    }

    // ---- issue #83: `1 frames` / `1 PNGs` in the run summary ----

    #[test]
    fn issue_83_run_summary_pluralises() {
        // `owb run` printed "1 frames of 1600 samples" and "1 PNGs" (issue #83).
        let scratch = Scratch::new("plural");
        let project = project_file(&scratch, &text_fit_scan());
        let out = scratch.file("frames");
        let summary = execute(&args(&[
            project.to_str().unwrap(),
            "--frames",
            "1",
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("a one-frame run must evaluate");

        let text = summary.to_string();
        assert_eq!(summary.frames, 1);
        assert!(
            text.contains("3 nodes, 1 frame of 1600 samples"),
            "one frame reads as `1 frame of …`: {text}"
        );
        assert!(
            text.contains("1 PNG ->"),
            "one PNG reads as `1 PNG -> …`: {text}"
        );
        assert!(
            !text.contains("1 frames") && !text.contains("1 PNGs"),
            "no unpluralised count survives: {text}"
        );

        // Many keep the plural, nodes included (`1 nodes` cannot happen here: the
        // fixture is three, so the plural form is what must show).
        let many = execute(&args(&[
            project.to_str().unwrap(),
            "--frames",
            "2",
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("a two-frame run must evaluate");
        assert!(
            many.to_string().contains("2 frames of 1600 samples"),
            "{many}"
        );
        assert!(many.to_string().contains("2 PNGs ->"), "{many}");
    }

    // ---- issue #104: relative import paths belong to the graph file, not the CWD ----

    /// A real SVG (one stroked rect, one diagonal): geometry that must draw a trace.
    const LOGO: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
  <rect x="10" y="10" width="80" height="80" fill="none" stroke="black" stroke-width="2"/>
  <path d="M10 90 L90 10" fill="none" stroke="black"/>
</svg>
"#;

    /// Serialises the tests that change the process working directory: it is one global,
    /// so a parallel test resolving a relative path would otherwise race them.
    static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The process working directory set to `dir` for as long as the guard lives.
    ///
    /// Issue #104 is about *where the process stands*, so the regression tests have to
    /// stand somewhere else; `Drop` restores the directory even if an assertion fires.
    struct InDir {
        before: PathBuf,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl InDir {
        fn new(dir: &Path) -> Self {
            let lock = CWD_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
            let before = std::env::current_dir().expect("read the current working directory");
            std::env::set_current_dir(dir).expect("enter the temp working directory");
            Self {
                before,
                _lock: lock,
            }
        }
    }

    impl Drop for InDir {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.before);
        }
    }

    /// Issue #104: `owb run <graph.json>` read a relative `import-*` path against the
    /// process CWD, so a graph authored with `assets/logo.svg` beside it rendered a blank
    /// (or failed) from anywhere else. The anchor is the graph file's own directory.
    #[test]
    fn issue_104_run_resolves_relative_imports_against_the_graph_file() {
        let scratch = Scratch::new("issue-104");
        std::fs::create_dir_all(scratch.file("assets")).expect("create the asset directory");
        scratch.write("assets/logo.svg", LOGO);

        // The same graph twice: the path as an author writes it (`assets/logo.svg`, beside
        // the graph file) and the absolute spelling that always worked. Only the import
        // node's text differs, so the two frames must be identical.
        let relative = scratch.write(
            "relative.json",
            &graph_json(&import_fit_scan("import-svg", Path::new("assets/logo.svg"))),
        );
        let absolute = scratch.write(
            "absolute.json",
            &graph_json(&import_fit_scan(
                "import-svg",
                &scratch.file("assets/logo.svg"),
            )),
        );

        // A temp CWD holding neither the graph nor its assets — the shell of the repro.
        let elsewhere = Scratch::new("issue-104-cwd");
        let out_rel = elsewhere.file("rel");
        let out_abs = elsewhere.file("abs");
        let one_frame = |project: &Path, out: &Path| {
            let summary = execute(&args(&[
                project.to_str().unwrap(),
                "--frames",
                "1",
                "--out",
                out.to_str().unwrap(),
            ]))
            .expect("a graph with a resolvable import must run");
            assert_eq!(summary.frames, 1);
            std::fs::read(out.join("frame_0000.png")).expect("read the written frame")
        };

        let cwd = InDir::new(&elsewhere.base);
        assert!(
            !Path::new("assets/logo.svg").exists(),
            "the temp CWD must not hold the asset, or this test proves nothing"
        );
        let rel = one_frame(&relative, &out_rel);
        let abs = one_frame(&absolute, &out_abs);
        drop(cwd);

        assert_eq!(
            rel, abs,
            "the graph-relative import must render the frame its absolute spelling renders"
        );
        // …and that frame is the drawing, not a silently blank CRT: the imported rect and
        // diagonal leave a P31 trace.
        let (r, g, b) = brightest_pixel(&scope_image(&absolute, 1600, 96_000.0));
        assert!(
            r > 0 || g > 0 || b > 0,
            "the imported SVG must draw, got a blank frame ({r}, {g}, {b})"
        );
    }

    /// Issue #104, the loud half: a missing asset is exit 1 naming the node and the path
    /// the graph file meant, and nothing is written.
    #[test]
    fn issue_104_missing_asset_fails_naming_the_node_and_the_path() {
        let scratch = Scratch::new("issue-104-missing");
        let project = scratch.write(
            "graph.json",
            &graph_json(&import_fit_scan("import-svg", Path::new("assets/nope.svg"))),
        );
        let elsewhere = Scratch::new("issue-104-missing-cwd");
        let out = elsewhere.file("frames");
        let p = project.to_str().unwrap().to_string();
        let o = out.to_str().unwrap().to_string();

        let _cwd = InDir::new(&elsewhere.base);
        let argv = args(&[&p, "--frames", "1", "--out", &o]);
        assert_exit(run(&argv), 1);
        let fail = execute(&argv).expect_err("a missing asset must fail the run");
        assert_eq!(fail.code, 1, "a missing asset is an exit-1 failure");
        for needle in ["drawing", "import-svg", "cannot read", "assets/nope.svg"] {
            assert!(
                fail.msg.contains(needle),
                "missing {needle:?} in {}",
                fail.msg
            );
        }
        // The path reported is the one the graph file meant — beside the graph, not beside
        // the shell — so the message is actionable from any CWD.
        let meant = scratch.file("assets/nope.svg");
        assert!(
            fail.msg.contains(&meant.to_string_lossy().to_string()),
            "the message names the resolved path {}: {}",
            meant.display(),
            fail.msg
        );
        assert!(!out.exists(), "a failed import must write nothing");
    }

    /// Issue #104, the quiet half: a graph with no file imports has nothing to resolve, so
    /// its frames and summary are exactly what they were before, from any directory.
    #[test]
    fn issue_104_graph_without_imports_runs_the_same_from_any_directory() {
        let scratch = Scratch::new("issue-104-noimports");
        let project = project_file(&scratch, &text_fit_scan());
        let p = project.to_str().unwrap().to_string();
        let local = scratch.file("here");
        let elsewhere = Scratch::new("issue-104-noimports-cwd");
        let remote = elsewhere.file("there");

        let run_from = |dir: &Path, out: &Path| {
            let _cwd = InDir::new(dir);
            let summary = execute(&args(&[
                &p,
                "--frames",
                "2",
                "--out",
                out.to_str().unwrap(),
            ]))
            .expect("a graph with no file imports must run");
            assert!(
                summary
                    .to_string()
                    .contains("3 nodes, 2 frames of 1600 samples"),
                "summary unchanged: {summary}"
            );
        };

        run_from(&scratch.base, &local);
        run_from(&elsewhere.base, &remote);

        for k in 0..2u64 {
            let name = format!("frame_{k:04}.png");
            assert_eq!(
                std::fs::read(local.join(&name)).expect("read the local frame"),
                std::fs::read(remote.join(&name)).expect("read the frame made elsewhere"),
                "{name} must be identical from any working directory"
            );
        }
    }
}
