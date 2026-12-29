//! `owb osc render` — one `.osc` file -> WAV / PNG / MP4.
//!
//! ```text
//! owb osc render <file.osc> [--wav out.wav] [--out frame.png] [--video out.mp4]
//! [--beat B] [--beats N] [--bpm 120] [--fs 96000] [--res 1024]
//! [--look scope|oracle]
//! ```
//!
//! The oscillation editor saves one animation per `.osc` file (`docs/project.md` §1), but
//! `owb project render` only plays a whole `.owb` setlist. This command is the one-liner
//! for a single file: parse it with [`parse_osc`], wrap it in a one-cue project
//! ([`one_cue_project`]), and hand that project to the *same* pipeline
//! (`super::pipeline::render`) `owb project render` drives — so the oscillation's
//! beat-driven motion, scope profile and graph evaluation are exactly what a project would
//! give. Nothing here keeps a clock: the engine is a pure function of the beat, so a
//! render is a deterministic list of frames.
//!
//! # The one-cue wrap
//!
//! The oscillation goes in at cue 0 with `length_beats = --beats` (default `4.0`), the
//! project tempo is `--bpm` (default `120`), the transition is `cut` (a one-cue setlist has
//! nothing to blend from), `loop` is `false` and the clock is `internal`. Project settings
//! stay at `ProjectSettings::default`, so a scan node whose `n` is `0` (inherit) takes
//! the project resolution (512 samples); a normal `.osc` sets `n` on its scan node, which
//! fixes the frame budget. `--fs` is the stream rate of the frames, not the scan budget
//! (the same division `owb project render` makes).
//!
//! # Frame <-> beat
//!
//! Every frame is `n = engine.samples_per_frame()` samples at `fs` Hz, so a frame lasts
//! `n / fs` seconds and
//!
//! ```text
//! beats_per_frame = (n / fs) . (bpm / 60)
//! ```
//!
//! Frame `k` is rendered at the **middle** of the beat span it covers,
//! `beat = (k + 0.5) . beats_per_frame`, except that the last frame — usually truncated —
//! is sampled at the middle of *its* span. The render is
//! `ceil(beats / beats_per_frame)` frames long. The grid itself lives in the shared
//! pipeline (`super::pipeline::frame_plan`), so it cannot drift from the project one.
//!
//! # Outputs
//!
//! - `--wav`: every frame, back to back, through [`crate::wav::write_wav`] (24-bit stereo,
//! left = X, right = Y). The frames are held in memory, so `frames * n` is checked
//! (`checked_mul`) against the shared memory ceiling before anything is allocated.
//! - `--out`: the PNG of the frame containing `--beat` (default beat 0), rendered from a
//! **fresh** simulator: one frame is one exposure, exactly the frame the WAV carries.
//! `--look scope` is the photoreal CRT RGB PNG, `--look oracle` the grayscale self-test
//! raster, as in `owb render` / `owb project render`.
//! - `--video`: every frame streamed to ffmpeg (H.264, `yuv420p`, RGB24 for the scope look,
//! gray8 for the oracle) at `fs / n` fps and `--res` square — the same pipe
//! `owb project render --video` uses.
//!
//! # Tube and profile
//!
//! `--look scope` renders through the oscillation's **own** `look` (`OscLook::to_crt_look`
//! — exposure, bloom, halo, slow fraction and tail), because a `.osc` file carries its
//! tube and a one-cue project has exactly one. The scope profile is the file's `profile`
//! (validated by the parser); `--fs` and `--res` size its filters and raster.
//!
//! # Exit codes
//!
//! `0` success (one summary line on stdout), `2` bad command line (no output flag, bad
//! number, unknown flag, a `--beat` past the end of the wrap), `1` unreadable file,
//! malformed or invalid `.osc`, an unplayable graph (no scan sink, motion without a
//! transform, …), a graph that draws nothing at all, an engine that cannot evaluate, or
//! an unwritable output. No input can panic: every user string is parsed into `Result`s,
//! and every simulator buffer is length-checked before it is written.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use owb_graph::Graph;
use owb_project::{parse_osc, Cue, Oscillation, Project, Transition};

use super::args::{
    apply_to_oscillation, check_stream_rate, param_clause, parse_param, refuse_overwriting,
    ParamOverride,
};
use super::pipeline::{self, Fail, Look, Request, Subject};

/// Cue length of the one-cue wrap when `--beats` is not given.
const DEFAULT_BEATS: f64 = 4.0;

/// Tempo of the one-cue wrap when `--bpm` is not given (the project default).
const DEFAULT_BPM: f64 = 120.0;

/// Usage text for `--help` and argument errors.
fn usage() -> &'static str {
    "usage: owb osc render <file.osc> [--wav <file.wav>] [--out <file.png>]\n\
     \x20      [--video <file.mp4>] [--beat <B>] [--beats <N>] [--bpm <tempo>]\n\
     \x20      [--fs <hz>] [--res <px>] [--look <scope|oracle>] [--param <id>=<v>]...\n\n\
     Renders one .osc oscillation as a one-cue project: every frame k is rendered at\n\
     beat (k + 0.5) * beats_per_frame, where beats_per_frame = (n / fs) * (bpm / 60)\n\
     and n is the oscillation scan node's sample budget. At least one of --wav /\n\
     --out / --video is required.\n\n\
     options:\n  \
     <file.osc>        the oscillation to render\n  \
     --wav <file.wav>  all frames as a 24-bit stereo WAV (L = X, R = Y)\n  \
     --out <file.png>  the PNG of the frame containing --beat (default beat 0)\n  \
     --video <mp4>     also encode every frame to an H.264 MP4 (ffmpeg)\n  \
     --beat <B>        beat the PNG is taken at, default 0\n  \
     --beats <N>       length of the one-cue wrap in beats, default 4\n  \
     --bpm <tempo>     tempo of the one-cue wrap, 20..=300, default 120\n  \
     --fs <hz>         stream rate of the frames, default 96000\n  \
     --res <px>        raster edge of the PNG / video, default 1024 (max 4096)\n  \
     --look <name>     scope (photoreal RGB, default) or oracle (grayscale)\n  \
     --param <id>=<v>  registry parameter override (repeatable; e.g. morph.t=0.5)"
}

