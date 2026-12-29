//! `owb project render` — a whole `.owb` set -> WAV / PNG / MP4.
//!
//! ```text
//! owb project render <file.owb> [--wav out.wav] [--out frame.png] [--video out.mp4]
//! [--beat B] [--fs 96000] [--res 1024] [--look scope|oracle]
//! [--bpm X]
//! ```
//!
//! Where `owb render` / `owb convert` draw *one* static picture, this command plays a
//! project (`docs/project.md` §2–§3) as a timeline: `crates/owb-project`'s
//! `ProjectEngine` is a pure function of the beat, so the whole set becomes a
//! deterministic list of frames and nothing here keeps a clock. The render itself is
//! `super::pipeline::render` — the same engine, frame grid, simulator, WAV writer and
//! ffmpeg pipe `owb osc render` runs over a one-cue wrap (issue #33), so the two commands
//! cannot drift.
//!
//! # Frame <-> beat
//!
//! Every frame is `n = Project::samples_per_frame()` samples at `fs` Hz (96 000 unless
//! `--fs` says otherwise), so a frame lasts `n / fs` seconds and
//!
//! ```text
//! beats_per_frame = (n / fs) . (bpm / 60)
//! ```
//!
//! Frame `k` is rendered at the **middle** of the beat span the frame covers,
//! `beat = (k + 0.5) . beats_per_frame` — a scan never samples a cue seam. The last frame is
//! usually truncated (`total_beats / beats_per_frame` is not a whole number), so it is
//! sampled at the middle of *its* span instead; `(k + 0.5) . beats_per_frame` can lie past
//! the end of the set, which a `loop: true` project would wrap to its first cue. The whole
//! project is `ceil(total_beats / beats_per_frame)` frames: with `loop: true` a single pass
//! is rendered (the loop is a property of live playback, not of the recording). `--bpm`
//! overrides the project's tempo for the mapping *and* for the engine (the project is
//! re-validated at the new tempo), so a render at another tempo is the same performance,
//! not a resampled one.
//!
//! # Outputs
//!
//! - `--wav`: every frame, back to back, through [`crate::wav::write_wav`] (24-bit stereo,
//! left = X, right = Y). The frames are held in memory, so the `frames * n` sample count
//! is checked (`checked_mul`) against the shared memory ceiling before anything is
//! allocated — an overflow or an absurd `--fs` is a usage error, never an allocation
//! that aborts the process.
//! - `--out`: the PNG of the frame containing `--beat` (default beat 0), rendered from a
//! **fresh** simulator: one frame is one exposure, exactly the frame the WAV carries.
//! `--look scope` is the photoreal CRT RGB PNG (`ScopeSim::with_look` + `render_rgb` +
//! `save_png_rgb`), `--look oracle` the grayscale self-test raster (`ScopeSim::new` +
//! `render` + `save_png`), as in `owb render` / `owb convert`.
//! - `--video`: every frame streamed to ffmpeg (H.264, `yuv420p`, RGB24 for the scope look,
//! gray8 for the oracle) at `fs / n` fps and `--res` square — the same pipe, flags and
//! teardown `owb osc render --video` uses (one `VideoPipe`, in `super::pipeline`).
//!
//! The tube *profile* is the one named by the first cue's oscillation: a project may hold
//! several profiles, but a single render plays through one (there is no `--profile` here —
//! the project is the source of truth). The tube *look* (`OscLook`: exposure, bloom,
//! halo, slow tail) is the cue's own: every frame plays through the look of the cue that
//! owns its beat (`Project::locate` — the incoming cue during a transition), the same look
//! `owb osc render` plays a one-oscillation file with. In `--video` one simulator runs while
//! the look is unchanged, so the phosphor carries over frame to frame; a cue whose look
//! differs starts a fresh tube (tables rebuilt, phosphor and analog state reset) at its
//! first frame. `--out` builds a fresh simulator for the cue at `--beat`.
//!
//! # Exit codes
//!
//! `0` success (one summary line on stdout), `2` bad command line (no output flag, bad
//! number, unknown flag, bad `--look`, a `--beat` past the end of the setlist, unreadable
//! extension-less nonsense), `1` unreadable file, malformed `.owb`, a project that fails
//! validation (0 cues, mixed frame budgets, unknown profile, …), a cue whose graph draws
//! nothing, an engine that cannot evaluate, or an unwritable output. No input can panic:
//! every user string is parsed into `Result`s and every simulator buffer is length-checked
//! before it is written.

use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use owb_project::parse_project;

use owb_dsp::mix::MixGains;

use super::args::{
    apply_to_project, check_stream_rate, param_clause, parse_param, refuse_overwriting,
    ParamOverride,
};
use super::osc::{check_beat_in_span, refuse_nothing_to_draw};
use super::pipeline::{self, Fail, Look, Request, Subject};

/// Usage text for `--help` and argument errors.
///
/// The group has two subcommands (`render` here, `play` in [`super::live`]), so both are
/// listed: `owb project --help` used to advertise only `render` and the unknown-subcommand
/// error said "(expected render)" even though `owb project play` exists (issue #64).
fn usage() -> &'static str {
    "usage: owb project render <file.owb> [--wav <file.wav>] [--out <file.png>]\n\
     \x20      [--video <file.mp4>] [--beat <B>] [--fs <hz>] [--res <px>]\n\
     \x20      [--look <scope|oracle>] [--bpm <tempo>] [--param <id>=<value>]...\n\
     \x20      [--music <file.wav>] [--mix-shape <g|gx,gy>] [--mix-music <g|gl,gr>]\n\
     \x20      owb project play <file.owb> [--clock <internal|midi>] [--midi-port <name>]\n\
     \x20      [--device <id>] [--seconds <S> | --frames <N>] [--bpm <tempo>]\n\
     \x20      [--quantise <now|beat|bar>] [--list-devices] [--list-ports] [--dry]\n\n\
     Renders a .owb project (embedded oscillations, cue lengths, transitions) as a\n\
     timeline: every frame k is rendered at beat (k + 0.5) * beats_per_frame, where\n\
     beats_per_frame = (n / fs) * (bpm / 60) and n is the project's samples per frame.\n\
     At least one of --wav / --out / --video is required.\n\n\
     owb project play plays the same project live, on an internal or an incoming MIDI\n\
     clock (see `owb project play --help`).\n\n\
     options:\n  \
     <file.owb>        the project to render\n  \
     --wav <file.wav>  all frames as a 24-bit stereo WAV (L = X, R = Y)\n  \
     --out <file.png>  the PNG of the frame containing --beat (default beat 0)\n  \
     --video <mp4>     also encode every frame to an H.264 MP4 (ffmpeg)\n  \
     --beat <B>        beat the PNG is taken at, default 0\n  \
     --fs <hz>         stream rate of the frames, default 96000\n  \
     --res <px>        raster edge of the PNG / video, default 1024 (max 4096)\n  \
     --look <name>     scope (photoreal RGB, default) or oracle (grayscale)\n  \
     --bpm <tempo>     project tempo override, 20..=300\n  \
     --param <id>=<v>  registry parameter override (repeatable; e.g. xform.rx=15)\n  \
     --music <file.wav> the music signal mixed into every frame (shape + music)\n  \
     --mix-shape <g>   shape gain, one value or gx,gy, default 1,1 (|g| <= 8)\n  \
     --mix-music <g>   music gain, one value or gl,gr, default 1,1 with --music (|g| <= 8)"
}