/// Parsed command line (after the `render` subcommand word).
struct Args {
    /// The `.osc` to render.
    input: PathBuf,
    /// `--wav`: every frame as a 24-bit stereo stream.
    wav: Option<PathBuf>,
    /// `--out`: the frame containing `--beat`.
    out: Option<PathBuf>,
    /// `--video`: every frame through ffmpeg.
    video: Option<PathBuf>,
    /// `--beat`: the beat `--out` is taken at.
    beat: f64,
    /// `--beats`: length of the one-cue wrap.
    beats: f64,
    /// `--bpm`: tempo of the one-cue wrap.
    bpm: f64,
    /// `--fs`: stream rate of the frames (the scan budget is the file's).
    fs: f64,
    /// `--res`: raster edge of the PNG / video.
    res: u32,
    /// `--look`: which raster the simulator produces.
    look: Look,
    /// `--param <id>=<value>` overrides, in the order given.
    params: Vec<ParamOverride>,
}

fn parse_args(args: &[String]) -> Result<Args, Fail> {
    let mut input: Option<PathBuf> = None;
    let mut wav: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut video: Option<PathBuf> = None;
    let mut beat = pipeline::DEFAULT_BEAT;
    let mut beats = DEFAULT_BEATS;
    let mut bpm = DEFAULT_BPM;
    let mut fs = pipeline::DEFAULT_FS;
    let mut res = pipeline::DEFAULT_RES;
    let mut look = Look::Scope;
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
            "--wav" => {
                wav = Some(PathBuf::from(pipeline::option_value(
                    args, &mut i, inline, "--wav",
                )?))
            }
            "--out" => {
                out = Some(PathBuf::from(pipeline::option_value(
                    args, &mut i, inline, "--out",
                )?))
            }
            "--video" => {
                video = Some(PathBuf::from(pipeline::option_value(
                    args, &mut i, inline, "--video",
                )?))
            }
            "--beat" => {
                let v = pipeline::option_value(args, &mut i, inline, "--beat")?;
                beat = pipeline::parse_beat(&v)?;
            }
            "--beats" => {
                let v = pipeline::option_value(args, &mut i, inline, "--beats")?;
                beats = pipeline::parse_beats(&v)?;
            }
            "--bpm" => {
                let v = pipeline::option_value(args, &mut i, inline, "--bpm")?;
                bpm = pipeline::parse_bpm(&v)?;
            }
            "--fs" => {
                let v = pipeline::option_value(args, &mut i, inline, "--fs")?;
                // The shared "needs a number / finite and positive" parse, then the
                // WAV-header rule: a rate the file cannot hold is a usage error (#82).
                fs = check_stream_rate(pipeline::parse_rate(&v, "--fs")?, &v, "--fs")?;
            }
            "--res" => {
                let v = pipeline::option_value(args, &mut i, inline, "--res")?;
                res = pipeline::parse_res(&v)?;
            }
            "--look" => {
                let v = pipeline::option_value(args, &mut i, inline, "--look")?;
                look = Look::parse(&v)?;
            }
            "--param" => {
                let v = pipeline::option_value(args, &mut i, inline, "--param")?;
                params.push(parse_param(&v)?);
            }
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
            return Err(Fail::usage("<file.osc> must not be empty"));
        }
        Some(p) => p,
        None => return Err(Fail::usage("missing <file.osc>")),
    };
    let wav = match wav {
        Some(p) if p.as_os_str().is_empty() => return Err(Fail::usage("--wav must not be empty")),
        other => other,
    };
    let out = match out {
        Some(p) if p.as_os_str().is_empty() => return Err(Fail::usage("--out must not be empty")),
        other => other,
    };
    let video = match video {
        Some(p) if p.as_os_str().is_empty() => {
            return Err(Fail::usage("--video must not be empty"));
        }
        other => other,
    };
    if wav.is_none() && out.is_none() && video.is_none() {
        return Err(Fail::usage(
            "nothing to write: give --wav <file.wav>, --out <file.png> and/or --video <file.mp4>",
        ));
    }
    // An output equal to the input would replace the oscillation with the render and exit 0
    // (issue #60); refuse before the read.
    refuse_overwriting(
        &input,
        &[
            ("--wav", wav.as_deref()),
            ("--out", out.as_deref()),
            ("--video", video.as_deref()),
        ],
    )?;

    Ok(Args {
        input,
        wav,
        out,
        video,
        beat,
        beats,
        bpm,
        fs,
        res,
        look,
        params,
    })
}

/// The oscillation as a one-cue project: cue 0, `cut`, `loop: false`, `internal` clock.
///
/// This is the whole wrap: the engine validates the project, compiles the graph once and
/// then answers `frame_at(beat)` with the oscillation's own motion, profile and look —
/// there is no separate single-file engine path to drift from the project one.
fn one_cue_project(osc: &Oscillation, beats: f64, bpm: f64) -> Project {
    let mut project = Project::new(osc.name.clone());
    project.bpm = bpm;
    project.looping = false;
    project.clock = "internal".to_string();
    project.oscillations = vec![osc.clone()];
    project.cues = vec![Cue {
        oscillation: osc.name.clone(),
        scene: None,
        length_beats: beats,
        transition: Transition::cut(),
    }];
    project
}

/// The `motion` clause of the summary line: `motion off`, `motion sway over 2 beats` or
/// `motion custom, 3 tracks`.
fn describe_motion(motion: &owb_project::MotionSpec) -> String {
    match motion.preset {
        owb_project::MotionPreset::Off => return "motion off".to_string(),
        owb_project::MotionPreset::Custom => {
            return format!(
                "motion custom, {} track{}",
                motion.tracks.len(),
                if motion.tracks.len() == 1 { "" } else { "s" }
            )
        }
        preset => format!(
            "motion {} over {} beat{}",
            preset.label(),
            motion.period_beats,
            if motion.period_beats == 1.0 { "" } else { "s" }
        ),
    }
}

/// Refuse a `--beat` past the end of the rendered span (issue #78).
///
/// The beat -> frame lookup used to *clamp*, so `--beat 1000000000` on a 4-beat
/// oscillation printed "frame 374 at beat 1000000000" and exited 0: a pair that
/// describes no frame. A beat outside `[0, total_beats)` is a command-line mistake
/// (exit 2), and the message says where the span ends.
///
/// `what` is the span's owner, `oscillation` or `project`; `total_beats` is the
/// span the render really covers, one pass of the set.
pub(crate) fn check_beat_in_span(beat: f64, total_beats: f64, what: &str) -> Result<(), Fail> {
    if beat < total_beats {
        return Ok(());
    }
    Err(Fail::usage(format!(
        "--beat {beat} is past the end of the {total_beats}-beat {what}: the render \
         covers beats 0 through {total_beats} (the last frame sits just before it)"
    )))
}

/// Refuse a graph whose only sources draw nothing (issue #88).
///
/// `owb convert` has always refused a stroke-less import (exit 1: the file was read,
/// there is simply nothing to scan). An `.osc` whose graph is a single `text` node
/// holding `""` used to render a blank frame and exit 0 — the one path where "nothing
/// drawable" was a success. A graph's sources are its nodes with no incoming edge; when
/// every one of them is an empty or whitespace-only text node, every frame is blank by
/// construction, so the render is refused with `convert`'s wording and exit code.
///
/// `pub(crate)` because `owb project render` runs the same check over each oscillation a
/// cue plays: the rule is one rule, whichever command reads the graph.
pub(crate) fn refuse_nothing_to_draw(graph: &Graph, origin: &Path) -> Result<(), Fail> {
    let sources: Vec<&owb_graph::Node> = graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(i, _)| !graph.edges.iter().any(|e| e.to.0 == *i))
        .map(|(_, node)| node)
        .collect();
    // An empty graph is not this check's business: the engine's own validation names
    // the missing sink.
    if sources.is_empty() {
        return Ok(());
    }
    let blank = |node: &&owb_graph::Node| node.kind == "text" && node.text.trim().is_empty();
    if !sources.iter().all(blank) {
        return Ok(());
    }
    let named: Vec<String> = sources
        .iter()
        .map(|node| format!("{:?}", node.id))
        .collect();
    Err(Fail::failed(format!(
        "{} holds no geometry: text node {} draws nothing (empty or whitespace-only \
         text), nothing to scan",
        origin.display(),
        named.join(" + ")
    )))
}

/// What a successful run did; printed as a single line.
#[derive(Debug)]
struct Summary {
    /// The `.osc` that was rendered.
    file: PathBuf,
    /// The oscillation's name.
    name: String,
    /// The tube profile the render played through.
    profile: String,
    /// The beat-driven motion, as one clause (`motion off`, `motion sway over 2 beats`).
    motion: String,
    /// Length of the one-cue wrap, in beats.
    total_beats: f64,
    /// Frames rendered (`ceil(beats / beats_per_frame)`).
    frames: u64,
    /// Samples per frame.
    frame_len: u32,
    /// Stream rate of the frames.
    fs: f64,
    /// Tempo the grid was built for.
    bpm: f64,
    /// Frames per second, `fs / n`.
    fps: f64,
    /// The beat `--out` was taken at.
    beat: f64,
    /// The frame containing `beat`.
    frame_index: u64,
    /// Raster edge of the PNG / video.
    res: u32,
    /// WAV written, if `--wav` was given.
    wav: Option<PathBuf>,
    /// PNG written, if `--out` was given.
    out: Option<PathBuf>,
    /// MP4 written, if `--video` was given.
    video: Option<PathBuf>,
    /// The effective `--param` clause (empty without overrides).
    params: String,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "owb osc render: {}: oscillation {:?}, {} beats @ {} bpm ({}) -> {} frame{} of \
             {} samples @ {} Hz / {} fps (profile {}{})",
            self.file.display(),
            self.name,
            self.total_beats,
            self.bpm,
            self.motion,
            self.frames,
            if self.frames == 1 { "" } else { "s" },
            self.frame_len,
            self.fs,
            self.fps,
            self.profile,
            self.params,
        )?;
        if self.out.is_some() {
            write!(f, ", frame {} at beat {}", self.frame_index, self.beat)?;
        }
        let mut written: Vec<String> = Vec::new();
        if let Some(wav) = &self.wav {
            written.push(wav.display().to_string());
        }
        if let Some(out) = &self.out {
            written.push(format!("{} ({}x{})", out.display(), self.res, self.res));
        }
        if let Some(video) = &self.video {
            written.push(video.display().to_string());
        }
        write!(f, " -> {}", written.join(" + "))
    }
}

/// Do the work; `Err` carries the exit code and the message.
///
/// The render itself is [`pipeline::render`]: this function reads the `.osc`, wraps it in
/// a one-cue project and turns the pipeline's outcome into this command's summary line.
fn execute(args: &[String]) -> Result<Summary, Fail> {
    let args = parse_args(args)?;

    // 1. The oscillation: read, parse and validate. A malformed or invalid `.osc` is
    // exit 1 with the parser's own message, never a panic.
    let bytes = fs::read(&args.input)
        .map_err(|e| Fail::failed(format!("cannot read {}: {e}", args.input.display())))?;
    let mut osc = parse_osc(&String::from_utf8_lossy(&bytes))
        .map_err(|e| Fail::failed(format!("cannot load {}: {e}", args.input.display())))?;
    let mut params = args.params.clone();
    apply_to_oscillation(&mut osc, &mut params)?;

    // 1b. Nothing drawable is a failure, not a blank frame (issue #88), and a `--beat`
    // outside the one-cue wrap is a bad command line rather than a silently clamped
    // frame (issue #78). Both are checked before a single sample is scanned.
    refuse_nothing_to_draw(&osc.graph, &args.input)?;
    check_beat_in_span(args.beat, args.beats, "oscillation")?;

    // 2. The one-cue wrap, then the shared pipeline — the same engine, frame grid,
    // simulator, WAV writer and ffmpeg pipe `owb project render` runs.
    let project = one_cue_project(&osc, args.beats, args.bpm);
    let request = Request {
        wav: args.wav.clone(),
        out: args.out.clone(),
        video: args.video.clone(),
        beat: args.beat,
        fs: args.fs,
        res: args.res,
        look: args.look,
        music: None,
    };
    let outcome = pipeline::render(&project, &args.input, &request, Subject::Oscillation)?;
    for note in &outcome.mix_notes {
        eprintln!("{note}");
    }

    Ok(Summary {
        file: args.input,
        name: osc.name.clone(),
        profile: outcome.profile,
        motion: describe_motion(&osc.motion),
        total_beats: outcome.total_beats,
        frames: outcome.frames,
        frame_len: outcome.frame_len,
        fs: args.fs,
        bpm: outcome.bpm,
        fps: outcome.fps,
        beat: args.beat,
        frame_index: outcome.frame_index,
        res: args.res,
        wav: args.wav,
        out: args.out,
        video: args.video,
        params: param_clause(&params),
    })
}