/// Parsed command line (after the `render` subcommand word).
struct Args {
    /// The `.owb` to render.
    input: PathBuf,
    /// `--wav`: every frame as a 24-bit stereo stream.
    wav: Option<PathBuf>,
    /// `--out`: the frame containing `--beat`.
    out: Option<PathBuf>,
    /// `--video`: every frame through ffmpeg.
    video: Option<PathBuf>,
    /// `--beat`: the beat `--out` is taken at.
    beat: f64,
    /// `--fs`: stream rate of the frames (the project's `n` is fixed by its scan nodes).
    fs: f64,
    /// `--res`: raster edge of the PNG / video.
    res: u32,
    /// `--look`: which raster the simulator produces.
    look: Look,
    /// `--bpm`: project tempo override (`None` keeps the project's own tempo).
    bpm: Option<f64>,
    /// `--param <id>=<value>` overrides, in the order given.
    params: Vec<ParamOverride>,
    /// `--music`: a stereo WAV mixed into every frame (the music signal).
    music: Option<PathBuf>,
    /// `--mix-shape`: per-channel gain on the shape pair (X, Y), default 1,1.
    mix_shape: [f32; 2],
    /// `--mix-music`: per-channel gain on the music pair (left → X, right → Y).
    mix_music: Option<[f32; 2]>,
}