pub fn run(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    match args.first().map(String::as_str) {
        Some("render") => {}
        Some(other) => {
            eprintln!("owb osc: unknown subcommand {other:?} (expected render)");
            eprintln!("{}", usage());
            return ExitCode::from(2);
        }
        None => {
            eprintln!("owb osc: missing subcommand (expected render)");
            eprintln!("{}", usage());
            return ExitCode::from(2);
        }
    }
    pipeline::report("owb osc render", usage, execute(&args[1..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::pipeline::{frame_plan, Plan};
    use hound::{SampleFormat, WavReader};
    use owb_core::frame::Frame;
    use owb_project::ProjectEngine;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// `\x89PNG\r\n\x1a\n`.
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

    /// The fixture's frame budget: 800 samples per frame at 96 kHz is 120 fps, so one
    /// frame is `(800 / 96000) * (120 / 60) = 1/60` beat and 4 beats are 240 frames.
    const N: f64 = 800.0;

    /// The fixture tempo, 2 beats per second.
    const BPM: f64 = 120.0;

    /// The fixture length, in beats.
    const BEATS: f64 = 4.0;

    /// Sway, one period every two beats (the `.osc` documented in `docs/project.md` §1).
    const SWAY: &str = r#"{"mode": "sway", "period_beats": 2.0, "amp": 0.10, "phase": 0.0}"#;

    /// No motion: the transform stays at its graph parameters.
    const STILL: &str = r#"{"mode": "off"}"#;

    /// A hand-written `.osc`, shaped like the `owb-project` tests' documents:
    /// `text("A") -> fit -> transform -> scan`. `SCAN` is the scan node's sample budget
    /// and `MOTION` the motion object.
    const OSC_TEMPLATE: &str = r#"{
        "format": "owb.osc/1",
        "name": "tiny",
        "profile": "ideal-dc",
        "graph": {
            "nodes": [
                {"id": "txt", "kind": "text", "params": [], "text": "A"},
                {"id": "fit", "kind": "fit", "params": [0.08]},
                {"id": "xform", "kind": "transform", "params": [0.0, 0.0, 0.0, 1.0, 1.0]},
                {"id": "scan", "kind": "scan", "params": [SCAN]}
            ],
            "edges": [
                {"from": [0, 0], "to": [1, 0]},
                {"from": [1, 0], "to": [2, 0]},
                {"from": [2, 0], "to": [3, 0]}
            ]
        },
        "motion": MOTION
    }"#;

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
                base: format!("owb-cli-osc-{}-{seq}-{tag}", std::process::id()),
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

    /// `run` takes the subcommand word first (`owb osc render …`); `execute` does not.
    fn run_render(argv: &[String]) -> ExitCode {
        let mut full = vec!["render".to_string()];
        full.extend(argv.iter().cloned());
        run(&full)
    }

    /// The hand-written `.osc` with `motion` and a scan budget of `scan_n` samples.
    fn osc_json(motion: &str, scan_n: f64) -> String {
        OSC_TEMPLATE
            .replace("SCAN", &scan_n.to_string())
            .replace("MOTION", motion)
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

    /// One 24-bit quantisation step: the tolerance the WAV round-trip can move a sample.
    fn same_sample(a: f32, b: f32) -> bool {
        (a - b).abs() <= 2e-7
    }

    /// `true` when two frames hold the same length and the same samples (within one
    /// 24-bit quantisation step, so a frame read back from a WAV compares to a raw one).
    fn frames_close(a: &Frame, b: &Frame) -> bool {
        a.n == b.n
            && a.xy.len() == b.xy.len()
            && a.xy
                .iter()
                .zip(b.xy.iter())
                .all(|(x, y)| same_sample(*x, *y))
    }

    /// The fixture grid: `N` samples at 96 kHz, 120 bpm, four beats.
    fn fixture_plan(n: u32, fs: f64, bpm: f64, beats: f64) -> Plan {
        frame_plan(n, fs, bpm, beats, Subject::Oscillation).expect("the fixture grid is valid")
    }

    #[test]
    fn osc_render_writes_the_oscillation_as_a_wav() {
        let mut scratch = Scratch::new("wav");
        let input = scratch.file("osc", &osc_json(SWAY, N));
        let wav = scratch.path("wav");

        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--beats",
            "4",
            "--bpm",
            "120",
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("the fixture oscillation must render");

        assert_eq!(summary.name, "tiny");
        assert_eq!(summary.total_beats, BEATS);
        assert_eq!(
            summary.frame_len, 800,
            "n comes from the oscillation's scan node"
        );
        assert_eq!(summary.fs, 96_000.0, "--fs defaults to 96000");
        assert_eq!(summary.bpm, 120.0, "--bpm defaults to 120");
        assert_eq!(summary.fps, 120.0, "one frame is n / fs = 1/120 s");
        // beats_per_frame = (800 / 96000) * (120 / 60) = 1/60 beat; 4 / (1/60) = 240.
        assert_eq!(summary.frames, 240, "ceil(beats / beats_per_frame)");
        assert_eq!(summary.profile, "ideal-dc", "the fixture's tube");
        assert_eq!(summary.motion, "motion sway over 2 beats");
        assert_eq!(summary.wav.as_deref(), Some(wav.as_path()));
        assert_eq!(summary.out, None);
        assert_eq!(summary.video, None);
        assert_eq!(summary.to_string().lines().count(), 1, "one summary line");
        let line = summary.to_string();
        for needle in [
            "\"tiny\"",
            "4 beats",
            "120 bpm",
            "240 frames",
            "800 samples",
            "96000 Hz",
            "120 fps",
            "ideal-dc",
            &wav.display().to_string(),
        ] {
            assert!(
                line.contains(needle),
                "summary must mention {needle:?}: {line}"
            );
        }

        let reader = WavReader::open(&wav).expect("the written WAV must open");
        let spec = reader.spec();
        assert_eq!(spec.channels, 2, "stereo, left = X, right = Y");
        assert_eq!(spec.bits_per_sample, 24, "24-bit PCM");
        assert_eq!(spec.sample_format, SampleFormat::Int, "integer PCM");
        assert_eq!(spec.sample_rate, 96_000, "the --fs default");
        assert_eq!(
            reader.len() as u64,
            240 * 800 * 2,
            "frames * n * channels for the whole oscillation"
        );
        drop(reader);

        // Every sampled frame is the engine's frame at the frame's midpoint, so the WAV
        // is exactly what a one-cue project plays.
        let osc = parse_osc(&osc_json(SWAY, N)).expect("the fixture parses");
        let mut engine =
            ProjectEngine::new(&one_cue_project(&osc, BEATS, BPM)).expect("the wrap compiles");
        let plan = fixture_plan(800, 96_000.0, BPM, BEATS);
        let (frames, fs) = crate::wav::read_wav(&wav, 800).expect("read the written WAV");
        assert_eq!(fs, 96_000.0);
        assert_eq!(frames.len(), 240);
        for k in [0u64, 1, 60, 120, 239] {
            let want = engine
                .frame_at(plan.beat_of(k))
                .expect("the engine answers every beat");
            assert!(
                frames_close(&frames[k as usize], &want),
                "WAV frame {k} is not the engine's frame at beat {}",
                plan.beat_of(k)
            );
        }
    }

    #[test]
    fn osc_render_png_at_a_beat_moves_and_repeats_byte_identically() {
        let mut scratch = Scratch::new("beat-png");
        let input = scratch.file("osc", &osc_json(SWAY, N));
        let first = scratch.path("png");
        let later = scratch.path("png");
        let again = scratch.path("png");
        let i = input.to_str().unwrap().to_string();

        let render = |out: &Path, beat: &str| {
            execute(&args(&[
                &i,
                "--res",
                "128",
                "--beat",
                beat,
                "--out",
                out.to_str().unwrap(),
            ]))
            .unwrap_or_else(|e| panic!("beat {beat} must render: {e:?}"))
        };
        render(&first, "0");
        render(&later, "1");
        render(&again, "0");

        for p in [&first, &later, &again] {
            let bytes = read_png(p);
            assert_eq!(png_size(&bytes), (128, 128), "--res sizes the PNG");
            assert_eq!(png_color_type(&bytes), 2, "the default look is RGB");
        }

        let at_zero = std::fs::read(&first).expect("read beat 0");
        let at_one = std::fs::read(&later).expect("read beat 1");
        let zero_again = std::fs::read(&again).expect("read beat 0 again");
        assert_ne!(
            at_zero, at_one,
            "sway over a 2-beat period must move the trace between beat 0 and beat 1"
        );
        assert_eq!(
            at_zero, zero_again,
            "the same beat must render byte-identically (no wall clock, no RNG)"
        );

        // Beat 1 lands on frame 60 of the fixture grid, and that frame is the engine's.
        let summary = execute(&args(&[
            &i,
            "--res",
            "128",
            "--beat",
            "1",
            "--out",
            &later.display().to_string(),
        ]))
        .expect("beat 1 renders");
        assert_eq!(
            summary.frame_index, 60,
            "beat 1 is frame 60 at 1/60 beat/frame"
        );
        assert_eq!(summary.beat, 1.0);
        assert!(
            summary.to_string().contains("frame 60 at beat 1"),
            "the summary names the frame: {summary}"
        );
    }

    #[test]
    fn osc_render_motion_off_is_the_same_frame_at_any_beat() {
        let mut scratch = Scratch::new("still");
        let input = scratch.file("osc", &osc_json(STILL, N));
        let i = input.to_str().unwrap().to_string();

        let mut shots: Vec<Vec<u8>> = Vec::new();
        for beat in ["0", "1", "3.5"] {
            let out = scratch.path("png");
            execute(&args(&[
                &i,
                "--res",
                "128",
                "--beat",
                beat,
                "--out",
                out.to_str().unwrap(),
            ]))
            .unwrap_or_else(|e| panic!("beat {beat} must render: {e:?}"));
            shots.push(std::fs::read(&out).expect("read the still PNG"));
        }
        assert_eq!(
            shots[0], shots[1],
            "motion off: beat 0 and beat 1 must be the same picture"
        );
        assert_eq!(
            shots[0], shots[2],
            "motion off: beat 3.5 must be the same picture"
        );

        // The still oscillation is not the swaying one — otherwise the tests above
        // could pass with motion silently ignored.
        let sway = scratch.file("osc", &osc_json(SWAY, N));
        let out = scratch.path("png");
        execute(&args(&[
            sway.to_str().unwrap(),
            "--res",
            "128",
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("the sway fixture renders");
        let sway_bytes = std::fs::read(&out).expect("read the sway PNG");
        assert_ne!(
            shots[0], sway_bytes,
            "the sway fixture's beat-0 frame must differ from the still one"
        );
    }

    #[test]
    fn osc_render_frame_count_follows_the_scan_budget() {
        let mut scratch = Scratch::new("grid");
        // The `.osc` owns its sample budget, so the frame count follows the file:
        // scan(800) at 96 kHz and 120 bpm is 1/60 beat per frame (240 frames for 4 beats),
        // scan(1600) is 1/30 beat per frame (120 frames); --fs scales the rate instead.
        let cases: [(&str, f64, &str, u64, u32, f64, f64); 3] = [
            ("scan(800)", 800.0, "96000", 240, 800, 120.0, 96_000.0),
            ("scan(1600)", 1600.0, "96000", 120, 1600, 60.0, 96_000.0),
            (
                "scan(800) at 48 kHz",
                800.0,
                "48000",
                120,
                800,
                60.0,
                48_000.0,
            ),
        ];
        for (what, scan_n, fs, frames, frame_len, fps, rate) in cases {
            let input = scratch.file("osc", &osc_json(SWAY, scan_n));
            let wav = scratch.path("wav");
            let summary = execute(&args(&[
                input.to_str().unwrap(),
                "--beats",
                "4",
                "--fs",
                fs,
                "--wav",
                wav.to_str().unwrap(),
            ]))
            .unwrap_or_else(|e| panic!("{what} must render: {e:?}"));
            assert_eq!(summary.frames, frames, "{what}: frame count");
            assert_eq!(summary.frame_len, frame_len, "{what}: samples per frame");
            assert_eq!(summary.fps, fps, "{what}: frames per second");
            assert_eq!(summary.fs, rate, "{what}: stream rate");
            let reader = WavReader::open(&wav).expect("open the WAV");
            assert_eq!(
                reader.len() as u64,
                frames * u64::from(frame_len) * 2,
                "{what}: WAV sample count"
            );
        }
    }

    #[test]
    fn osc_render_usage_errors_exit_2() {
        let mut scratch = Scratch::new("usage");
        let input = scratch.file("osc", &osc_json(SWAY, N));
        let i = input.to_str().unwrap().to_string();
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();

        let cases: Vec<(&str, Vec<String>)> = vec![
            ("missing the file", args(&["--out", &o])),
            ("no output flag", args(&[&i])),
            ("unknown option", args(&[&i, "--out", &o, "--bogus"])),
            ("extra positional", args(&[&i, "--out", &o, "stray.osc"])),
            (
                "--beat not a number",
                args(&[&i, "--out", &o, "--beat", "soon"]),
            ),
            ("--beat negative", args(&[&i, "--out", &o, "--beat", "-1"])),
            ("--beat NaN", args(&[&i, "--out", &o, "--beat", "NaN"])),
            (
                "--beats not a number",
                args(&[&i, "--out", &o, "--beats", "x"]),
            ),
            ("--beats zero", args(&[&i, "--out", &o, "--beats", "0"])),
            (
                "--beats negative",
                args(&[&i, "--out", &o, "--beats", "-2"]),
            ),
            ("--bpm 0", args(&[&i, "--out", &o, "--bpm", "0"])),
            (
                "--bpm out of range",
                args(&[&i, "--out", &o, "--bpm", "600"]),
            ),
            ("--fs 0", args(&[&i, "--out", &o, "--fs", "0"])),
            ("--res 0", args(&[&i, "--out", &o, "--res", "0"])),
            ("--look bogus", args(&[&i, "--out", &o, "--look", "vhs"])),
        ];

        for (what, argv) in cases {
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
            assert_exit(run_render(&argv), 2);
        }

        // The no-output message names every output flag.
        let fail = execute(&args(&[&i])).expect_err("no output must be refused");
        assert!(
            fail.msg.contains("--wav")
                && fail.msg.contains("--out")
                && fail.msg.contains("--video"),
            "message names the outputs: {}",
            fail.msg
        );
        assert!(!out.exists(), "no PNG for any bad command line");

        // Absurd rates are bounded before anything is rendered.
        let fail = execute(&args(&[&i, "--out", &o, "--fs", "1e9"]))
            .expect_err("a silly --fs must not reach the renderer");
        assert_eq!(fail.code, 2, "{fail:?}");
        assert!(
            fail.msg.contains("frames") && fail.msg.contains("limit"),
            "message explains the frame ceiling: {}",
            fail.msg
        );
    }

    #[test]
    fn osc_render_dangling_options_are_exit_2() {
        let mut scratch = Scratch::new("dangling");
        let input = scratch.file("osc", &osc_json(SWAY, N));
        let i = input.to_str().unwrap().to_string();
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();
        let base = args(&[&i, "--out", &o]);

        for flag in [
            "--wav", "--out", "--video", "--beat", "--beats", "--bpm", "--fs", "--res", "--look",
        ] {
            let mut argv = base.clone();
            argv.push(flag.to_string());
            let fail = execute(&argv).expect_err("a dangling option must be a usage error");
            assert_eq!(fail.code, 2, "{flag} without a value: {fail:?}");
            assert_exit(run_render(&argv), 2);
        }
        assert!(!out.exists());
    }

    #[test]
    fn osc_render_bad_osc_files_are_exit_1() {
        let mut scratch = Scratch::new("bad-osc");
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();
        let good = osc_json(SWAY, N);

        let cases: [(&str, PathBuf); 5] = [
            (
                "truncated json",
                scratch.file("osc", "{\"format\": \"owb.osc/1\""),
            ),
            ("not an oscillation", scratch.file("osc", "{}")),
            (
                "wrong format tag",
                scratch.file("osc", &good.replace("owb.osc/1", "owb.osc/2")),
            ),
            (
                "missing graph",
                scratch.file("osc", &good.replace("\"graph\":", "\"not_graph\":")),
            ),
            (
                "missing name",
                scratch.file("osc", &good.replace("\"name\": \"tiny\",", "")),
            ),
        ];

        for (what, input) in cases {
            let argv = args(&[input.to_str().unwrap(), "--out", &o]);
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 1, "{what} is an exit-1 failure: {fail:?}");
            assert!(
                fail.msg.contains("cannot load"),
                "{what}: message names the step: {}",
                fail.msg
            );
            assert_exit(run_render(&argv), 1);
        }
        assert!(!out.exists(), "a failed load must not write a PNG");

        // A missing file is the same exit 1, before any parsing.
        let missing = scratch.path("osc");
        let fail = execute(&args(&[missing.to_str().unwrap(), "--out", &o]))
            .expect_err("a missing file must be an error");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("cannot read"),
            "message names the read: {}",
            fail.msg
        );
        assert_exit(
            run_render(&args(&[missing.to_str().unwrap(), "--out", &o])),
            1,
        );
    }

    #[test]
    fn osc_render_unplayable_graphs_are_exit_1_with_the_reason() {
        let mut scratch = Scratch::new("bad-graph");
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();

        // A valid `.osc` whose sink is a `fit`, not a scan: the engine refuses to play it.
        let no_scan = r#"{
            "format": "owb.osc/1",
            "name": "no-scan",
            "graph": {
                "nodes": [
                    {"id": "txt", "kind": "text", "params": [], "text": "A"},
                    {"id": "fit", "kind": "fit", "params": [0.08]}
                ],
                "edges": [{"from": [0, 0], "to": [1, 0]}]
            }
        }"#;
        let input = scratch.file("osc", no_scan);
        let fail = execute(&args(&[input.to_str().unwrap(), "--out", &o]))
            .expect_err("a graph without a scan sink must not render");
        assert_eq!(fail.code, 1, "{fail:?}");
        assert!(
            fail.msg.contains("cannot render") && fail.msg.contains("scan"),
            "message names the missing scan sink: {}",
            fail.msg
        );
        assert_exit(
            run_render(&args(&[input.to_str().unwrap(), "--out", &o])),
            1,
        );

        // Motion needs a transform node; without one the engine says so.
        let no_xform = r#"{
            "format": "owb.osc/1",
            "name": "no-transform",
            "graph": {
                "nodes": [
                    {"id": "txt", "kind": "text", "params": [], "text": "A"},
                    {"id": "fit", "kind": "fit", "params": [0.08]},
                    {"id": "scan", "kind": "scan", "params": [800]}
                ],
                "edges": [
                    {"from": [0, 0], "to": [1, 0]},
                    {"from": [1, 0], "to": [2, 0]}
                ]
            },
            "motion": {"mode": "sway", "period_beats": 2.0, "amp": 0.10, "phase": 0.0}
        }"#;
        let input = scratch.file("osc", no_xform);
        let fail = execute(&args(&[input.to_str().unwrap(), "--out", &o]))
            .expect_err("motion without a transform must not render");
        assert_eq!(fail.code, 1, "{fail:?}");
        assert!(
            fail.msg.contains("transform"),
            "message names the missing node: {}",
            fail.msg
        );
        assert!(!out.exists(), "a failed engine must not write a PNG");
    }

    #[test]
    fn osc_render_unwritable_output_is_exit_1_not_panic() {
        let mut scratch = Scratch::new("unwritable");
        let input = scratch.file("osc", &osc_json(SWAY, N));
        let dir = scratch.dir();

        let fail = execute(&args(&[
            input.to_str().unwrap(),
            "--out",
            dir.to_str().unwrap(),
        ]))
        .expect_err("writing a PNG into a directory must be an error");
        assert_eq!(fail.code, 1, "{fail:?}");
        assert!(
            fail.msg.contains("cannot write"),
            "message explains the failure: {}",
            fail.msg
        );

        let fail = execute(&args(&[
            input.to_str().unwrap(),
            "--wav",
            dir.to_str().unwrap(),
        ]))
        .expect_err("writing a WAV into a directory must be an error");
        assert_eq!(fail.code, 1, "{fail:?}");
        assert!(
            fail.msg.contains("cannot write"),
            "message explains the failure: {}",
            fail.msg
        );
    }

    #[test]
    fn osc_render_look_oracle_writes_a_grayscale_png() {
        let mut scratch = Scratch::new("oracle");
        let input = scratch.file("osc", &osc_json(SWAY, N));
        let out = scratch.path("png");

        execute(&args(&[
            input.to_str().unwrap(),
            "--res",
            "128",
            "--look",
            "oracle",
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("--look oracle must render");
        let bytes = read_png(&out);
        assert_eq!(png_size(&bytes), (128, 128));
        assert_eq!(
            png_color_type(&bytes),
            0,
            "--look oracle writes the grayscale self-test raster"
        );
        assert!(bytes.len() > 200, "the oracle PNG must carry the trace");
    }

    /// ffmpeg on PATH? The video test skips when the encoder is not installed.
    fn ffmpeg_available() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Read a written MP4, check the `ftyp` box and the closed `moov`.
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
    fn osc_render_video_writes_an_mp4() {
        if !ffmpeg_available() {
            eprintln!("skipping osc_render_video_writes_an_mp4: no ffmpeg");
            return;
        }
        let mut scratch = Scratch::new("video");
        let input = scratch.file("osc", &osc_json(SWAY, N));
        let out = scratch.path("png");
        let mp4 = scratch.path("mp4");

        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--beats",
            "1",
            "--res",
            "128",
            "--out",
            out.to_str().unwrap(),
            "--video",
            mp4.to_str().unwrap(),
        ]))
        .expect("--video must encode every frame");

        assert_eq!(
            summary.frames, 60,
            "one beat is 60 frames at 1/60 beat/frame"
        );
        assert_eq!(summary.video.as_deref(), Some(mp4.as_path()));
        assert_eq!(summary.to_string().lines().count(), 1);
        read_png(&out);

        let bytes = read_mp4(&mp4);
        assert!(
            bytes.len() > 1_000,
            "the MP4 must carry encoded frames, got {} bytes",
            bytes.len()
        );
    }

    #[test]
    fn osc_render_help_names_the_command_and_lists_flags() {
        let text = usage();
        assert!(
            text.contains("usage: owb osc render <file.osc>"),
            "usage names the command: {text}"
        );
        for flag in [
            "--wav", "--out", "--video", "--beat", "--beats", "--bpm", "--fs", "--res", "--look",
        ] {
            assert!(text.contains(flag), "usage must mention {flag}");
        }
        // `owb --help` lists the command too.
        let top = super::super::usage_text();
        assert!(
            top.contains("osc render <file.osc>"),
            "the command list must mention osc render: {top}"
        );

        assert_exit(run(&["--help".to_string()]), 0);
        assert_exit(run(&["-h".to_string()]), 0);
        assert_exit(run(&[]), 2);
        assert_exit(run(&["bogus".to_string()]), 2);
        assert_exit(run(&["render".to_string()]), 2);
    }

    #[test]
    fn issue_60_osc_render_refuses_to_overwrite_its_input() {
        // `owb osc render x.osc --wav x.osc` replaced the oscillation with the stream and
        // exited 0 (issue #60); every output option goes through the same guard.
        let mut scratch = Scratch::new("clobber");
        let input = scratch.file("osc", &osc_json(STILL, N));
        let other = scratch.path("png");
        let before = std::fs::read(&input).expect("the oscillation reads");
        let i = input.to_str().unwrap().to_string();
        let o = other.to_str().unwrap().to_string();

        for (what, argv) in [
            ("--wav", args(&[&i, "--wav", &i])),
            ("--out", args(&[&i, "--out", &i])),
            ("--video", args(&[&i, "--out", &o, "--video", &i])),
        ] {
            let fail = execute(&argv).expect_err("an output equal to the input must be refused");
            assert_eq!(fail.code, 2, "{what}: a usage error, not a write");
            assert!(
                fail.msg.contains("would overwrite the input file") && fail.msg.contains(&i),
                "{what}: the message names the option and the source: {}",
                fail.msg
            );
            assert_exit(run_render(&argv), 2);
        }

        assert_eq!(
            std::fs::read(&input).expect("the source still reads"),
            before,
            "the oscillation must be untouched"
        );
        assert!(
            !other.exists(),
            "a refused run must not write the other output"
        );
    }

    // ---- issue #78: a `--beat` past the end of the wrap must not be clamped ----

    #[test]
    fn issue_78_beat_past_the_end_is_a_usage_error() {
        // `owb osc render demo.osc --beat 1000000000` used to print "frame 374 at beat
        // 1000000000" and exit 0: the frame index was clamped, so the pair described no
        // frame at all. A beat outside the 4-beat wrap is a bad command line (exit 2),
        // and the message says where the wrap ends.
        let mut scratch = Scratch::new("beat-past-end");
        let input = scratch.file("osc", &osc_json(SWAY, N));
        let out = scratch.path("png");
        let i = input.to_str().unwrap().to_string();
        let o = out.to_str().unwrap().to_string();

        for beat in ["1000000000", "4", "4.0001", "1e12"] {
            let argv = args(&[&i, "--out", &o, "--beat", beat]);
            let fail = execute(&argv).expect_err("a beat past the end must be refused");
            assert_eq!(fail.code, 2, "--beat {beat} is a usage error, not a render");
            assert!(
                fail.msg.contains("past the end of the 4-beat oscillation"),
                "--beat {beat}: the message names the span: {}",
                fail.msg
            );
            // The message quotes the beat as the parser read it (`1e12` -> `1000000000000`).
            let quoted: f64 = beat.parse().expect("the test strings are numbers");
            assert!(
                fail.msg.contains(&format!("--beat {quoted}")),
                "--beat {beat}: the message quotes the beat: {}",
                fail.msg
            );
            assert_exit(run_render(&argv), 2);
            assert!(!out.exists(), "--beat {beat} must not write a PNG");
        }

        // Just inside the wrap the render still works, and the printed frame index is one
        // the render really has — the contradiction the issue reported.
        let summary = execute(&args(&[&i, "--out", &o, "--beat", "3.99"]))
            .expect("the last frame of the wrap must render");
        assert!(
            summary.frame_index < summary.frames,
            "frame {} of {} beats is not a frame of the render ({} frames)",
            summary.frame_index,
            summary.beat,
            summary.frames
        );
        assert!(out.exists(), "the still inside the wrap is written");
        let text = summary.to_string();
        assert!(
            text.contains(&format!("frame {} at beat 3.99", summary.frame_index)),
            "the summary pairs the real frame with the requested beat: {text}"
        );
    }

    // ---- issue #88: a graph that draws nothing is a failure, not a blank frame ----

    #[test]
    fn issue_88_empty_text_node_exits_1() {
        // `osc render emptytext.osc` (a text node holding "") exited 0 and wrote a blank
        // frame, while `convert` documents that a stroke-less import is exit 1. One
        // contract: empty file content is a failure.
        let mut scratch = Scratch::new("empty-text");
        let cases = [
            ("empty text", ""),
            ("spaces only", "   "),
            // JSON escapes, so the document stays valid while the text is whitespace.
            ("escaped tabs and newline", "\\t \\n"),
        ];
        for (what, text) in cases {
            let body =
                osc_json(STILL, N).replace("\"text\": \"A\"", &format!("\"text\": \"{text}\""));
            let input = scratch.file("osc", &body);
            let out = scratch.path("png");
            let argv = args(&[input.to_str().unwrap(), "--out", out.to_str().unwrap()]);

            let fail = execute(&argv).expect_err(what);
            assert_eq!(
                fail.code, 1,
                "{what}: a file with nothing to draw is exit 1"
            );
            assert!(
                fail.msg.contains("holds no geometry"),
                "{what}: the message mirrors `owb convert`'s wording: {}",
                fail.msg
            );
            assert!(
                fail.msg.contains("text node \"txt\""),
                "{what}: the message names the empty node: {}",
                fail.msg
            );
            assert_exit(run_render(&argv), 1);
            assert!(!out.exists(), "{what}: no blank PNG may be written");

            // A graph whose source does draw is untouched by the check: the same fixture
            // with one letter renders.
            let drawn = scratch.file("osc", &osc_json(STILL, N));
            let png = scratch.path("png");
            execute(&args(&[
                drawn.to_str().unwrap(),
                "--res",
                "64",
                "--out",
                png.to_str().unwrap(),
            ]))
            .expect("a drawable graph still renders");
            assert!(png.exists(), "the drawable fixture writes its PNG");
        }
    }

    // ---- s2b-10: CLI --param id=value on `osc render` ----

    fn render_osc_wav(input: &Path, wav: &Path, extra: &[&str]) -> Result<Summary, Fail> {
        let mut argv = args(&[input.to_str().unwrap(), "--wav", wav.to_str().unwrap()]);
        for item in extra {
            argv.push((*item).to_string());
        }
        execute(&argv)
    }

    #[test]
    fn param_motion_amp_changes_the_osc_wav_deterministically() {
        let mut scratch = Scratch::new("param-motion");
        let input = scratch.file("osc", &osc_json(SWAY, N));
        let base = scratch.path("wav");
        let with_a = scratch.path("wav");
        let with_b = scratch.path("wav");

        let plain = render_osc_wav(&input, &base, &[]).expect("plain osc render");
        let a = render_osc_wav(&input, &with_a, &["--param", "motion.amp=0.2"])
            .expect("motion.amp render");
        let b = render_osc_wav(&input, &with_b, &["--param", "motion.amp=0.2"])
            .expect("motion.amp repeat");
        assert!(b.to_string().contains("param motion.amp=0.2"), "{b}");
        assert!(
            a.to_string().contains("param motion.amp=0.2"),
            "header echoes the effective override: {a}"
        );
        assert_eq!(a.to_string().lines().count(), 1, "one summary line");
        assert_ne!(
            std::fs::read(&base).expect("base wav reads"),
            std::fs::read(&with_a).expect("motion wav reads"),
            "motion.amp=0.2 must change the swaying oscillation's WAV"
        );
        assert_eq!(
            std::fs::read(&with_a).expect("motion wav reads"),
            std::fs::read(&with_b).expect("motion repeat wav reads"),
            "the motion override is deterministic"
        );
        assert_eq!(plain.frames, a.frames);
    }

    #[test]
    fn param_inline_form_clamps_and_bad_ids_exit_2() {
        let mut scratch = Scratch::new("param-forms");
        let input = scratch.file("osc", &osc_json(SWAY, N));
        let wav = scratch.path("wav");
        // Inline `--param=id=value` is accepted and clamps motion.amp to 1.
        let summary =
            render_osc_wav(&input, &wav, &["--param=motion.amp=9"]).expect("inline clamped param");
        assert!(
            summary.to_string().contains("param motion.amp=1"),
            "clamped value echoed: {summary}"
        );
        // Unknown / malformed values are usage errors naming the id.
        for (text, needle) in [
            ("nope.x=1", "nope.x"),
            ("xform.rx", "xform.rx"),
            ("motion.amp=NaN", "motion.amp"),
            ("look.exposure=1", "look.exposure"),
        ] {
            let argv = args(&[
                input.to_str().unwrap(),
                "--wav",
                wav.to_str().unwrap(),
                "--param",
                text,
            ]);
            let fail = execute(&argv).expect_err("bad --param must fail");
            assert_eq!(fail.code, 2, "{}", fail.msg);
            assert!(fail.msg.contains(needle), "{}", fail.msg);
            assert_exit(run_render(&argv), 2);
        }
    }
}