fn parse_args(args: &[String]) -> Result<Args, Fail> {
    let mut input: Option<PathBuf> = None;
    let mut wav: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut video: Option<PathBuf> = None;
    let mut beat = pipeline::DEFAULT_BEAT;
    let mut fs = pipeline::DEFAULT_FS;
    let mut res = pipeline::DEFAULT_RES;
    let mut look = Look::Scope;
    let mut bpm: Option<f64> = None;
    let mut params: Vec<ParamOverride> = Vec::new();
    let mut music: Option<PathBuf> = None;
    let mut mix_shape: [f32; 2] = [1.0, 1.0];
    let mut mix_music: Option<[f32; 2]> = None;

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
            "--fs" => {
                let v = pipeline::option_value(args, &mut i, inline, "--fs")?;
                // The shared parse, then the WAV-header rule (#82).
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
            "--bpm" => {
                let v = pipeline::option_value(args, &mut i, inline, "--bpm")?;
                bpm = Some(pipeline::parse_bpm(&v)?);
            }
            "--param" => {
                let v = pipeline::option_value(args, &mut i, inline, "--param")?;
                params.push(parse_param(&v)?);
            }
            "--music" => {
                music = Some(PathBuf::from(pipeline::option_value(
                    args, &mut i, inline, "--music",
                )?))
            }
            "--mix-shape" => {
                let v = pipeline::option_value(args, &mut i, inline, "--mix-shape")?;
                mix_shape = pipeline::parse_gain_pair(&v, "--mix-shape")?;
            }
            "--mix-music" => {
                let v = pipeline::option_value(args, &mut i, inline, "--mix-music")?;
                mix_music = Some(pipeline::parse_gain_pair(&v, "--mix-music")?);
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
            return Err(Fail::usage("<file.owb> must not be empty"));
        }
        Some(p) => p,
        None => return Err(Fail::usage("missing <file.owb>")),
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
    let music = match music {
        Some(p) if p.as_os_str().is_empty() => {
            return Err(Fail::usage("--music must not be empty"))
        }
        other => other,
    };
    if mix_music.is_some() && music.is_none() {
        return Err(Fail::usage("--mix-music needs --music <file.wav>"));
    }
    // An output equal to the input would replace the project with the render and exit 0
    // (issue #60); refuse before the read.
    refuse_overwriting(
        &input,
        &[
            ("--wav", wav.as_deref()),
            ("--out", out.as_deref()),
            ("--video", video.as_deref()),
        ],
    )?;
    // The music bed is an input too: an output that is the music file would destroy it.
    if let Some(music) = &music {
        refuse_overwriting(
            music,
            &[
                ("--wav", wav.as_deref()),
                ("--out", out.as_deref()),
                ("--video", video.as_deref()),
            ],
        )?;
    }

    Ok(Args {
        input,
        wav,
        out,
        video,
        beat,
        fs,
        res,
        look,
        bpm,
        params,
        music,
        mix_shape,
        mix_music,
    })
}

/// What a successful run did; printed as a single line.
#[derive(Debug)]
struct Summary {
    /// The project's name.
    name: String,
    /// Cues in the setlist.
    cues: usize,
    /// Sum of the cue lengths.
    total_beats: f64,
    /// Frames rendered (`ceil(total_beats / beats_per_frame)`).
    frames: u64,
    /// Samples per frame.
    frame_len: u32,
    /// Stream rate of the frames.
    fs: f64,
    /// Tempo the grid was built for.
    bpm: f64,
    /// Frames per second, `fs / n`.
    fps: f64,
    /// The tube profile the render played through.
    profile: String,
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
    /// `--music`: the bed path and the per-channel gains (`None` = shape only).
    music: Option<String>,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "owb project render: {:?}: {} cue{}, {} beats @ {} bpm -> {} frame{} of {} \
             samples @ {} Hz / {} fps (profile {}{})",
            self.name,
            self.cues,
            if self.cues == 1 { "" } else { "s" },
            self.total_beats,
            self.bpm,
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
        if let Some(music) = &self.music {
            write!(f, ", music {music}")?;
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
/// The render itself is [`pipeline::render`]: this function reads and re-times the
/// project, then turns the pipeline's outcome into this command's summary line.
fn execute(args: &[String]) -> Result<Summary, Fail> {
    let args = parse_args(args)?;

    // 1. The project: read, parse and validate. A malformed or invalid `.owb` is exit 1
    // with the parser's/validator's own message, never a panic.
    let bytes = fs::read(&args.input)
        .map_err(|e| Fail::failed(format!("cannot read {}: {e}", args.input.display())))?;
    let mut project = parse_project(&String::from_utf8_lossy(&bytes))
        .map_err(|e| Fail::failed(format!("cannot load {}: {e}", args.input.display())))?;

    // `--bpm` re-times the performance: the override replaces the project's tempo for
    // the frame grid *and* for the engine, so both agree on what a beat is.
    if let Some(bpm) = args.bpm {
        project.bpm = bpm;
        project
            .validate()
            .map_err(|e| Fail::failed(format!("cannot render {}: {e}", args.input.display())))?;
    }
    let mut params = args.params.clone();
    apply_to_project(&mut project, &mut params)?;

    // 2. The shared pipeline: the engine compiles every oscillation once, the tube profile
    // and cue looks come from the project, and the WAV / MP4 / PNG come out of one code
    // path shared with `owb osc render`.
    //
    // Before it runs, the two refusals `owb osc render` makes (issues #78, #88): a beat
    // outside the setlist is a bad command line, not a silently clamped frame, and a cue
    // whose graph draws nothing is a failure, not a blank frame.
    check_beat_in_span(args.beat, project.total_beats(), "project")?;
    for cue in &project.cues {
        if let Some(osc) = project.oscillation(&cue.oscillation) {
            refuse_nothing_to_draw(&osc.graph, &args.input)?;
        }
    }
    let request = Request {
        wav: args.wav.clone(),
        out: args.out.clone(),
        video: args.video.clone(),
        beat: args.beat,
        fs: args.fs,
        res: args.res,
        look: args.look,
        music: args.music.clone().map(|path| pipeline::MusicRequest {
            path,
            gains: MixGains::new(args.mix_shape, args.mix_music.unwrap_or([1.0, 1.0])),
        }),
    };
    let outcome = pipeline::render(&project, &args.input, &request, Subject::Project)?;
    for note in &outcome.mix_notes {
        eprintln!("{note}");
    }

    Ok(Summary {
        name: project.name.clone(),
        cues: project.cues.len(),
        total_beats: outcome.total_beats,
        frames: outcome.frames,
        frame_len: outcome.frame_len,
        fs: args.fs,
        bpm: outcome.bpm,
        fps: outcome.fps,
        profile: outcome.profile,
        beat: args.beat,
        frame_index: outcome.frame_index,
        res: args.res,
        wav: args.wav,
        out: args.out,
        video: args.video,
        params: param_clause(&params),
        music: request.music.as_ref().map(|m| {
            format!(
                "{} (shape {},{} music {},{} gains)",
                m.path.display(),
                m.gains.shape[0],
                m.gains.shape[1],
                m.gains.music[0],
                m.gains.music[1]
            )
        }),
    })
}

/// The unknown-subcommand error: it must name both subcommands of the group (issue #64 —
/// it said "(expected render)" while `owb project play` exists).
fn unknown_subcommand_msg(word: &str) -> String {
    format!("owb project: unknown subcommand {word:?} (expected render or play)")
}

/// The missing-subcommand error, worded like [`unknown_subcommand_msg`].
fn missing_subcommand_msg() -> &'static str {
    "owb project: missing subcommand (expected render or play)"
}

pub fn run(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    match args.first().map(String::as_str) {
        Some("render") => {}
        Some(other) => {
            eprintln!("{}", unknown_subcommand_msg(other));
            eprintln!("{}", usage());
            return ExitCode::from(2);
        }
        None => {
            eprintln!("{}", missing_subcommand_msg());
            eprintln!("{}", usage());
            return ExitCode::from(2);
        }
    }
    pipeline::report("owb project render", usage, execute(&args[1..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::pipeline::{build_sim, frame_plan, render_frame, Plan};
    use hound::{SampleFormat, WavReader};
    use owb_core::frame::Frame;
    use owb_graph::{Graph, Node};
    use owb_project::{
        to_project_json, Cue, Ease, MotionMode, MotionSpec, OscLook, OscMotion, Oscillation,
        Project, ProjectEngine, Transition, TransitionKind,
    };
    use owb_sim::render::save_png_rgb;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// `\x89PNG\r\n\x1a\n`.
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

    /// The fixture's frame budget: 1600 samples per frame at 96 kHz is 60 fps.
    const N: f64 = 1600.0;

    /// The fixture tempo, 2 beats per second.
    const BPM: f64 = 120.0;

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
                base: format!("owb-cli-project-{}-{seq}-{tag}", std::process::id()),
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

    /// `run` takes the subcommand word first (`owb project render …`); `execute` does not.
    fn run_render(argv: &[String]) -> ExitCode {
        let mut full = vec!["render".to_string()];
        full.extend(argv.iter().cloned());
        run(&full)
    }

    /// A text -> fit -> scan graph, as the `owb-project` tests build them.
    fn graph(text: &str, n: f64) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![n]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));
        g
    }

    fn cue(name: &str, length_beats: f64, transition: Transition) -> Cue {
        Cue {
            oscillation: name.into(),
            scene: None,
            length_beats,
            transition,
        }
    }

    /// Two oscillations (A then B), two 4-beat cues, 120 bpm, n = 1600, no loop.
    fn project(name: &str) -> Project {
        let mut p = Project::new(name);
        p.bpm = BPM;
        p.oscillations = vec![
            Oscillation::new("a", graph("A", N)),
            Oscillation::new("b", graph("B", N)),
        ];
        p.cues = vec![
            cue("a", 4.0, Transition::cut()),
            cue("b", 4.0, Transition::cut()),
        ];
        p
    }

    /// Write `p` as a `.owb` in the scratch dir and return its path.
    fn write_project(scratch: &mut Scratch, p: &Project) -> PathBuf {
        let json = to_project_json(p).expect("the fixture project serialises");
        scratch.file("owb", &json)
    }

    /// The frame grid the fixtures use: n = 1600 at 96 kHz, 120 bpm.
    fn fixture_plan() -> Plan {
        frame_plan(N as u32, 96_000.0, BPM, 8.0, Subject::Project)
            .expect("the fixture grid is valid")
    }

    /// `(k + 0.5) * beats_per_frame`, the beat frame `k` is rendered at.
    fn beat_of(k: u64) -> f64 {
        fixture_plan().beat_of(k)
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

    /// `true` when every sample of the written frame is the engine's frame at `beat`.
    fn frame_matches_wav(
        engine: &mut ProjectEngine,
        frames: &[Frame],
        k: usize,
        beat: f64,
    ) -> bool {
        match engine.frame_at(beat) {
            Ok(want) => frames_close(&frames[k], &want),
            Err(_) => false,
        }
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

    #[test]
    fn project_render_writes_the_whole_set_as_a_wav() {
        let mut scratch = Scratch::new("wav");
        let p = project("tiny");
        let input = write_project(&mut scratch, &p);
        let wav = scratch.path("wav");

        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("the fixture project must render");

        assert_eq!(summary.name, "tiny");
        assert_eq!(summary.cues, 2);
        assert_eq!(summary.total_beats, 8.0);
        assert_eq!(
            summary.frame_len, 1600,
            "n comes from the project's scan node"
        );
        assert_eq!(summary.fs, 96_000.0, "--fs defaults to 96000");
        assert_eq!(summary.bpm, 120.0, "bpm comes from the project");
        assert_eq!(summary.fps, 60.0, "one frame is n / fs = 1/60 s");
        // beats_per_frame = (1600 / 96000) * (120 / 60) = 1/30 beat; 8 / (1/30) = 240.
        assert_eq!(summary.frames, 240, "ceil(total_beats / beats_per_frame)");
        assert_eq!(summary.profile, "ideal-dc", "the fixture's tube");
        assert_eq!(summary.wav.as_deref(), Some(wav.as_path()));
        assert_eq!(summary.out, None);
        assert_eq!(summary.video, None);
        assert_eq!(summary.to_string().lines().count(), 1, "one summary line");
        let line = summary.to_string();
        assert!(
            line.contains("\"tiny\""),
            "the summary names the project: {line}"
        );
        assert!(line.contains("2 cues"), "{line}");
        assert!(line.contains("8 beats"), "{line}");
        assert!(line.contains("240 frames"), "{line}");
        assert!(line.contains("1600 samples"), "{line}");
        assert!(line.contains("96000 Hz"), "{line}");
        assert!(line.contains("120 bpm"), "{line}");
        assert!(line.contains(&wav.display().to_string()), "{line}");

        let reader = WavReader::open(&wav).expect("the written WAV must open");
        let spec = reader.spec();
        assert_eq!(spec.channels, 2, "stereo, left = X, right = Y");
        assert_eq!(spec.bits_per_sample, 24, "24-bit PCM");
        assert_eq!(spec.sample_format, SampleFormat::Int, "integer PCM");
        assert_eq!(spec.sample_rate, 96_000, "the --fs default");
        assert_eq!(
            reader.len() as u64,
            240 * 1600 * 2,
            "frames * n * channels for the whole set"
        );
    }

    #[test]
    fn project_render_frames_are_the_engine_frames_at_their_midpoints() {
        let mut scratch = Scratch::new("midpoints");
        let p = project("tiny");
        let input = write_project(&mut scratch, &p);
        let wav = scratch.path("wav");

        execute(&args(&[
            input.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("the fixture project must render");

        let (frames, fs) = crate::wav::read_wav(&wav, 1600).expect("read the written WAV");
        assert_eq!(fs, 96_000.0);
        assert_eq!(frames.len(), 240);

        let mut engine = ProjectEngine::new(&p).expect("the fixture compiles");
        let n = engine.samples_per_frame() as usize;

        // Every sampled frame is the engine's frame at (k + 0.5) * beats_per_frame.
        for k in [0usize, 1, 30, 90, 180, 239] {
            assert!(
                frame_matches_wav(&mut engine, &frames, k, beat_of(k as u64)),
                "WAV frame {k} is not the engine's frame at beat {}",
                beat_of(k as u64)
            );
        }

        // Beat 1 lies in cue 0 (A) and beat 6 in cue 1 (B); the scanner frame index of
        // the middle beats coincide with those beats' own index (30 and 180), so the
        // rendered frames must also equal the frames at beat 1 and beat 6 exactly.
        assert_eq!(p.locate(1.0).cue_index, 0, "beat 1 is cue 0");
        assert_eq!(p.locate(6.0).cue_index, 1, "beat 6 is cue 1");
        assert_eq!(beat_of(30).floor(), 1.0, "frame 30 is the beat-1 frame");
        assert_eq!(beat_of(180).floor(), 6.0, "frame 180 is the beat-6 frame");
        assert!(
            frame_matches_wav(&mut engine, &frames, 30, 1.0),
            "the beat-1 frame must be A's frame"
        );
        assert!(
            frame_matches_wav(&mut engine, &frames, 180, 6.0),
            "the beat-6 frame must be B's frame"
        );
        assert_ne!(
            frames[30].xy, frames[180].xy,
            "A and B are different pictures"
        );
        for frame in &frames {
            assert_eq!(frame.n as usize, n, "every frame holds n samples");
            assert_eq!(frame.xy.len(), 2 * n);
        }
    }

    #[test]
    fn project_render_out_at_beat_is_that_frame_s_png() {
        let mut scratch = Scratch::new("png");
        let p = project("tiny");
        let input = write_project(&mut scratch, &p);
        let out = scratch.path("png");
        let reference = scratch.path("png");

        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--beat",
            "6",
            "--res",
            "256",
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("--out must write the frame at --beat");

        assert_eq!(summary.frame_index, 180, "beat 6 is frame 180");
        assert_eq!(summary.beat, 6.0);
        assert_eq!(summary.res, 256);
        assert_eq!(summary.wav, None);
        assert!(
            summary.to_string().contains("frame 180 at beat 6"),
            "the summary names the frame: {summary}"
        );

        let bytes = read_png(&out);
        assert_eq!(png_size(&bytes), (256, 256), "--res sizes the PNG");
        assert_eq!(png_color_type(&bytes), 2, "the default look is RGB");

        // The same frame through the same simulator and encoder, independently.
        let mut engine = ProjectEngine::new(&p).expect("the fixture compiles");
        let frame = engine.frame_at(beat_of(180)).expect("render frame 180");
        let mut sim = build_sim("ideal-dc", &OscLook::default(), 96_000.0, 256, Look::Scope)
            .expect("build the tube");
        let image = render_frame(&mut sim, &frame, Look::Scope);
        save_png_rgb(&reference, 256, &image).expect("write the reference PNG");

        let got = std::fs::read(&out).expect("read the CLI's PNG");
        let want = std::fs::read(&reference).expect("read the reference PNG");
        assert!(
            got == want,
            "the PNG at --beat 6 must be the engine's frame 180 through the same look"
        );
    }

    #[test]
    fn project_render_out_plays_through_the_cue_s_look() {
        // Issue #32: `--out` ignored the oscillation's look and used CrtLook::default().
        let mut scratch = Scratch::new("look");
        let mut p = project("look");
        // Cue 2 (`b`, beats 4..8) plays a hot exposure; cue 1 (`a`) keeps the default look.
        let hot = OscLook {
            exposure: 6.5,
            ..OscLook::default()
        };
        p.oscillations[1].look = hot;
        let input = write_project(&mut scratch, &p);
        let out = scratch.path("png");
        let reference = scratch.path("png");
        let wrong = scratch.path("png");

        execute(&args(&[
            input.to_str().unwrap(),
            "--beat",
            "6",
            "--res",
            "256",
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("--out must write the frame at --beat 6");

        // Beat 6 is cue b (frame 180): the reference plays cue b's own look ...
        let frame = ProjectEngine::new(&p)
            .expect("the fixture compiles")
            .frame_at(beat_of(180))
            .expect("render frame 180");
        let mut sim =
            build_sim("ideal-dc", &hot, 96_000.0, 256, Look::Scope).expect("build the tube");
        let image = render_frame(&mut sim, &frame, Look::Scope);
        save_png_rgb(&reference, 256, &image).expect("write the reference PNG");

        // ... and the default look is what the bug produced.
        let mut sim = build_sim("ideal-dc", &OscLook::default(), 96_000.0, 256, Look::Scope)
            .expect("build the tube");
        let image = render_frame(&mut sim, &frame, Look::Scope);
        save_png_rgb(&wrong, 256, &image).expect("write the default-look PNG");

        let got = std::fs::read(&out).expect("read the CLI's PNG");
        let want = std::fs::read(&reference).expect("read the reference PNG");
        let default_look = std::fs::read(&wrong).expect("read the default-look PNG");
        assert!(
            got == want,
            "beat 6 (cue b) must render through cue b's own look"
        );
        assert!(
            want != default_look,
            "the fixture's look must differ from CrtLook::default()"
        );
    }

    #[test]
    fn project_render_blend_frame_differs_from_both_sides() {
        let mut scratch = Scratch::new("blend");
        let mut p = project("blend");
        p.cues[1].transition = Transition {
            kind: TransitionKind::Blend,
            beats: 2.0,
            ease: Ease::Linear,
        };
        let input = write_project(&mut scratch, &p);
        let wav = scratch.path("wav");

        execute(&args(&[
            input.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("a blend project must render");

        let (frames, _) = crate::wav::read_wav(&wav, 1600).expect("read the WAV");
        assert_eq!(frames.len(), 240);

        let mut engine = ProjectEngine::new(&p).expect("the fixture compiles");
        // Frame 150 sits at beat 5.016.. inside the 4..6 window.
        let mid = &frames[150];
        assert_eq!(p.locate(beat_of(150)).outgoing, Some(0), "inside the blend");
        let pure_a = engine.frame_at(3.5).expect("A before the window");
        let pure_b = engine.frame_at(6.5).expect("B after the window");
        let n = 1600usize;

        let mut from_a = 0usize;
        let mut from_b = 0usize;
        for i in 0..n {
            let sample = (mid.xy[2 * i], mid.xy[2 * i + 1]);
            let a = (pure_a.xy[2 * i], pure_a.xy[2 * i + 1]);
            let b = (pure_b.xy[2 * i], pure_b.xy[2 * i + 1]);
            if same_sample(sample.0, a.0) && same_sample(sample.1, a.1) {
                from_a += 1;
            }
            if same_sample(sample.0, b.0) && same_sample(sample.1, b.1) {
                from_b += 1;
            }
        }
        assert!(
            from_a > n / 4 && from_b > n / 4,
            "a mid-blend frame must mix both sides: {from_a} samples of A, {from_b} of B"
        );
        assert_ne!(mid.xy, frames[0].xy, "the blend is not a pure A frame");
        assert_ne!(mid.xy, frames[239].xy, "the blend is not a pure B frame");
        assert_ne!(pure_a.xy, pure_b.xy, "the two sides must differ");
    }

    #[test]
    fn project_render_morph_frame_differs_from_both_sides() {
        let mut scratch = Scratch::new("morph");
        let mut p = project("morph");
        p.cues[1].transition = Transition {
            kind: TransitionKind::Morph,
            beats: 2.0,
            ease: Ease::InOut,
        };
        let input = write_project(&mut scratch, &p);
        let wav = scratch.path("wav");

        execute(&args(&[
            input.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("a morph project must render");

        let (frames, _) = crate::wav::read_wav(&wav, 1600).expect("read the WAV");
        let mut engine = ProjectEngine::new(&p).expect("the fixture compiles");
        let mid = &frames[150];
        let pure_a = engine.frame_at(3.5).expect("A before the window");
        let pure_b = engine.frame_at(6.5).expect("B after the window");
        assert_ne!(
            pure_a.xy, pure_b.xy,
            "the two morph endpoints must differ to make the test meaningful"
        );
        assert_ne!(
            mid.xy, pure_a.xy,
            "the mid-morph frame must not be the scan of A's geometry"
        );
        assert_ne!(
            mid.xy, pure_b.xy,
            "the mid-morph frame must not be the scan of B's geometry"
        );
    }

    #[test]
    fn project_render_last_frame_does_not_wrap_a_looping_set() {
        let mut scratch = Scratch::new("last-frame");
        let mut p = project("loop-last");
        p.looping = true;
        let input = write_project(&mut scratch, &p);
        let wav = scratch.path("wav");

        // 122 bpm makes the set 236.06 frames long, so the last frame is truncated and
        // its naive midpoint (236.5 * bpf) lies past beat 8 — a looping project would
        // wrap that frame to the first cue.
        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--bpm",
            "122",
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("a looping project with a truncated last frame must render");
        assert_eq!(summary.frames, 237, "ceil(8 / (1/30 * 122/120))");

        let bpf = (N / 96_000.0) * (122.0 / 60.0);
        let last = summary.frames - 1;
        let naive = (last as f64 + 0.5) * bpf;
        assert!(
            naive > 8.0,
            "the fixture must expose the overrun: naive midpoint {naive}"
        );

        let (frames, _) = crate::wav::read_wav(&wav, 1600).expect("read the WAV");
        assert_eq!(frames.len(), 237);
        // The last frame shows the end of the set (cue 1, B), not the wrapped start (A).
        let mut engine = ProjectEngine::new(&p).expect("the fixture compiles");
        let end = engine.frame_at(8.0 - 1e-9).expect("the end of the set");
        assert!(
            frames_close(&frames[last as usize], &end),
            "the last frame must be the end of the set, not the loop's start"
        );
        assert_ne!(
            frames[last as usize].xy, frames[0].xy,
            "a wrapped last frame would be indistinguishable from frame 0"
        );
        assert_eq!(
            p.locate(naive).cue_index,
            0,
            "the naive midpoint really does wrap (the hazard this test pins)"
        );
    }

    /// Issue #22: the shared `Project::cue_settled_beat` is the beat the render grid's
    /// `--out --beat <start + transition>` renders, for every cue of the showcase (cuts,
    /// blends, morphs) — and that beat is inside the cue and past its transition window.
    #[test]
    fn cue_settled_beat_matches_the_frame_grid() {
        let path = format!(
            "{}/../../tests/data/showcase/showcase.owb",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path).expect("the showcase is readable");
        let p = parse_project(&text).expect("the showcase parses");
        let plan = frame_plan(N as u32, 96_000.0, p.bpm, p.total_beats(), Subject::Project)
            .expect("the showcase grid");
        for (i, cue) in p.cues.iter().enumerate() {
            let settled = p.cue_start_beats(i) + cue.transition.span_beats();
            let want = plan.beat_of(plan.frame_of(settled));
            let got = p
                .cue_settled_beat(i, N as u32, 96_000.0, p.bpm)
                .expect("the settled beat");
            assert!(
                (got - want).abs() < 1e-12,
                "cue {i} ({:?}): settled {got} vs grid {want}",
                cue.oscillation
            );
            let pos = p.locate(got);
            assert_eq!(
                pos.cue_index, i,
                "cue {i} settled beat {got} lands in cue {}",
                pos.cue_index
            );
            assert!(
                pos.outgoing.is_none(),
                "cue {i} settled beat {got} is still inside the transition window"
            );
        }
    }

    #[test]
    fn project_render_bpm_and_fs_shape_the_frame_grid() {
        let mut scratch = Scratch::new("grid");
        let p = project("tiny");
        let input = write_project(&mut scratch, &p);
        let wav = scratch.path("wav");

        // --bpm 60 halves the tempo: one beat now lasts a second, so a frame covers half
        // as many beats and the set takes twice as many frames.
        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--bpm",
            "60",
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("--bpm must re-time the render");
        assert_eq!(summary.bpm, 60.0);
        assert_eq!(
            summary.frames, 480,
            "half the tempo, half the beats per frame"
        );

        // --fs 48000 halves the seconds per frame, so every frame covers twice the beats.
        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--fs",
            "48000",
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("--fs must set the stream rate");
        assert_eq!(summary.fs, 48_000.0);
        assert_eq!(summary.fps, 30.0, "n / fs");
        assert_eq!(summary.frames, 120, "half the frames of a 96 kHz render");

        let reader = WavReader::open(&wav).expect("open the WAV");
        assert_eq!(
            reader.spec().sample_rate,
            48_000,
            "--fs reaches the WAV header"
        );
        assert_eq!(reader.len() as u64, 120 * 1600 * 2);
    }

    #[test]
    fn project_render_loop_is_a_single_pass() {
        let mut scratch = Scratch::new("loop");
        let mut p = project("loop");
        p.looping = true;
        let input = write_project(&mut scratch, &p);
        let wav = scratch.path("wav");

        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
        ]))
        .expect("a looping project renders one pass");
        assert_eq!(
            summary.frames, 240,
            "loop: true must not repeat the set in the recording"
        );
    }

    #[test]
    fn project_render_usage_errors_exit_2() {
        let mut scratch = Scratch::new("usage");
        let p = project("tiny");
        let input = write_project(&mut scratch, &p);
        let i = input.to_str().unwrap().to_string();
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();

        let cases: [(&str, Vec<String>); 12] = [
            ("missing the file", args(&["--out", &o])),
            ("missing input file", args(&["--out", &o])),
            ("no output flag", args(&[&i])),
            ("unknown option", args(&[&i, "--out", &o, "--bogus"])),
            ("extra positional", args(&[&i, "--out", &o, "stray.owb"])),
            (
                "--beat not a number",
                args(&[&i, "--out", &o, "--beat", "soon"]),
            ),
            ("--beat negative", args(&[&i, "--out", &o, "--beat", "-1"])),
            ("--beat NaN", args(&[&i, "--out", &o, "--beat", "NaN"])),
            ("--bpm 0", args(&[&i, "--out", &o, "--bpm", "0"])),
            (
                "--bpm not a number",
                args(&[&i, "--out", &o, "--bpm", "fast"]),
            ),
            (
                "--bpm out of range",
                args(&[&i, "--out", &o, "--bpm", "600"]),
            ),
            ("--res 0", args(&[&i, "--out", &o, "--res", "0"])),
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
    fn project_render_dangling_options_are_exit_2() {
        let mut scratch = Scratch::new("dangling");
        let p = project("tiny");
        let input = write_project(&mut scratch, &p);
        let i = input.to_str().unwrap().to_string();
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();
        let base = args(&[&i, "--out", &o]);

        for flag in [
            "--wav", "--out", "--video", "--beat", "--fs", "--res", "--look", "--bpm",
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
    fn project_render_bad_project_files_are_exit_1() {
        let mut scratch = Scratch::new("bad-project");
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();

        // The same two-oscillation fixture with an empty cue list, written by hand:
        // `to_project_json` validates, and a project with no cues cannot be written.
        let no_cues = r#"{
            "format": "owb.project/1",
            "name": "empty",
            "oscillations": [
                { "name": "a", "graph": {
                    "nodes": [{"id": "src", "kind": "text", "params": [], "text": "A"},
                              {"id": "fit", "kind": "fit", "params": [0.08]},
                              {"id": "scan", "kind": "scan", "params": [1600]}],
                    "edges": [{"from": [0, 0], "to": [1, 0]},
                              {"from": [1, 0], "to": [2, 0]}] } }
            ],
            "cues": []
        }"#;

        let cases: [(&str, PathBuf); 4] = [
            (
                "truncated json",
                scratch.file("owb", "{\"format\": \"owb.project/1\""),
            ),
            ("not a project", scratch.file("owb", "{}")),
            (
                "wrong format tag",
                scratch.file(
                    "owb",
                    &to_project_json(&project("tiny"))
                        .unwrap()
                        .replace("owb.project/1", "owb.project/2"),
                ),
            ),
            ("no cues", scratch.file("owb", no_cues)),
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
        let missing = scratch.path("owb");
        let fail = execute(&args(&[missing.to_str().unwrap(), "--out", &o]))
            .expect_err("a missing project must be an error");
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
    fn project_render_engine_failure_is_exit_1_with_the_reason() {
        let mut scratch = Scratch::new("bad-graph");
        let mut p = project("tiny");
        // Mixed frame budgets cannot be played: the project validator says so.
        p.oscillations[1].graph.nodes[2].params = vec![800.0];
        let json = to_project_json(&p).expect("the fixture still serialises as JSON");
        let input = scratch.file("owb", &json);
        let wav = scratch.path("wav");

        let argv = args(&[input.to_str().unwrap(), "--wav", wav.to_str().unwrap()]);
        let fail = execute(&argv).expect_err("mixed frame budgets must not render");
        assert_eq!(fail.code, 1, "{fail:?}");
        assert!(
            fail.msg.contains("cannot render")
                && fail.msg.contains("800")
                && fail.msg.contains("1600"),
            "message names the offending oscillation and both budgets: {}",
            fail.msg
        );
        assert_exit(run_render(&argv), 1);
        assert!(!wav.exists(), "a failed engine must not write a WAV");
    }

    #[test]
    fn project_render_unwritable_output_is_exit_1_not_panic() {
        let mut scratch = Scratch::new("unwritable");
        let p = project("tiny");
        let input = write_project(&mut scratch, &p);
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
    fn project_render_look_oracle_writes_a_grayscale_png() {
        let mut scratch = Scratch::new("oracle");
        let p = project("tiny");
        let input = write_project(&mut scratch, &p);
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

    #[test]
    fn project_render_help_and_unknown_subcommands() {
        let text = usage();
        assert!(
            text.contains("usage: owb project render <file.owb>"),
            "usage names the command: {text}"
        );
        for flag in [
            "--wav", "--out", "--video", "--beat", "--fs", "--res", "--look", "--bpm",
        ] {
            assert!(text.contains(flag), "usage must mention {flag}");
        }
        assert_exit(run(&["--help".to_string()]), 0);
        assert_exit(run(&["-h".to_string()]), 0);
        assert_exit(run(&[]), 2);
        assert_exit(run(&["bogus".to_string()]), 2);
        assert_exit(run(&["render".to_string()]), 2);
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
    fn project_render_video_writes_an_mp4() {
        if !ffmpeg_available() {
            eprintln!("skipping project_render_video_writes_an_mp4: no ffmpeg");
            return;
        }
        let mut scratch = Scratch::new("video");
        // A one-beat cue: 30 frames at 60 fps, small enough for a CRT render each.
        let mut p = Project::new("clip");
        p.bpm = BPM;
        p.oscillations = vec![Oscillation::new("a", graph("A", N))];
        p.cues = vec![cue("a", 1.0, Transition::cut())];
        let input = write_project(&mut scratch, &p);
        let out = scratch.path("png");
        let mp4 = scratch.path("mp4");

        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--res",
            "128",
            "--out",
            out.to_str().unwrap(),
            "--video",
            mp4.to_str().unwrap(),
        ]))
        .expect("--video must encode every frame");

        assert_eq!(summary.frames, 30, "one beat is 30 frames at 60 fps");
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
    fn issue_60_project_render_refuses_to_overwrite_its_input() {
        // `owb project render x.owb --wav x.owb` replaced the project with the stream and
        // exited 0 (issue #60); every output option goes through the same guard.
        let mut scratch = Scratch::new("clobber");
        let input = write_project(&mut scratch, &project("clobber"));
        let other = scratch.path("png");
        let before = std::fs::read(&input).expect("the project reads");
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
            "the project must be untouched"
        );
        assert!(
            !other.exists(),
            "a refused run must not write the other output"
        );
    }

    #[test]
    fn issue_64_project_help_and_errors_name_render_and_play() {
        // `owb project --help` advertised only `render`, and the unknown-subcommand error said
        // "(expected render)" although `owb project play` exists (issue #64).
        let text = usage();
        assert!(
            text.contains("owb project render <file.owb>"),
            "the help must list project render: {text}"
        );
        assert!(
            text.contains("owb project play <file.owb>"),
            "the help must list project play: {text}"
        );

        // The group's own error strings — the ones `run` prints to stderr — name both.
        for msg in [
            unknown_subcommand_msg("bogus"),
            missing_subcommand_msg().to_string(),
        ] {
            assert!(msg.contains("render"), "{msg}");
            assert!(
                msg.contains("play"),
                "the error must not offer render alone: {msg}"
            );
        }

        // And the group still exits 2 on both, 0 on --help.
        assert_exit(run(&args(&["bogus"])), 2);
        assert_exit(run(&args(&[])), 2);
        assert_exit(run(&args(&["--help"])), 0);
    }

    // ---- issue #78: `project render --beat 1e12` was silently clamped ----

    #[test]
    fn issue_78_project_beat_past_the_end_is_a_usage_error() {
        // The two-cue fixture spans 8 beats; `--beat 1e12` used to print "frame 359 at beat
        // 1e12" and exit 0 (issue #78). Past the end of the setlist is a usage error, and
        // the message names the span.
        let mut scratch = Scratch::new("beat-past-end");
        let p = project("tiny");
        let total = p.total_beats();
        let input = write_project(&mut scratch, &p);
        let out = scratch.path("png");
        let i = input.to_str().unwrap().to_string();
        let o = out.to_str().unwrap().to_string();

        for beat in ["1e12", "1000000000", "8"] {
            let argv = args(&[&i, "--beat", beat, "--out", &o]);
            let fail = execute(&argv).expect_err("a beat past the setlist must be refused");
            assert_eq!(fail.code, 2, "--beat {beat}: a usage error, not a render");
            assert!(
                fail.msg
                    .contains(&format!("past the end of the {total}-beat project")),
                "--beat {beat}: the message names the span: {}",
                fail.msg
            );
            assert_exit(run(&argv), 2);
            assert!(!out.exists(), "--beat {beat} must not write a PNG");
        }

        // The last frame inside the setlist still renders, with a frame index the render
        // really has (the summary no longer claims a frame at a beat it never sampled).
        let summary = execute(&args(&[&i, "--beat", "7.99", "--res", "64", "--out", &o]))
            .expect("the last frame of the setlist must render");
        assert!(
            summary.frame_index < summary.frames,
            "frame {} is not one of the {} frames of the render",
            summary.frame_index,
            summary.frames
        );
        assert!(out.exists(), "the still inside the setlist is written");
    }

    // ---- s2b-10: CLI --param id=value on `project render` ----

    /// A text -> fit -> transform -> scan graph with a Sway motion, for parameter tests
    /// that need a `transform` node (`xform.rx`) and a moving oscillation (`motion.amp`).
    fn param_graph(text: &str, n: f64) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let xform = g.add_node(Node::new("xform", "transform"));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![n]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (xform, 0));
        g.connect((xform, 0), (scan, 0));
        g
    }

    fn param_project(name: &str) -> Project {
        let mut osc = Oscillation::new("a", param_graph("AB", N));
        osc.motion = MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 2.0,
            amp: 0.1,
            phase: 0.0,
        });
        let mut p = Project::new(name);
        p.bpm = BPM;
        p.oscillations = vec![osc];
        p.cues = vec![cue("a", 4.0, Transition::cut())];
        p
    }

    /// Two text sources -> morph (A, B) -> scan, so `morph.t` has a graph home.
    fn morph_graph(n: f64) -> Graph {
        let mut g = Graph::new();
        let a = g.add_node(Node::new("a", "text").with_text("AB"));
        let b = g.add_node(Node::new("b", "text").with_text("CD"));
        let morph = g.add_node(Node::new("morph", "morph").with_params(vec![0.0, 1.0]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![n]));
        g.connect((a, 0), (morph, 0));
        g.connect((b, 0), (morph, 1));
        g.connect((morph, 0), (scan, 0));
        g
    }

    fn morph_project(name: &str) -> Project {
        let mut p = Project::new(name);
        p.bpm = BPM;
        p.oscillations = vec![Oscillation::new("a", morph_graph(N))];
        p.cues = vec![cue("a", 4.0, Transition::cut())];
        p
    }

    fn render_wav_with_params(input: &Path, wav: &Path, params: &[&str]) -> Result<Summary, Fail> {
        let i = input.to_str().unwrap().to_string();
        let w = wav.to_str().unwrap().to_string();
        let mut argv = vec![i, "--wav".to_string(), w];
        for p in params {
            argv.push("--param".to_string());
            argv.push((*p).to_string());
        }
        execute(&argv)
    }

    #[test]
    fn param_xform_rx_changes_the_wav_and_is_byte_identical_across_runs() {
        let mut scratch = Scratch::new("param-xform");
        let input = write_project(&mut scratch, &param_project("param-xform"));
        let base = scratch.path("wav");
        let with_a = scratch.path("wav");
        let with_b = scratch.path("wav");

        let plain = render_wav_with_params(&input, &base, &[]).expect("plain render");
        let a = render_wav_with_params(&input, &with_a, &["xform.rx=15"]).expect("xform.rx render");
        let b = render_wav_with_params(&input, &with_b, &["xform.rx=15"]).expect("repeat render");
        assert!(b.to_string().contains("param xform.rx=15"), "{b}");
        assert!(
            a.to_string().contains("param xform.rx=15"),
            "header echoes the effective override: {a}"
        );
        assert_eq!(a.to_string().lines().count(), 1, "one summary line");
        let base_bytes = std::fs::read(&base).expect("base wav reads");
        let a_bytes = std::fs::read(&with_a).expect("xform wav reads");
        let b_bytes = std::fs::read(&with_b).expect("repeat wav reads");
        assert_ne!(
            base_bytes, a_bytes,
            "xform.rx=15 must change the rendered WAV"
        );
        assert_eq!(
            a_bytes, b_bytes,
            "two runs with the flag are byte-identical"
        );
        assert_eq!(plain.frames, a.frames);
    }

    #[test]
    fn param_out_of_range_clamps_and_echoes_the_clamped_value() {
        let mut scratch = Scratch::new("param-clamp");
        let input = write_project(&mut scratch, &morph_project("param-clamp"));
        let two = scratch.path("wav");
        let one = scratch.path("wav");

        let over = render_wav_with_params(&input, &two, &["morph.t=2"]).expect("morph.t=2");
        let clamped = render_wav_with_params(&input, &one, &["morph.t=1"]).expect("morph.t=1");
        assert!(
            over.to_string().contains("param morph.t=1"),
            "header echoes the clamped value: {over}"
        );
        assert_eq!(
            std::fs::read(&two).expect("morph.t=2 wav reads"),
            std::fs::read(&one).expect("morph.t=1 wav reads"),
            "morph.t=2 clamps to morph.t=1, so the WAV must be identical"
        );
        assert!(clamped.to_string().contains("param morph.t=1"));
    }

    #[test]
    fn param_bad_id_and_malformed_pairs_exit_2_with_the_id() {
        let mut scratch = Scratch::new("param-bad");
        let input = write_project(&mut scratch, &param_project("param-bad"));
        let wav = scratch.path("wav");

        for (text, needle) in [
            ("nope.x=1", "nope.x"),
            ("xform.rx", "xform.rx"),
            ("xform.rx=fast", "xform.rx"),
            ("xform.rx=NaN", "xform.rx"),
            ("look.exposure=2", "look.exposure"),
            ("inst.gain=0.5", "inst.gain"),
        ] {
            let argv = args(&[
                input.to_str().unwrap(),
                "--wav",
                wav.to_str().unwrap(),
                "--param",
                text,
            ]);
            let fail = execute(&argv).expect_err("bad --param must fail");
            assert_eq!(fail.code, 2, "--param {text} must be a usage error");
            assert!(
                fail.msg.contains(needle),
                "--param {text}: message must name {needle}: {}",
                fail.msg
            );
            assert_exit(run_render(&argv), 2);
            assert!(!wav.exists(), "--param {text} must not write a WAV");
        }
    }

    #[test]
    fn param_motion_amp_changes_the_wav_deterministically() {
        let mut scratch = Scratch::new("param-motion");
        let input = write_project(&mut scratch, &param_project("param-motion"));
        let base = scratch.path("wav");
        let with_a = scratch.path("wav");
        let with_b = scratch.path("wav");

        let plain = render_wav_with_params(&input, &base, &[]).expect("plain render");
        let a = render_wav_with_params(&input, &with_a, &["motion.amp=0.2"]).expect("amp render");
        let b = render_wav_with_params(&input, &with_b, &["motion.amp=0.2"]).expect("amp repeat");
        assert!(b.to_string().contains("param motion.amp=0.2"), "{b}");
        assert!(a.to_string().contains("param motion.amp=0.2"), "{a}");
        assert_ne!(
            std::fs::read(&base).expect("base wav reads"),
            std::fs::read(&with_a).expect("amp wav reads"),
            "motion.amp=0.2 must change the moving oscillation's WAV"
        );
        assert_eq!(
            std::fs::read(&with_a).expect("amp wav reads"),
            std::fs::read(&with_b).expect("amp repeat wav reads"),
            "the motion override is deterministic"
        );
        assert_eq!(plain.frames, a.frames);
    }

    // ---- --music: the shape × music mixer (offline parity) ------------------------------

    /// Music bed sample `i` (left / right) — deterministic, inside ±0.4.
    fn music_l(i: usize) -> f32 {
        (i % 101) as f32 / 128.0 - 0.39
    }
    fn music_r(i: usize) -> f32 {
        0.4 - (i % 97) as f32 / 128.0
    }

    /// Write a 96 kHz stereo 24-bit music WAV of `pairs` ramp pairs.
    fn write_music(scratch: &mut Scratch, pairs: usize) -> PathBuf {
        let path = scratch.path("music.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 96_000,
            bits_per_sample: 24,
            sample_format: SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&path, spec).expect("create the music WAV");
        let scale = 8_388_608.0f32;
        for i in 0..pairs {
            w.write_sample((music_l(i) * scale).round() as i32).unwrap();
            w.write_sample((music_r(i) * scale).round() as i32).unwrap();
        }
        w.finalize().expect("finalise the music WAV");
        path
    }

    /// Every sample of a 24-bit WAV as f32, interleaved.
    fn wav_samples(path: &Path) -> Vec<f32> {
        let mut reader = WavReader::open(path).expect("open the WAV");
        let spec = reader.spec();
        assert_eq!(spec.bits_per_sample, 24, "the writer always writes 24-bit");
        reader
            .samples::<i32>()
            .map(|s| s.expect("a sample") as f32 / 8_388_608.0)
            .collect()
    }

    #[test]
    fn music_mix_with_a_zero_shape_plays_the_bed_then_silence() {
        let mut scratch = Scratch::new("music-bed");
        let input = write_project(&mut scratch, &project("tiny"));
        let wav = scratch.path("wav");
        let pairs = 3_200; // two frames of music
        let music = write_music(&mut scratch, pairs);

        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
            "--music",
            music.to_str().unwrap(),
            "--mix-shape",
            "0",
            "--mix-music",
            "1",
        ]))
        .expect("the mixed render must succeed");

        let line = summary.to_string();
        assert!(line.contains("music "), "the summary names the bed: {line}");
        assert!(
            line.contains("shape 0,0 music 1,1 gains"),
            "the summary names the gains: {line}"
        );

        let out = wav_samples(&wav);
        assert_eq!(out.len(), 240 * 1600 * 2, "the whole set was rendered");
        for i in 0..pairs {
            assert!(
                (out[2 * i] - music_l(i)).abs() < 2.0e-6,
                "pair {i} left: {} != {}",
                out[2 * i],
                music_l(i)
            );
            assert!(
                (out[2 * i + 1] - music_r(i)).abs() < 2.0e-6,
                "pair {i} right: {} != {}",
                out[2 * i + 1],
                music_r(i)
            );
        }
        assert!(
            out[2 * pairs..].iter().all(|&s| s == 0.0),
            "past the bed the shape gain 0 leaves silence"
        );
    }

    #[test]
    fn music_mix_sums_the_shape_and_the_bed_with_per_channel_gains() {
        let mut scratch = Scratch::new("music-sum");
        let input = write_project(&mut scratch, &project("tiny"));
        let plain_wav = scratch.path("wav");
        let mixed_wav = scratch.path("wav");
        let pairs = 4_800; // three frames
        let music = write_music(&mut scratch, pairs);

        execute(&args(&[
            input.to_str().unwrap(),
            "--wav",
            plain_wav.to_str().unwrap(),
        ]))
        .expect("shape-only render");
        execute(&args(&[
            input.to_str().unwrap(),
            "--wav",
            mixed_wav.to_str().unwrap(),
            "--music",
            music.to_str().unwrap(),
            "--mix-shape",
            "0.5,0.25",
            "--mix-music",
            "0.5,0.25",
        ]))
        .expect("mixed render");

        let shape = wav_samples(&plain_wav);
        let mixed = wav_samples(&mixed_wav);
        assert_eq!(shape.len(), mixed.len());
        let (gs, gm) = ([0.5f32, 0.25f32], [0.5f32, 0.25f32]);
        for i in 0..(mixed.len() / 2) {
            let (ml, mr) = if i < pairs {
                (music_l(i), music_r(i))
            } else {
                (0.0, 0.0)
            };
            let want_l = shape[2 * i] * gs[0] + ml * gm[0];
            let want_r = shape[2 * i + 1] * gs[1] + mr * gm[1];
            assert!(
                (mixed[2 * i] - want_l).abs() < 2.0e-6,
                "pair {i} X: {} != {want_l}",
                mixed[2 * i]
            );
            assert!(
                (mixed[2 * i + 1] - want_r).abs() < 2.0e-6,
                "pair {i} Y: {} != {want_r}",
                mixed[2 * i + 1]
            );
        }
    }

    #[test]
    fn music_preview_png_is_the_post_mix_frame() {
        let mut scratch = Scratch::new("music-png");
        let input = write_project(&mut scratch, &project("tiny"));
        let plain_png = scratch.path("png");
        let mixed_png = scratch.path("png");
        let music = write_music(&mut scratch, 1600);

        execute(&args(&[
            input.to_str().unwrap(),
            "--out",
            plain_png.to_str().unwrap(),
        ]))
        .expect("shape-only png");
        execute(&args(&[
            input.to_str().unwrap(),
            "--out",
            mixed_png.to_str().unwrap(),
            "--music",
            music.to_str().unwrap(),
            "--mix-music",
            "1",
        ]))
        .expect("mixed png");

        let a = read_png(&plain_png);
        let b = read_png(&mixed_png);
        assert_ne!(
            a, b,
            "the preview must draw the mixed signal, not the shape"
        );
    }

    #[test]
    fn music_usage_errors_exit_2_and_a_missing_bed_exits_1() {
        let mut scratch = Scratch::new("music-usage");
        let input = write_project(&mut scratch, &project("tiny"));
        let i = input.to_str().unwrap().to_string();
        let out = scratch.path("png");
        let o = out.to_str().unwrap().to_string();
        let music = write_music(&mut scratch, 10);
        let m = music.to_str().unwrap().to_string();

        let usage: [(&str, Vec<String>); 5] = [
            (
                "--mix-music without --music",
                args(&[&i, "--out", &o, "--mix-music", "1"]),
            ),
            (
                "--mix-shape out of range",
                args(&[&i, "--out", &o, "--music", &m, "--mix-shape", "9"]),
            ),
            (
                "--mix-shape three values",
                args(&[&i, "--out", &o, "--music", &m, "--mix-shape", "1,2,3"]),
            ),
            (
                "--mix-music not a number",
                args(&[&i, "--out", &o, "--music", &m, "--mix-music", "loud"]),
            ),
            ("--music empty", args(&[&i, "--out", &o, "--music", ""])),
        ];
        for (what, argv) in usage {
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
            assert!(!out.exists(), "{what} must not write a PNG");
        }
        let fail = execute(&args(&[
            &i,
            "--out",
            &o,
            "--music",
            "/nonexistent/owb-music-bed-missing.wav",
        ]))
        .expect_err("a missing bed must fail");
        assert_eq!(fail.code, 1, "unreadable music is exit 1: {fail:?}");
        assert!(
            fail.msg.contains("--music"),
            "the error names the flag: {}",
            fail.msg
        );
        assert!(!out.exists(), "a failed bed read must not write a PNG");
    }
}
