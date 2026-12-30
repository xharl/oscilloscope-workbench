//! `owb show` — a headless `.owb` show through [`ShowRuntime`].
//!
//! ```text
//! owb show <file.owb> --dry [--clock internal|midi] [--bpm <tempo>]
//! [--length <bars>] [--wav <file.wav>] [--out <file.png>]
//! [--control <file.jsonl>] [--events <file>] [--tap <file.wav>]
//! [--fs <hz>] [--res <px>] [--look <scope|oracle>]
//! ```
//!
//! `owb project render` renders the timeline (`ProjectEngine`, a pure function of the
//! beat); `owb show` renders the *show* (`docs/live-design.md` §6.2): [`ShowRuntime`] owns
//! the clock, the trigger table and the scene state, so the same scripted input drives
//! quantised scene launches exactly as a live run would. The render is headless and
//! deterministic — no audio device, no wall clock, no RNG:
//!
//! * `--dry` is required: this slice writes files, it does not play a device.
//! * `--clock internal` runs the session's own transport at `--bpm` (or the project's tempo),
//! stepped by exactly one frame period per frame.
//! * `--clock midi` synthesizes a deterministic 24 ppqn MIDI clock (a `Start` at t = 0 and a
//! `Clock` every `60 / (bpm * 24)` s), so the MIDI follower locks after 24 ticks with no
//! hardware; frames before the lock are silence, as in a live run.
//! * `--events <file>` replays a text note script against the show: one
//! `<beat> <note> [velocity]` line per note-on (`#` starts a comment, velocity defaults
//! to 100). The notes go through [`ShowRuntime::on_midi`], so the project's trigger rows
//! fire and the scene/param actions land on their quantise points.
//! * `--tap <file.wav>` replays a WAV through the audio tap in lockstep with the show —
//! the replay's live music input: the bytes go through
//! `owb_react::replay_wav(bytes, TapSettings::default())` and tap frame `k` is due at
//! `k · frame_len / fs` seconds on the show clock, where `frame_len = round(fs / 60)`
//! samples at the show's `--fs` (`DEFAULT_FRAME_RATE`). At that step each frame is latched
//! once into the session's tap modulators ([`ShowRuntime::latch_tap`], `Layer::Track`), so
//! the document's `tap_modulators` drive the picture, then its eight `AudioBridge::events`
//! go through [`ShowRuntime::on_audio`] (the full-band and per-band onset rows plus the
//! four level rows) and due actions land through the same `frame_now` / `beat_now` step
//! the note script uses. The tap never reads the rendered (post-mix) frame: the replay is
//! the pre-mix music signal, so a designed modulation cannot drive itself. A show with no
//! `audio` trigger rows and no `tap_modulators` still accepts `--tap` (nothing happens);
//! without `--tap` the show has no live music input and the tap is idle. After the
//! runtime's `ControlEvent` lines the control file gets one extra JSONL line per delivered
//! tap frame: `{"source":"tap","index":…,"beat":…,"level":…,"low":…,"mid":…,"high":…,
//! "flux":…,"onset":…,"tempo_bpm":…,"phase_01":…}`. A missing or malformed WAV is a usage
//! error (exit 2) reported before any output file is written.
//! * `--length <bars>` bounds the render in bars of `meter[0]` beats (default: enough bars to
//! cover one pass of the timeline). The frame grid is `n = samples_per_frame()` at `--fs`
//! Hz, so frame `k` is rendered at `t = k · n / fs` and the show is
//! `ceil(bars · meter[0] / beats_per_frame)` frames long.
//!
//! # Outputs
//!
//! - `--wav`: every frame back to back as a 24-bit stereo WAV (left = X, right = Y) through
//! [`crate::wav::write_wav`]; frames where the transport has no beat (a MIDI clock that has
//! not locked yet) are silence frames, so the stream stays frame-aligned.
//! - `--out`: one PNG of the last rendered frame (`--look scope` RGB by default, or
//! `--look oracle` gray), from a fresh simulator — one frame is one exposure, like
//! `owb render` / `owb project render`.
//! - `--control`: the show runtime's deterministic control log as JSONL (one
//! [`ControlEvent`](owb_project::ControlEvent) per line via
//! [`ShowRuntime::control_log_jsonl`]); empty when no trigger fired.
//!
//! Each output defaults to `<input stem>.show.<ext>` beside the input file, so the documented
//! `<file.owb> --dry --clock … --bpm … --length …` invocation needs no output flags.
//!
//! # Exit codes
//!
//! `0` success (one summary line on stdout), `2` bad command line (missing file, missing
//! `--dry`, unknown flag, dangling option, bad `--clock`/`--bpm`/`--length`/`--fs`/`--res`/
//! `--look`, a missing or malformed `--tap` WAV, an output that would overwrite the input, a
//! `--length` past the frame / memory ceiling), `1` runtime failure (unreadable/malformed/
//! invalid project, a malformed event script, a show that cannot start or render, or an
//! unwritable output). Nothing panics on user input.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use owb_control::midi::MidiMsg;
use owb_core::frame::Frame;
use owb_graph::Registry;
use owb_project::{parse_project, prepare_project, Quantise, ShowClock, ShowRuntime};
use owb_react::tap::DEFAULT_FRAME_RATE;
use owb_react::{replay_wav, AudioBridge, BridgeSettings, TapFrame, TapSettings};

use super::args::{
    apply_to_project, check_stream_rate, param_clause, parse_param, refuse_overwriting,
    ParamOverride,
};
use super::pipeline::{
    self, build_sim, check_image, parse_bpm, parse_rate, parse_res, render_frame, save_frame, Fail,
    Look, Subject,
};
use crate::wav::write_wav;

/// Stream rate of the frames when `--fs` is not given (the `ideal-dc` preset's rate).
const DEFAULT_FS: f64 = 96_000.0;

/// Raster edge of the PNG when `--res` is not given (the `CrtLook` default).
const DEFAULT_RES: u32 = 1024;

/// Upper bound on the frames one show may render (55 minutes at 60 fps), matching
/// `owb project render` / `owb project play`.
const MAX_FRAMES: u64 = 200_000;

/// Upper bound on `frames * n`, the sample count the WAV path holds in memory
/// (`2^25` stereo pairs, the ceiling `owb project render` uses).
const MAX_TOTAL_SAMPLES: u64 = 1 << 25;

/// Beats closer than this count as *on* a grid line (the transport accumulates `dt` in
/// `f64`, so a beat that should sit exactly on a frame boundary can land a few ULPs off).
const TIME_EPS: f64 = 1e-12;

/// Usage text for `--help` and for argument errors.
fn usage() -> &'static str {
    "usage: owb show <file.owb> --dry [--clock <internal|midi>] [--bpm <tempo>]\n\
     \x20                [--length <bars>] [--wav <file.wav>] [--out <file.png>]\n\
     \x20                [--control <file.jsonl>] [--events <file>] [--tap <file.wav>]\n\
     \x20                [--fs <hz>] [--res <px>] [--look <scope|oracle>]\n\
     \x20                [--param <id>=<v>]...\n\n\
     Renders a .owb show headlessly through ShowRuntime: a WAV of the scanned frames, a\n\
     PNG of the last frame and a JSONL control track (one ControlEvent per line, plus\n\
     one `source: tap` line per delivered tap frame when --tap is given). No audio device\n\
     and no wall clock are used; the same command line always writes the same bytes.\n\n\
     options:\n  \
     <file.owb>        the show project to render\n  \
     --dry             required: render to files, no live device output\n  \
     --clock <name>    internal (default) or midi (a synthetic 24 ppqn tick train)\n  \
     --bpm <tempo>     tempo override, 20..=300 (also the synthetic MIDI tick rate)\n  \
     --length <bars>   render this many bars (default: one pass of the timeline)\n  \
     --wav <file.wav>  WAV of the scanned frames, default <stem>.show.wav\n  \
     --out <file.png>  PNG of the last frame, default <stem>.show.png\n  \
     --control <file>  JSONL control track, default <stem>.show.jsonl\n  \
     --events <file>   scripted MIDI notes: one `<beat> <note> [velocity]` line each\n  \
     --tap <file.wav>  audio tap replay: the WAV drives the audio trigger rows and adds\n  \
     \x20                 one JSONL tap line per frame after the runtime's lines\n  \
     --fs <hz>         stream rate of the frames, default 96000\n  \
     --res <px>        raster edge of the PNG, default 1024 (max 4096)\n  \
     --look <name>     scope (photoreal RGB, default) or oracle (grayscale)\n  \
     --param <id>=<v>  registry parameter override (repeatable; logged as a `param` line)"
}

/// Where the show's beat comes from (`--clock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Clock {
    Internal,
    Midi,
}

impl Clock {
    /// `--clock <name>`; anything but the two names is a usage error.
    fn parse(raw: &str) -> Result<Self, Fail> {
        match raw {
            "internal" => Ok(Self::Internal),
            "midi" => Ok(Self::Midi),
            other => Err(Fail::usage(format!(
                "--clock needs internal or midi, got {other:?}"
            ))),
        }
    }

    /// `"internal"` / `"midi"`, for the summary line.
    fn name(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::Midi => "midi",
        }
    }

    /// The [`ShowClock`] this stands for.
    fn show_clock(self) -> ShowClock {
        match self {
            Self::Internal => ShowClock::Internal,
            Self::Midi => ShowClock::Midi,
        }
    }
}

/// One note-on of the `--events` script, placed in seconds from `t = 0`.
#[derive(Debug, Clone, Copy)]
struct ScriptNote {
    at_secs: f64,
    note: u8,
    velocity: u8,
}

/// Parsed command line.
#[derive(Debug)]
struct Args {
    /// The `.owb` show to render.
    input: PathBuf,
    /// `--clock`: internal or the synthetic MIDI tick train.
    clock: Clock,
    /// `--bpm`: tempo override (`None` keeps the project's own tempo).
    bpm: Option<f64>,
    /// `--length`: bars to render (`None` = one pass of the timeline).
    length_bars: Option<u64>,
    /// `--wav`: the scanned frame audio.
    wav: PathBuf,
    /// `--out`: one PNG (the last rendered frame).
    out: PathBuf,
    /// `--control`: the JSONL control track.
    control: PathBuf,
    /// `--events`: optional scripted MIDI note-on file.
    events: Option<PathBuf>,
    /// `--tap`: optional WAV the audio tap replays to drive the audio trigger rows.
    tap: Option<PathBuf>,
    /// `--fs`: stream rate of the frames.
    fs: f64,
    /// `--res`: raster edge of the PNG.
    res: u32,
    /// `--look`: which raster the simulator produces.
    look: Look,
    /// `--param <id>=<value>` overrides, in the order given.
    params: Vec<ParamOverride>,
}

/// The default output path beside the input: `<stem>.show.<ext>`.
fn default_output(input: &Path, ext: &str) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("show");
    input.with_file_name(format!("{stem}.show.{ext}"))
}

/// Parse `--length`: a whole number of bars, at least 1.
fn parse_length(raw: &str) -> Result<u64, Fail> {
    let v: u64 = super::args::parse_whole(raw, "--length")?;
    if v == 0 {
        return Err(Fail::usage("--length must be at least 1 bar"));
    }
    Ok(v)
}

fn parse_args(args: &[String]) -> Result<Args, Fail> {
    let mut input: Option<PathBuf> = None;
    let mut dry = false;
    let mut clock = Clock::Internal;
    let mut bpm: Option<f64> = None;
    let mut length_bars: Option<u64> = None;
    let mut wav: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut control: Option<PathBuf> = None;
    let mut events: Option<PathBuf> = None;
    let mut tap: Option<PathBuf> = None;
    let mut fs = DEFAULT_FS;
    let mut res = DEFAULT_RES;
    let mut look = Look::Scope;
    let mut params: Vec<ParamOverride> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let raw = args[i].clone();
        i += 1;
        if raw == "--dry" {
            dry = true;
            continue;
        }
        // `--name=value` splits into flag + inline value; a bare word that happens to
        // contain '=' is not a long option and is left whole.
        let (flag, inline) = match raw.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (raw.clone(), None),
        };

        match flag.as_str() {
            "--clock" => {
                let v = super::args::option_value(args, &mut i, inline, "--clock")?;
                clock = Clock::parse(&v)?;
            }
            "--bpm" => {
                let v = super::args::option_value(args, &mut i, inline, "--bpm")?;
                bpm = Some(parse_bpm(&v)?);
            }
            "--length" => {
                let v = super::args::option_value(args, &mut i, inline, "--length")?;
                length_bars = Some(parse_length(&v)?);
            }
            "--wav" => {
                let v = super::args::option_value(args, &mut i, inline, "--wav")?;
                wav = Some(PathBuf::from(v));
            }
            "--out" => {
                let v = super::args::option_value(args, &mut i, inline, "--out")?;
                out = Some(PathBuf::from(v));
            }
            "--control" => {
                let v = super::args::option_value(args, &mut i, inline, "--control")?;
                control = Some(PathBuf::from(v));
            }
            "--events" => {
                let v = super::args::option_value(args, &mut i, inline, "--events")?;
                events = Some(PathBuf::from(v));
            }
            "--tap" => {
                let v = super::args::option_value(args, &mut i, inline, "--tap")?;
                tap = Some(PathBuf::from(v));
            }
            "--fs" => {
                let v = super::args::option_value(args, &mut i, inline, "--fs")?;
                // The shared parse, then the WAV-header rule (#82).
                fs = check_stream_rate(parse_rate(&v, "--fs")?, &v, "--fs")?;
            }
            "--res" => {
                let v = super::args::option_value(args, &mut i, inline, "--res")?;
                res = parse_res(&v)?;
            }
            "--look" => {
                let v = super::args::option_value(args, &mut i, inline, "--look")?;
                look = Look::parse(&v)?;
            }
            "--param" => {
                let v = super::args::option_value(args, &mut i, inline, "--param")?;
                params.push(parse_param(&v)?);
            }
            other if other.len() > 1 && other.starts_with('-') => {
                return Err(Fail::usage(format!("unknown option {other:?}")));
            }
            _ => {
                if input.is_some() {
                    return Err(Fail::usage(format!("unexpected extra argument {raw:?}")));
                }
                if raw.is_empty() {
                    return Err(Fail::usage("<file.owb> must not be empty"));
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
    if !dry {
        return Err(Fail::usage(
            "--dry is required: `owb show` renders a show headlessly to files (no device output yet)",
        ));
    }
    // Explicit outputs must be non-empty; an omitted one defaults beside the input.
    let wav = match wav {
        Some(p) if p.as_os_str().is_empty() => return Err(Fail::usage("--wav must not be empty")),
        Some(p) => p,
        None => default_output(&input, "wav"),
    };
    let out = match out {
        Some(p) if p.as_os_str().is_empty() => return Err(Fail::usage("--out must not be empty")),
        Some(p) => p,
        None => default_output(&input, "png"),
    };
    let control = match control {
        Some(p) if p.as_os_str().is_empty() => {
            return Err(Fail::usage("--control must not be empty"));
        }
        Some(p) => p,
        None => default_output(&input, "jsonl"),
    };
    let events = match events {
        Some(p) if p.as_os_str().is_empty() => {
            return Err(Fail::usage("--events must not be empty"));
        }
        other => other,
    };
    let tap = match tap {
        Some(p) if p.as_os_str().is_empty() => {
            return Err(Fail::usage("--tap must not be empty"));
        }
        other => other,
    };
    // An output equal to the input would replace the project with the render and exit 0
    // (issue #60); refuse before the read.
    refuse_overwriting(
        &input,
        &[
            ("--wav", Some(wav.as_path())),
            ("--out", Some(out.as_path())),
            ("--control", Some(control.as_path())),
        ],
    )?;

    Ok(Args {
        input,
        clock,
        bpm,
        length_bars,
        wav,
        out,
        control,
        events,
        tap,
        fs,
        res,
        look,
        params,
    })
}

/// What a successful run did; printed as a single line.
#[derive(Debug)]
struct Summary {
    /// The project's name.
    name: String,
    /// Bars rendered (`--length`, or one pass of the timeline).
    bars: u64,
    /// Beats rendered (`bars * meter[0]`).
    total_beats: f64,
    /// Frames rendered.
    frames: u64,
    /// Samples per frame.
    frame_len: u32,
    /// Stream rate of the frames.
    fs: f64,
    /// Tempo the show played at.
    bpm: f64,
    /// Frames per second, `fs / n`.
    fps: f64,
    /// `"internal"` / `"midi"`.
    clock: &'static str,
    /// Time the show was sampled at, in seconds.
    seconds: f64,
    /// Accepted control events in the log.
    control_events: usize,
    /// Tap frames delivered through the bridge (`--tap`; `None` without it). These add one
    /// extra `"source":"tap"` JSONL line each and are not counted in `control_events`.
    tap: Option<usize>,
    /// The tube profile the PNG played through.
    profile: String,
    /// Raster edge of the PNG.
    res: u32,
    /// WAV written.
    wav: PathBuf,
    /// PNG written.
    out: PathBuf,
    /// JSONL control track written.
    control: PathBuf,
    /// The effective `--param` clause (empty without overrides).
    params: String,
}

/// `""` for one, `"s"` for everything else.
fn plural(count: u64) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

impl Summary {
    /// `", tap N frames"` when `--tap` drove the show, else empty.
    fn tap_clause(&self) -> String {
        match self.tap {
            Some(count) => format!(", tap {count} frame{}", plural(count as u64)),
            None => String::new(),
        }
    }
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "owb show: {:?}: {} bar{} ({} beats) @ {} bpm, {} frame{} of {} samples @ {} Hz / \
             {:.3} fps, {} clock, {:.3} s, {} control event{}, profile {}{}{} -> {} + {} ({}x{}) + {}",
            self.name,
            self.bars,
            plural(self.bars),
            self.total_beats,
            self.bpm,
            self.frames,
            plural(self.frames),
            self.frame_len,
            self.fs,
            self.fps,
            self.clock,
            self.seconds,
            self.control_events,
            plural(self.control_events as u64),
            self.profile,
            self.params,
            self.tap_clause(),
            self.wav.display(),
            self.out.display(),
            self.res,
            self.res,
            self.control.display(),
        )
    }
}

/// Parse the `--events` note script: one `<beat> <note> [velocity]` line per note-on.
///
/// Blank lines and `#` comments are skipped; beats must not decrease, the note is
/// `0..=127`, and the velocity (default 100) is `1..=127`.
fn parse_script(text: &str, origin: &Path, bpm: f64) -> Result<Vec<ScriptNote>, Fail> {
    let mut notes = Vec::new();
    let mut last_beat = f64::NEG_INFINITY;
    for (index, raw) in text.lines().enumerate() {
        let number = index + 1;
        let body = raw.split('#').next().unwrap_or("").trim();
        if body.is_empty() {
            continue;
        }
        let bad = |what: String| {
            Fail::failed(format!(
                "cannot load {}: line {number}: {what} (expected `<beat> <note> [velocity]`)",
                origin.display()
            ))
        };
        let tokens: Vec<&str> = body.split_whitespace().collect();
        if tokens.len() != 2 && tokens.len() != 3 {
            return Err(bad(format!("expected 2 or 3 fields, got {}", tokens.len())));
        }
        let beat: f64 = tokens[0]
            .parse()
            .map_err(|_| bad(format!("beat needs a number, got {:?}", tokens[0])))?;
        if !(beat.is_finite() && beat >= 0.0) {
            return Err(bad(format!(
                "beat must be finite and >= 0, got {:?}",
                tokens[0]
            )));
        }
        if beat < last_beat {
            return Err(bad(format!(
                "beats must not decrease (got {beat} after {last_beat})"
            )));
        }
        last_beat = beat;
        let note: u8 = tokens[1]
            .parse()
            .map_err(|_| bad(format!("note must be 0..=127, got {:?}", tokens[1])))?;
        if note > 127 {
            return Err(bad(format!("note must be 0..=127, got {note}")));
        }
        let velocity: u8 = match tokens.get(2) {
            Some(token) => token
                .parse()
                .map_err(|_| bad(format!("velocity must be 1..=127, got {token:?}")))?,
            None => 100,
        };
        if velocity == 0 || velocity > 127 {
            return Err(bad(format!("velocity must be 1..=127, got {velocity}")));
        }
        notes.push(ScriptNote {
            at_secs: beat * 60.0 / bpm,
            note,
            velocity,
        });
    }
    Ok(notes)
}

/// Bars that cover one pass of the timeline (`ceil(total_beats / bar_beats)`, at least 1).
fn default_bars(total_beats: f64, bar_beats: f64) -> u64 {
    if total_beats.is_finite() && total_beats > 0.0 && bar_beats.is_finite() && bar_beats > 0.0 {
        let bars = (total_beats / bar_beats - 1e-9).ceil().max(1.0);
        if bars.is_finite() && bars >= 1.0 && bars <= u64::MAX as f64 {
            return bars as u64;
        }
    }
    1
}

/// The frame grid: `frames`, `beats_per_frame`, the frame length `dt` and `fps`.
///
/// Bounds the frame count and the in-memory sample count before anything is allocated,
/// like `owb project render` does for its own grid.
fn plan_frames(
    n: u32,
    fs: f64,
    bpm: f64,
    bars: u64,
    bar_beats: f64,
) -> Result<(u64, f64, f64, f64), Fail> {
    let dt = f64::from(n) / fs;
    let fps = fs / f64::from(n);
    let beats_per_frame = dt * (bpm / 60.0);
    let total_beats = bars as f64 * bar_beats;
    let ratio = total_beats / beats_per_frame;
    let nearest = ratio.round();
    let frames_f = if (ratio - nearest).abs() <= 1e-9 * ratio.max(1.0) {
        nearest
    } else {
        ratio.ceil()
    };
    if !frames_f.is_finite() || frames_f < 1.0 {
        return Err(Fail::usage(format!(
            "--length {bars} bars covers {total_beats} beats, less than one frame of \
             {beats_per_frame} beats at {bpm} bpm"
        )));
    }
    if frames_f > MAX_FRAMES as f64 {
        return Err(Fail::usage(format!(
            "--length {bars} bars is {} frames at {fps:.3} fps (limit {MAX_FRAMES})",
            frames_f.round()
        )));
    }
    let frames = frames_f as u64;
    let samples = frames.checked_mul(u64::from(n)).ok_or_else(|| {
        Fail::usage(format!(
            "--length {bars} bars overflows a u64 sample count ({frames} x {n})"
        ))
    })?;
    if samples > MAX_TOTAL_SAMPLES {
        return Err(Fail::usage(format!(
            "--wav would hold {frames} frames x {n} samples = {samples} samples in memory \
             (limit {MAX_TOTAL_SAMPLES}); render a shorter --length or a slower --fs"
        )));
    }
    Ok((frames, beats_per_frame, dt, fps))
}

/// One JSONL `ControlEvent`-shaped line for a CLI `--param` override.
///
/// Shape: `row` = one past the project's last trigger row (plus the override index), so
/// it never collides with a trigger row; `source` = `"cli"`, `address` = `"--param"`,
/// `value` = the clamped value, `action` = `"param"`, `quantise` = `"now"`, `target` =
/// the registry id, `released` omitted (false).
fn param_log_line(row: usize, param: &ParamOverride) -> String {
    format!(
        "{{\"row\":{row},\"source\":\"cli\",\"address\":\"--param\",\"value\":{:?},\
         \"action\":\"param\",\"quantise\":\"now\",\"target\":\"{}\"}}\n",
        param.value, param.id
    )
}

/// Samples per tap frame on the show clock: `round(fs / DEFAULT_FRAME_RATE)` at the show's
/// `--fs` (the tap's default frame rate is `DEFAULT_FRAME_RATE` = 60 fps), at least 1 sample
/// — the same `round` and floor the tap's own `frame_len` uses (`tap.rs`).
fn tap_frame_len(fs: f64) -> f64 {
    (fs / DEFAULT_FRAME_RATE).round().max(1.0)
}

/// The show-clock time of tap frame `index`: `index · frame_len / fs` seconds from `t = 0`
/// (the same seconds-from-zero axis the `--events` script compares against `now`, where
/// render frame `k` is at `now = k · n / fs`). Frame `k` is delivered on the first render
/// frame whose `now + TIME_EPS` reaches this time.
fn tap_frame_secs(index: usize, frame_len: f64, fs: f64) -> f64 {
    index as f64 * frame_len / fs
}

/// One finite float as a JSON number, or `null` when it is not finite: JSON has no NaN or
/// infinity, and the tap's features and the session's beat are finite in practice.
fn json_number(value: f64) -> String {
    if value.is_finite() {
        format!("{value:?}")
    } else {
        "null".to_string()
    }
}

/// One extra JSONL line for a delivered tap frame, appended by the CLI after the runtime's
/// `ControlEvent` lines (the runtime only logs triggers an audio reading fired).
///
/// Shape, field order fixed:
/// `{"source":"tap","index":<u64>,"beat":<f64>,"level":<f64>,"low":<f64>,"mid":<f64>,
/// "high":<f64>,"flux":<f64>,"onset":<bool>,"tempo_bpm":<f64|null>,"phase_01":<f64>}`
/// terminated by `\n`. Floats use Rust's shortest round-trip `Debug` spelling (the same
/// serialisation style as [`param_log_line`]), so the bytes never drift between runs; `beat`
/// is the session's rendered beat at the render step that delivered the frame.
fn tap_log_line(beat: f64, frame: &TapFrame) -> String {
    let tempo = match frame.tempo_bpm {
        Some(bpm) => json_number(bpm),
        None => "null".to_string(),
    };
    format!(
        "{{\"source\":\"tap\",\"index\":{},\"beat\":{},\"level\":{},\"low\":{},\"mid\":{},\"high\":{},\"flux\":{},\"onset\":{},\"tempo_bpm\":{},\"phase_01\":{}}}\n",
        frame.index,
        json_number(beat),
        json_number(frame.level),
        json_number(frame.low),
        json_number(frame.mid),
        json_number(frame.high),
        json_number(frame.flux),
        frame.onset,
        tempo,
        json_number(frame.phase_01),
    )
}

/// Do the work; `Err` carries the exit code and the message.
fn execute(args: &[String]) -> Result<Summary, Fail> {
    let args = parse_args(args)?;

    // 1. The show project: read, parse, re-time (`--bpm`) and resolve its import paths.
    let bytes = fs::read(&args.input)
        .map_err(|e| Fail::failed(format!("cannot read {}: {e}", args.input.display())))?;
    let mut project = parse_project(&String::from_utf8_lossy(&bytes))
        .map_err(|e| Fail::failed(format!("cannot load {}: {e}", args.input.display())))?;
    if let Some(bpm) = args.bpm {
        project.bpm = bpm;
        project
            .validate()
            .map_err(|e| Fail::failed(format!("cannot render {}: {e}", args.input.display())))?;
    }
    prepare_project(
        &mut project,
        args.input.parent().unwrap_or_else(|| Path::new("")),
    )
    .map_err(|e| Fail::failed(format!("cannot render {}: {e}", args.input.display())))?;
    let mut params = args.params.clone();
    apply_to_project(&mut project, &mut params)?;

    let bpm = project.bpm;
    let bar_beats = f64::from(project.meter[0].max(1));
    let bars = args
        .length_bars
        .unwrap_or_else(|| default_bars(project.total_beats(), bar_beats));
    let total_beats = bars as f64 * bar_beats;

    // The frame budget is the project's own (`settings.resolution` / scan node `n`).
    let registry = Registry::default();
    let n = project
        .samples_per_frame(&registry)
        .map_err(|e| Fail::failed(format!("cannot render {}: {e}", args.input.display())))?;
    pipeline::frame_samples(n, Subject::Project)?;
    let (frames, _beats_per_frame, dt, fps) = plan_frames(n, args.fs, bpm, bars, bar_beats)?;

    // The tube profile / first look: the same choice `owb project render` makes.
    let (profile_name, first_look) = project
        .cues
        .first()
        .and_then(|cue| project.oscillation(&cue.oscillation))
        .map(|osc| (osc.profile.clone(), osc.look))
        .or_else(|| {
            project
                .oscillations
                .first()
                .map(|osc| (osc.profile.clone(), osc.look))
        })
        .ok_or_else(|| {
            Fail::failed(format!(
                "project {:?} has no oscillation to render",
                project.name
            ))
        })?;

    // 2. The optional note script, parsed before any output is written.
    let script = match &args.events {
        Some(path) => {
            let text = fs::read_to_string(path)
                .map_err(|e| Fail::failed(format!("cannot read {}: {e}", path.display())))?;
            parse_script(&text, path, bpm)?
        }
        None => Vec::new(),
    };

    // 2b. The optional audio tap WAV: replayed through `owb_react::replay_wav` before any
    // output is written. A missing or malformed WAV is a usage error (exit 2), so a bad
    // `--tap` never leaves a partial render behind.
    let tap_frames: Vec<TapFrame> = match &args.tap {
        Some(path) => {
            let bytes = fs::read(path)
                .map_err(|e| Fail::usage(format!("cannot read --tap {}: {e}", path.display())))?;
            replay_wav(&bytes, TapSettings::default())
                .map_err(|e| Fail::usage(format!("--tap {}: {e}", path.display())))?
        }
        None => Vec::new(),
    };
    // `AudioBridge::new(BridgeSettings::default())` is stateful across frames (the level
    // dead-band), so one bridge serves the whole replay, in frame order.
    let mut bridge = AudioBridge::new(BridgeSettings::default());
    // Tap frame `k` is due at `k * frame_len / fs` seconds on the show clock, with
    // `frame_len = round(fs / DEFAULT_FRAME_RATE)` samples at the show's `--fs`.
    let tap_step = tap_frame_len(args.fs);
    let mut tap_cursor = 0usize;
    let mut tap_jsonl = String::new();

    // 3. The show runtime: internal transport, or a synthetic 24 ppqn MIDI clock.
    // The document mixer notes (`stream` is Rack-only, `mute` silences the output) once.
    for note in project.mix_notes() {
        eprintln!("{note}");
    }
    let mut show = ShowRuntime::new(project.clone(), args.clock.show_clock())
        .map_err(|e| Fail::failed(format!("cannot render {}: {e}", args.input.display())))?;
    let tick_secs = 60.0 / (bpm * 24.0);
    let mut next_tick = 1u64;
    let mut script_cursor = 0usize;
    if args.clock == Clock::Internal {
        show.transport_start(0.0);
    } else {
        show.on_midi(&MidiMsg::Start, 0.0, Quantise::Now);
    }

    // 4. Step the show frame by frame: deliver due input, ask the runtime for the frame.
    let mut rendered: Vec<Frame> = Vec::with_capacity(frames as usize);
    let mut last_beat = 0.0f64;
    for k in 0..frames {
        let now = k as f64 * dt;
        if args.clock == Clock::Internal && k > 0 {
            show.advance_internal(dt);
        }
        if args.clock == Clock::Midi {
            while next_tick as f64 * tick_secs <= now + TIME_EPS {
                let at = next_tick as f64 * tick_secs;
                show.on_midi(&MidiMsg::Clock, at, Quantise::Now);
                next_tick += 1;
            }
        }
        while script_cursor < script.len() && script[script_cursor].at_secs <= now + TIME_EPS {
            let note = script[script_cursor];
            show.on_midi(
                &MidiMsg::NoteOn {
                    channel: 0,
                    note: note.note,
                    velocity: note.velocity,
                },
                now,
                Quantise::NextBeat,
            );
            script_cursor += 1;
        }
        // Tap frames due at this step, after the note script (live-design §3.3: drain
        // MIDI, OSC, triggers, tap). Each frame is latched once into the session's tap
        // modulators (so the document's `tap_modulators` drive this frame's picture), then
        // its eight `AudioEvent`s go through the bridge to `ShowRuntime::on_audio`;
        // `frame_now` below resolves any due action (`Now` on this step, a grid quantise on
        // the step that reaches its beat).
        let tap_step_start = tap_cursor;
        while tap_cursor < tap_frames.len()
            && tap_frame_secs(tap_cursor, tap_step, args.fs) <= now + TIME_EPS
        {
            let tap_frame = tap_frames[tap_cursor];
            show.latch_tap(
                tap_frame.level,
                tap_frame.low,
                tap_frame.mid,
                tap_frame.high,
                tap_frame.flux,
            )
            .map_err(|e| Fail::failed(format!("cannot latch tap frame {tap_cursor}: {e}")))?;
            for event in bridge.events(&tap_frame) {
                show.on_audio(event, Quantise::NextBeat);
            }
            tap_cursor += 1;
        }
        // `frame_now` advances the runtime (draining quantised scene launches), so the
        // rendered frame really is the show at this instant.
        let frame = match show.frame_now(now) {
            Ok(Some(frame)) => frame,
            Ok(None) => Frame::new(k, n),
            Err(e) => return Err(Fail::failed(format!("cannot render frame {k}: {e}"))),
        };
        if let Some(pos) = show
            .position(now)
            .map_err(|e| Fail::failed(format!("cannot render frame {k}: {e}")))?
        {
            last_beat = pos.beat;
        }
        // One tap log line per frame delivered at this step, at the rendered beat (the
        // last reported beat when the clock has none yet, e.g. MIDI before its lock).
        for tap_frame in &tap_frames[tap_step_start..tap_cursor] {
            tap_jsonl.push_str(&tap_log_line(last_beat, tap_frame));
        }
        rendered.push(frame);
    }
    let mut control_jsonl = show
        .control_log_jsonl()
        .map_err(|e| Fail::failed(format!("cannot serialise the control log: {e}")))?;
    if !params.is_empty() {
        let base_row = project.triggers.len();
        let mut prefix = String::new();
        for (index, param) in params.iter().enumerate() {
            prefix.push_str(&param_log_line(base_row + index, param));
        }
        control_jsonl = format!("{prefix}{control_jsonl}");
    }
    // The CLI's tap reading lines go after the runtime's own `ControlEvent` lines.
    control_jsonl.push_str(&tap_jsonl);
    let control_events = show.control_log().len() + params.len();

    // 5. The last frame's PNG through the tube profile and the cue look at that beat.
    let last_frame = rendered
        .last()
        .ok_or_else(|| Fail::failed("the show rendered no frames".to_string()))?;
    let tube = *pipeline::cue_look_at(&project, last_beat, &first_look);
    let mut sim = build_sim(&profile_name, &tube, args.fs, args.res, args.look)?;
    let image = render_frame(&mut sim, last_frame, args.look);
    check_image(&image, args.res, args.look)?;

    // 6. Write the three outputs: WAV, PNG, then the JSONL control track.
    write_wav(&args.wav, &rendered, args.fs)
        .map_err(|e| Fail::failed(format!("cannot write {}: {e}", args.wav.display())))?;
    save_frame(&args.out, args.res, args.look, &image)?;
    fs::write(&args.control, &control_jsonl)
        .map_err(|e| Fail::failed(format!("cannot write {}: {e}", args.control.display())))?;

    Ok(Summary {
        name: project.name.clone(),
        bars,
        total_beats,
        frames,
        frame_len: n,
        fs: args.fs,
        bpm,
        fps,
        clock: args.clock.name(),
        seconds: frames as f64 * dt,
        control_events,
        tap: args.tap.as_ref().map(|_| tap_cursor),
        profile: profile_name,
        res: args.res,
        wav: args.wav,
        out: args.out,
        control: args.control,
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
            eprintln!("owb show: {}", fail.msg);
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
    use hound::{SampleFormat, WavReader, WavWriter};
    use owb_graph::{Graph, Node};
    use owb_project::{
        to_project_json, AudioKind, AudioTrigger, Cue, MotionMode, MotionSpec, OscMotion,
        Oscillation, Project, ProjectSettings, Scene, TapFeature, TapModulator, Transition,
        Trigger, TriggerAction, TriggerOn,
    };
    use std::panic::AssertUnwindSafe;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// `\x89PNG\r\n\x1a\n`.
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

    /// The fixture frame budget: 1600 samples per frame at 96 kHz is 60 fps.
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
                base: format!("owb-cli-show-{}-{seq}-{tag}", std::process::id()),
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

    /// A text -> fit -> transform -> scan graph, as the project tests build them. The
    /// `transform` node is needed for the scene's `Sway` motion (engine rule: a non-`off`
    /// motion needs one); its params are the identity.
    fn graph(text: &str, n: f64) -> Graph {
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

    /// One oscillation `a`, one 8-beat cue, one scene `intro` on it, and a note-36 trigger
    /// that launches `intro` on the next bar (the trigger table default).
    fn show_project() -> Project {
        let mut scene = Scene::new("intro");
        scene.oscillation = Some("a".into());
        scene.motion = Some(MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 3.0,
            amp: 0.2,
            phase: 0.0,
        }));
        let p = Project {
            name: "tiny-show".into(),
            bpm: BPM,
            meter: [4, 4],
            clock: "internal".into(),
            looping: false,
            settings: ProjectSettings::default(),
            oscillations: vec![Oscillation::new("a", graph("AB", N))],
            scenes: vec![scene],
            cues: vec![Cue::new("a", 8.0, Transition::cut()).with_scene("intro")],
            triggers: vec![Trigger::new(
                TriggerOn::Note(36),
                TriggerAction::Scene("intro".into()),
            )],
            automation: Vec::new(),
            tap_modulators: Vec::new(),
        };
        p.validate().expect("the show fixture must be valid");
        p
    }

    /// Write `p` as a `.owb` in the scratch dir and return its path.
    fn write_project(scratch: &mut Scratch, p: &Project) -> PathBuf {
        let json = to_project_json(p).expect("the fixture show serialises");
        scratch.file("owb", &json)
    }

    /// Two scenes on two oscillations (`intro` on `a`, `verse` on `b`), two 8-beat cues, and
    /// one audio row: a full-band `onset` at threshold 0.1 launches `verse` on the next bar
    /// (the table default for a `scene` row).
    fn tap_project() -> Project {
        let mut intro = Scene::new("intro");
        intro.oscillation = Some("a".into());
        let mut verse = Scene::new("verse");
        verse.oscillation = Some("b".into());
        let p = Project {
            name: "tiny-tap-show".into(),
            bpm: BPM,
            meter: [4, 4],
            clock: "internal".into(),
            looping: false,
            settings: ProjectSettings::default(),
            oscillations: vec![
                Oscillation::new("a", graph("AB", N)),
                Oscillation::new("b", graph("CD", N)),
            ],
            scenes: vec![intro, verse],
            cues: vec![
                Cue::new("a", 8.0, Transition::cut()).with_scene("intro"),
                Cue::new("b", 8.0, Transition::cut()).with_scene("verse"),
            ],
            triggers: vec![Trigger::new(
                TriggerOn::Audio(AudioTrigger {
                    kind: AudioKind::Onset,
                    band: None,
                    threshold: 0.1,
                }),
                TriggerAction::Scene("verse".into()),
            )],
            automation: Vec::new(),
            tap_modulators: Vec::new(),
        };
        p.validate().expect("the tap show fixture must be valid");
        p
    }

    /// A 1 s mono 48 kHz PCM16 WAV with one click at sample 4000 (the s6-01 `click()` burst:
    /// 720 samples, 15 ms 2 kHz tone with a 4 ms decay, inside frame 5). At 60 fps
    /// (`frame_len = 800`) the tap reports its onset on frame `floor(4000 / 800) = 5`.
    fn write_click_wav(scratch: &mut Scratch) -> PathBuf {
        let path = scratch.path("wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let mut writer = WavWriter::create(&path, spec).expect("create the tap WAV");
        let mut samples = vec![0i16; 48_000];
        for i in 0..720usize {
            let t = i as f64 / 48_000.0;
            let v = 0.9 * (-t / 0.004).exp() * (2.0 * std::f64::consts::PI * 2_000.0 * t).sin();
            samples[4_000 + i] = (v * 32_767.0).round() as i16;
        }
        for sample in &samples {
            writer.write_sample(*sample).expect("write a tap sample");
        }
        writer.finalize().expect("finalise the tap WAV");
        path
    }

    /// A 1 s mono 48 kHz PCM16 WAV of pure silence (the silent music input for the tap).
    fn write_silence_wav(scratch: &mut Scratch) -> PathBuf {
        let path = scratch.path("wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let mut writer = WavWriter::create(&path, spec).expect("create the silent tap WAV");
        for _ in 0..48_000 {
            writer.write_sample(0i16).expect("write a silent sample");
        }
        writer.finalize().expect("finalise the silent tap WAV");
        path
    }

    /// Decode a rendered stereo WAV into one sample vector per `n`-sample frame.
    fn wav_frames(path: &Path, n: usize) -> Vec<Vec<i32>> {
        let mut reader = WavReader::open(path).expect("open the rendered WAV");
        let samples: Vec<i32> = reader
            .samples::<i32>()
            .map(|sample| sample.expect("read a rendered sample"))
            .collect();
        samples.chunks(2 * n).map(|frame| frame.to_vec()).collect()
    }

    /// The `f64` value of `"key":<number>` on a JSONL line (`None` for `null`/missing).
    fn json_field_f64(line: &str, key: &str) -> Option<f64> {
        let marker = format!("\"{key}\":");
        let rest = line.split_once(marker.as_str())?.1;
        let end = rest.find(|c: char| c == ',' || c == '}')?;
        rest[..end].parse().ok()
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

    /// The one expected control-log line: note 36 launch of scene `intro` on the next bar.
    /// A note event carries its value (`velocity / 127` = `100 / 127`), so the log does too.
    const EXPECTED_JSONL: &str =
        "{\"row\":0,\"source\":\"note\",\"address\":\"36\",\"value\":0.7874015748031497,\
         \"action\":\"scene\",\"quantise\":\"next_bar\",\"target\":\"intro\"}\n";

    /// The exact control-log line the fixture's one scene trigger writes.
    fn assert_scene_log(text: &str) {
        assert_eq!(
            text.lines().count(),
            1,
            "the log is one line per accepted event: {text:?}"
        );
        assert!(text.ends_with('\n'), "JSONL is newline-terminated");
        assert_eq!(text, EXPECTED_JSONL, "the scene launch is logged verbatim");
        assert!(text.contains("\"action\":\"scene\""), "{text}");
        assert!(text.contains("\"target\":\"intro\""), "{text}");
    }

    /// Run the scripted fixture show writing to `(wav, png, jsonl)`.
    fn run_show(
        input: &Path,
        script: &Path,
        wav: &Path,
        png: &Path,
        jsonl: &Path,
        clock: &str,
        length: &str,
    ) -> Result<Summary, Fail> {
        execute(&args(&[
            input.to_str().unwrap(),
            "--dry",
            "--clock",
            clock,
            "--bpm",
            "120",
            "--length",
            length,
            "--fs",
            "96000",
            "--res",
            "64",
            "--events",
            script.to_str().unwrap(),
            "--wav",
            wav.to_str().unwrap(),
            "--out",
            png.to_str().unwrap(),
            "--control",
            jsonl.to_str().unwrap(),
        ]))
    }

    #[test]
    fn show_renders_deterministic_wav_png_and_jsonl() {
        let mut scratch = Scratch::new("deterministic");
        let input = write_project(&mut scratch, &show_project());
        let script = scratch.file("txt", "# launch intro on the next bar\n0.5 36 100\n");
        let (wav_a, png_a, log_a) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );
        let (wav_b, png_b, log_b) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );

        let a = run_show(&input, &script, &wav_a, &png_a, &log_a, "internal", "2")
            .expect("the scripted show must render");
        let b = run_show(&input, &script, &wav_b, &png_b, &log_b, "internal", "2")
            .expect("the replay must render");

        // Summary: 2 bars of 4/4 at 120 bpm, n = 1600 @ 96 kHz = 60 fps -> 240 frames.
        assert_eq!(a.name, "tiny-show");
        assert_eq!(a.bars, 2);
        assert_eq!(a.total_beats, 8.0);
        assert_eq!(a.frames, 240);
        assert_eq!(a.frame_len, 1600);
        assert_eq!(a.fs, 96_000.0);
        assert_eq!(a.bpm, 120.0);
        assert_eq!(a.fps, 60.0);
        assert_eq!(a.clock, "internal");
        assert_eq!(a.control_events, 1, "one accepted scene trigger");
        assert!(
            (a.seconds - 4.0).abs() < 1e-9,
            "240 frames at 60 fps: {}",
            a.seconds
        );
        assert_eq!(a.res, 64);
        assert_eq!(a.to_string().lines().count(), 1, "one summary line");
        assert!(a.to_string().contains("\"tiny-show\""), "{a}");
        assert!(a.to_string().contains("2 bars"), "{a}");
        assert!(a.to_string().contains("240 frames"), "{a}");
        assert!(a.to_string().contains("1 control event"), "{a}");
        assert_eq!(a.wav, wav_a);
        assert_eq!(a.out, png_a);
        assert_eq!(a.control, log_a);
        assert_eq!(
            b.to_string()
                .replace(b.wav.to_str().unwrap(), "WAV")
                .replace(b.out.to_str().unwrap(), "PNG")
                .replace(b.control.to_str().unwrap(), "JSONL"),
            a.to_string()
                .replace(a.wav.to_str().unwrap(), "WAV")
                .replace(a.out.to_str().unwrap(), "PNG")
                .replace(a.control.to_str().unwrap(), "JSONL"),
            "the replay's summary differs only in the output paths"
        );

        // WAV: 240 frames of 1600 stereo samples, 24-bit @ 96 kHz; the scene launch at
        // beat 4 makes the second half differ from the first (scene local beat 0 vs 4).
        let reader = WavReader::open(&wav_a).expect("the written WAV must open");
        let spec = reader.spec();
        assert_eq!(spec.channels, 2, "stereo, left = X, right = Y");
        assert_eq!(spec.bits_per_sample, 24, "24-bit PCM");
        assert_eq!(spec.sample_format, SampleFormat::Int, "integer PCM");
        assert_eq!(spec.sample_rate, 96_000, "the --fs default");
        assert_eq!(reader.len() as u64, 240 * 1600 * 2, "frames * n * channels");
        let (frames, fs) = crate::wav::read_wav(&wav_a, 1600).expect("read the show WAV");
        assert_eq!(fs, 96_000.0);
        assert_eq!(frames.len(), 240);
        assert_ne!(
            frames[0].xy, frames[239].xy,
            "the frame before and after the scene launch must differ"
        );
        assert!(
            frames.iter().any(|f| f.xy.iter().any(|&v| v != 0.0)),
            "the show WAV must carry scanned ink"
        );

        // PNG: one 64x64 RGB frame (the default look).
        let png = read_png(&png_a);
        assert_eq!(png_size(&png), (64, 64), "--res sizes the PNG");
        assert_eq!(png_color_type(&png), 2, "the default look is RGB");
        assert!(png.len() > 200, "the PNG must carry the trace");

        // JSONL control track: one ControlEvent for the scene launch.
        let log = std::fs::read_to_string(&log_a).expect("read the control track");
        assert_scene_log(&log);

        // Run twice, byte-compare every artifact.
        assert_eq!(
            std::fs::read(&wav_a).expect("read A wav"),
            std::fs::read(&wav_b).expect("read B wav"),
            "two runs must write byte-identical WAVs"
        );
        assert_eq!(
            std::fs::read(&png_a).expect("read A png"),
            std::fs::read(&png_b).expect("read B png"),
            "two runs must write byte-identical PNGs"
        );
        assert_eq!(
            std::fs::read_to_string(&log_a).expect("read A jsonl"),
            std::fs::read_to_string(&log_b).expect("read B jsonl"),
            "two runs must write byte-identical control tracks"
        );
    }

    #[test]
    fn show_midi_clock_dry_renders_deterministically() {
        let mut scratch = Scratch::new("midi-clock");
        let input = write_project(&mut scratch, &show_project());
        // At beat 1.5 the MIDI clock has locked (24 ticks = 0.5 s) and the note launches
        // `intro` on the next bar (beat 4).
        let script = scratch.file("txt", "1.5 36 100\n");
        let (wav_a, png_a, log_a) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );
        let (wav_b, png_b, log_b) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );

        let a = run_show(&input, &script, &wav_a, &png_a, &log_a, "midi", "2")
            .expect("a show on the synthetic MIDI clock must render");
        let b = run_show(&input, &script, &wav_b, &png_b, &log_b, "midi", "2")
            .expect("the MIDI replay must render");
        assert_eq!(a.clock, "midi");
        assert_eq!(a.frames, 240);
        assert_eq!(a.control_events, 1, "the scene trigger fired");
        assert_eq!(b.frames, a.frames, "the replay renders the same grid");
        assert_eq!(
            a.to_string().lines().count(),
            1,
            "one summary line for the midi clock"
        );

        // Before the 24-tick lock the transport has no beat: those frames are silence.
        let (frames, _) = crate::wav::read_wav(&wav_a, 1600).expect("read the MIDI WAV");
        assert_eq!(frames.len(), 240);
        assert!(
            frames[0].xy.iter().all(|&v| v == 0.0),
            "frame 0 is before the clock locks and must be silent"
        );
        assert!(
            frames[120].xy.iter().any(|&v| v != 0.0),
            "after the lock the show renders ink"
        );
        assert_scene_log(&std::fs::read_to_string(&log_a).expect("read the control track"));

        assert_eq!(
            std::fs::read(&wav_a).expect("read A wav"),
            std::fs::read(&wav_b).expect("read B wav"),
            "midi clock: two runs must write byte-identical WAVs"
        );
        assert_eq!(
            std::fs::read(&png_a).expect("read A png"),
            std::fs::read(&png_b).expect("read B png"),
            "midi clock: two runs must write byte-identical PNGs"
        );
        assert_eq!(
            std::fs::read_to_string(&log_a).expect("read A jsonl"),
            std::fs::read_to_string(&log_b).expect("read B jsonl"),
            "midi clock: two runs must write byte-identical control tracks"
        );
    }

    #[test]
    fn show_defaults_write_beside_the_input() {
        let mut scratch = Scratch::new("defaults");
        let input = write_project(&mut scratch, &show_project());
        // No output flags, no --length, no --events: the documented synopsis.
        let summary = execute(&args(&[
            input.to_str().unwrap(),
            "--dry",
            "--clock",
            "internal",
            "--bpm",
            "120",
            "--length",
            "1",
            "--res",
            "32",
        ]))
        .expect("the minimal synopsis must render");

        let stem = input.file_stem().unwrap().to_str().unwrap();
        let dir = input.parent().unwrap();
        let wav = dir.join(format!("{stem}.show.wav"));
        let png = dir.join(format!("{stem}.show.png"));
        let jsonl = dir.join(format!("{stem}.show.jsonl"));
        // Register them for cleanup (they did not exist when Scratch was created).
        let _cleanup = Cleanup(vec![wav.clone(), png.clone(), jsonl.clone()]);

        assert_eq!(summary.wav, wav, "default WAV beside the input");
        assert_eq!(summary.out, png, "default PNG beside the input");
        assert_eq!(summary.control, jsonl, "default JSONL beside the input");
        assert!(wav.exists() && png.exists() && jsonl.exists());
        assert_eq!(summary.control_events, 0, "no events: empty control track");
        assert_eq!(
            std::fs::read_to_string(&jsonl).expect("read the empty log"),
            "",
            "no trigger fired: the JSONL track is empty"
        );
        let reader = WavReader::open(&wav).expect("open the default WAV");
        assert_eq!(reader.len() as u64, 120 * 1600 * 2, "1 bar = 120 frames");
        assert_eq!(png_size(&read_png(&png)), (32, 32));
    }

    /// Remove extra files a test created outside `Scratch::paths`.
    struct Cleanup(Vec<PathBuf>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for p in &self.0 {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    #[test]
    fn show_bad_usage_exits_2() {
        let mut scratch = Scratch::new("usage");
        let input = write_project(&mut scratch, &show_project());
        let i = input.to_str().unwrap().to_string();
        let wav = scratch.path("wav");
        let png = scratch.path("png");
        let log = scratch.path("jsonl");
        let (w, o, c) = (
            wav.to_str().unwrap().to_string(),
            png.to_str().unwrap().to_string(),
            log.to_str().unwrap().to_string(),
        );
        let base = args(&[
            &i,
            "--dry",
            "--wav",
            &w,
            "--out",
            &o,
            "--control",
            &c,
            "--res",
            "32",
        ]);

        // A bad flag or value must never write an artifact.
        let mut cases: Vec<(&str, Vec<String>)> = vec![
            ("missing the file", args(&["--dry", "--out", &o])),
            ("missing --dry", args(&[&i, "--out", &o])),
            (
                "unknown option",
                args(&[&i, "--dry", "--out", &o, "--bogus"]),
            ),
            (
                "extra positional",
                args(&[&i, "--dry", "--out", &o, "stray.owb"]),
            ),
            (
                "--clock bogus",
                args(&[&i, "--dry", "--out", &o, "--clock", "host"]),
            ),
            ("--bpm 10", args(&[&i, "--dry", "--out", &o, "--bpm", "10"])),
            (
                "--bpm not a number",
                args(&[&i, "--dry", "--out", &o, "--bpm", "fast"]),
            ),
            (
                "--length 0",
                args(&[&i, "--dry", "--out", &o, "--length", "0"]),
            ),
            (
                "--length not a number",
                args(&[&i, "--dry", "--out", &o, "--length", "many"]),
            ),
            (
                "--length too many bars",
                args(&[&i, "--dry", "--out", &o, "--length", "100000"]),
            ),
            (
                "--fs fractional",
                args(&[&i, "--dry", "--out", &o, "--fs", "96000.5"]),
            ),
            (
                "--fs not a number",
                args(&[&i, "--dry", "--out", &o, "--fs", "fast"]),
            ),
            ("--res 0", args(&[&i, "--dry", "--out", &o, "--res", "0"])),
            (
                "--look bogus",
                args(&[&i, "--dry", "--out", &o, "--look", "Scope"]),
            ),
            (
                "empty --wav",
                args(&[&i, "--dry", "--out", &o, "--wav", ""]),
            ),
            (
                "empty --out",
                args(&[&i, "--dry", "--wav", &w, "--out", ""]),
            ),
            (
                "empty --control",
                args(&[&i, "--dry", "--out", &o, "--control", ""]),
            ),
            (
                "empty --events",
                args(&[&i, "--dry", "--out", &o, "--events", ""]),
            ),
            (
                "empty --tap",
                args(&[&i, "--dry", "--out", &o, "--tap", ""]),
            ),
        ];
        for flag in [
            "--clock",
            "--bpm",
            "--length",
            "--wav",
            "--out",
            "--control",
            "--events",
            "--tap",
            "--fs",
            "--res",
            "--look",
        ] {
            let mut argv = base.clone();
            argv.push(flag.to_string());
            cases.push((flag, argv));
        }

        for (what, argv) in cases {
            let fail = execute(&argv)
                .err()
                .unwrap_or_else(|| panic!("{what}: expected a usage error, got a success"));
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
            if what.starts_with("--length") || what == "unknown option" {
                assert!(
                    fail.msg.contains("--length") || fail.msg.contains("--bogus"),
                    "{what}: the message names the option: {}",
                    fail.msg
                );
            }
            assert_exit(run(&argv), 2);
        }
        assert!(
            !wav.exists() && !png.exists() && !log.exists(),
            "no artifact for any bad command line"
        );

        // A dangling option message names the flag and asks for a value.
        let fail = execute(&args(&[&i, "--dry", "--out", &o, "--bpm"])).expect_err("dangling");
        assert!(
            fail.msg.contains("--bpm") && fail.msg.contains("value"),
            "{}",
            fail.msg
        );
    }

    #[test]
    fn show_unknown_file_and_malformed_input_fail_with_clear_messages() {
        let mut scratch = Scratch::new("bad-input");
        let png = scratch.path("png");
        let o = png.to_str().unwrap().to_string();
        let missing = scratch.path("owb");
        let argv = args(&[missing.to_str().unwrap(), "--dry", "--out", &o]);
        let fail = execute(&argv).expect_err("a missing file must fail");
        assert_eq!(fail.code, 1, "a missing input is an exit-1 failure");
        assert!(
            fail.msg.contains("cannot read") && fail.msg.contains(&missing.display().to_string()),
            "the message names the read and the path: {}",
            fail.msg
        );
        assert_exit(run(&argv), 1);

        // Malformed JSON names the load step.
        let broken = scratch.file("owb", "{\"format\": \"owb.project/1\"");
        let argv = args(&[broken.to_str().unwrap(), "--dry", "--out", &o]);
        let fail = execute(&argv).expect_err("malformed JSON must fail");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("cannot load") && fail.msg.contains(&broken.display().to_string()),
            "{}",
            fail.msg
        );
        assert_exit(run(&argv), 1);

        // A malformed event script names the file and the line.
        let input = write_project(&mut scratch, &show_project());
        let bad_script = scratch.file("txt", "not-a-beat 36 100\n");
        let argv = args(&[
            input.to_str().unwrap(),
            "--dry",
            "--out",
            &o,
            "--events",
            bad_script.to_str().unwrap(),
        ]);
        let fail = execute(&argv).expect_err("a malformed script must fail");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("line 1")
                && fail.msg.contains(bad_script.to_str().unwrap())
                && fail.msg.contains("beat"),
            "the message names the line and the field: {}",
            fail.msg
        );
        assert_exit(run(&argv), 1);

        // A missing event script is exit 1, naming the read.
        let absent = scratch.path("txt");
        let argv = args(&[
            input.to_str().unwrap(),
            "--dry",
            "--out",
            &o,
            "--events",
            absent.to_str().unwrap(),
        ]);
        let fail = execute(&argv).expect_err("a missing script must fail");
        assert_eq!(fail.code, 1);
        assert!(fail.msg.contains("cannot read"), "{}", fail.msg);
        assert!(!png.exists(), "no output for a failed input");
    }

    #[test]
    fn show_unwritable_output_is_exit_1_not_panic() {
        let mut scratch = Scratch::new("unwritable");
        let input = write_project(&mut scratch, &show_project());
        let dir = scratch.dir();
        let wav = scratch.path("wav");
        let png = scratch.path("png");
        let jsonl = scratch.path("jsonl");
        let (w, o, c) = (
            wav.to_str().unwrap().to_string(),
            png.to_str().unwrap().to_string(),
            jsonl.to_str().unwrap().to_string(),
        );
        let d = dir.to_str().unwrap().to_string();

        let cases: [(&str, &str, &str, &str); 3] = [
            ("--wav", &d, &o, &c),
            ("--out", &w, &d, &c),
            ("--control", &w, &o, &d),
        ];
        for (what, wav_path, out_path, control_path) in cases {
            let argv = args(&[
                input.to_str().unwrap(),
                "--dry",
                "--res",
                "16",
                "--wav",
                wav_path,
                "--out",
                out_path,
                "--control",
                control_path,
            ]);
            let result = std::panic::catch_unwind(AssertUnwindSafe(|| execute(&argv)));
            let fail = match result {
                Ok(rest) => rest.expect_err(what),
                Err(_) => panic!("{what} panicked instead of returning an error"),
            };
            assert_eq!(fail.code, 1, "{what}: {fail:?}");
            assert!(
                fail.msg.contains("cannot write"),
                "{what}: message explains the failure: {}",
                fail.msg
            );
            assert_exit(run(&argv), 1);
        }
    }

    #[test]
    fn show_help_lists_the_command_and_its_flags() {
        let text = usage();
        assert!(
            text.contains("usage: owb show <file.owb> --dry"),
            "usage names the command: {text}"
        );
        for flag in [
            "--dry",
            "--clock",
            "--bpm",
            "--length",
            "--wav",
            "--out",
            "--control",
            "--events",
            "--tap",
            "--fs",
            "--res",
            "--look",
        ] {
            assert!(text.contains(flag), "usage must mention {flag}");
        }
        assert_exit(run(&["--help".to_string()]), 0);
        assert_exit(run(&["-h".to_string()]), 0);
        // `--help` prints the usage and does not treat the missing file as an error.
        assert_exit(run(&args(&["--help", "--bogus"])), 0);
    }

    #[test]
    fn show_is_listed_and_dispatched() {
        let text = crate::cmd::usage_text();
        assert!(
            text.contains("show <file.owb> --dry"),
            "the command list must mention show: {text}"
        );
        // `owb show` reaches the show parser: a missing file is its exit-2 usage error, not
        // the unknown-command one, and nothing lands on stdout.
        let mut out = String::new();
        assert_exit(
            crate::cmd::dispatch_with_writer(&args(&["show"]), &mut out),
            2,
        );
        assert!(
            out.is_empty(),
            "a usage error must not print to stdout, got {out:?}"
        );
        let mut out = String::new();
        assert_exit(
            crate::cmd::dispatch_with_writer(&args(&["show", "--bogus"]), &mut out),
            2,
        );
        assert!(out.is_empty(), "stderr only for a usage error: {out:?}");
    }

    // ---- s2b-10: CLI --param id=value on `owb show` ----

    fn run_show_param(
        input: &Path,
        wav: &Path,
        png: &Path,
        jsonl: &Path,
        param: &str,
    ) -> Result<Summary, Fail> {
        execute(&args(&[
            input.to_str().unwrap(),
            "--dry",
            "--length",
            "1",
            "--fs",
            "96000",
            "--res",
            "64",
            "--wav",
            wav.to_str().unwrap(),
            "--out",
            png.to_str().unwrap(),
            "--control",
            jsonl.to_str().unwrap(),
            "--param",
            param,
        ]))
    }

    #[test]
    fn show_param_logs_control_line_and_is_byte_identical_across_runs() {
        let mut scratch = Scratch::new("param-show");
        let input = write_project(&mut scratch, &show_project());
        let (wav_a, png_a, log_a) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );
        let (wav_b, png_b, log_b) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );

        let a = run_show_param(&input, &wav_a, &png_a, &log_a, "xform.rx=15")
            .expect("parameterised show renders");
        let b = run_show_param(&input, &wav_b, &png_b, &log_b, "xform.rx=15")
            .expect("parameterised show replay renders");
        assert!(
            a.to_string().contains("param xform.rx=15"),
            "header echoes the effective override: {a}"
        );
        assert_eq!(a.to_string().lines().count(), 1, "one summary line");
        assert_eq!(a.control_events, 1, "the CLI override is one control event");

        let log_text = std::fs::read_to_string(&log_a).expect("control log reads");
        assert_eq!(
            log_text.lines().count(),
            1,
            "one line per override: {log_text:?}"
        );
        assert!(
            log_text.contains("\"action\":\"param\""),
            "ControlEvent-shaped param line: {log_text:?}"
        );
        assert!(
            log_text.contains("\"target\":\"xform.rx\""),
            "the log names the override id: {log_text:?}"
        );
        assert!(
            log_text.contains("\"value\":15.0"),
            "the log carries the clamped value: {log_text:?}"
        );

        for (a, b, what) in [
            (&wav_a, &wav_b, "WAV"),
            (&png_a, &png_b, "PNG"),
            (&log_a, &log_b, "control log"),
        ] {
            assert_eq!(
                std::fs::read(a).expect("first run output reads"),
                std::fs::read(b).expect("second run output reads"),
                "{what} must be byte-identical across runs"
            );
        }
        assert!(b.to_string().contains("param xform.rx=15"), "{b}");
    }

    #[test]
    fn show_param_bad_ids_exit_2_with_the_id() {
        let mut scratch = Scratch::new("param-show-bad");
        let input = write_project(&mut scratch, &show_project());
        let (wav, png, log) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );
        for (param, needle) in [
            ("nope.x=1", "nope.x"),
            ("xform.rx", "xform.rx"),
            ("xform.rx=NaN", "xform.rx"),
            ("look.exposure=2", "look.exposure"),
        ] {
            let fail =
                run_show_param(&input, &wav, &png, &log, param).expect_err("bad --param must fail");
            assert_eq!(fail.code, 2, "{}", fail.msg);
            assert!(fail.msg.contains(needle), "{}", fail.msg);
            assert!(!wav.exists(), "--param {param} must not write a WAV");
        }
    }

    // ---- s6-05: `--tap <wav>` audio tap replay ----

    /// Run `execute` on `input` with the fixed render flags (2 bars, 96 kHz, 64 px, internal
    /// clock at 120 bpm), `extra` arguments before the output paths.
    fn run_show_tap(
        input: &Path,
        extra: &[&str],
        wav: &Path,
        png: &Path,
        jsonl: &Path,
    ) -> Result<Summary, Fail> {
        let mut argv = args(&[
            input.to_str().unwrap(),
            "--dry",
            "--clock",
            "internal",
            "--bpm",
            "120",
            "--length",
            "2",
            "--fs",
            "96000",
            "--res",
            "64",
        ]);
        argv.extend(extra.iter().map(|s| s.to_string()));
        argv.extend(args(&[
            "--wav",
            wav.to_str().unwrap(),
            "--out",
            png.to_str().unwrap(),
            "--control",
            jsonl.to_str().unwrap(),
        ]));
        execute(&argv)
    }

    #[test]
    fn show_tap_wav_fires_audio_trigger_and_logs_each_frame() {
        let mut scratch = Scratch::new("tap-fire");
        let input = write_project(&mut scratch, &tap_project());
        let tap = write_click_wav(&mut scratch);
        let (wav_a, png_a, log_a) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );
        let (wav_b, png_b, log_b) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );
        let extra = ["--tap", tap.to_str().unwrap()];

        let a = run_show_tap(&input, &extra, &wav_a, &png_a, &log_a)
            .expect("the tap-driven show must render");
        let b = run_show_tap(&input, &extra, &wav_b, &png_b, &log_b)
            .expect("the tap replay must render");

        // Summary: 240 frames, 1 ControlEvent (the audio fire), 60 tap frames (1 s WAV at
        // 48 kHz / 60 fps).
        assert_eq!(a.frames, 240);
        assert_eq!(a.control_events, 1, "one audio trigger firing");
        assert_eq!(a.tap, Some(60), "1 s of 48 kHz WAV = 60 tap frames");
        assert!(a.to_string().contains("1 control event,"), "{a}");
        assert!(a.to_string().contains(", tap 60 frames"), "{a}");
        assert_eq!(a.to_string().lines().count(), 1, "one summary line");

        let text = std::fs::read_to_string(&log_a).expect("read the control track");
        assert!(text.ends_with('\n'), "JSONL is newline-terminated");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 61, "1 audio fire + 60 tap lines: {text:?}");

        // Line 0: the runtime's own ControlEvent for the audio fire: source audio, address
        // `onset/full`, the flux value, a scene launch on the next bar.
        let fire = lines[0];
        assert!(
            fire.starts_with(
                "{\"row\":0,\"source\":\"audio\",\"address\":\"onset/full\",\"value\":"
            ),
            "{fire}"
        );
        assert!(
            fire.ends_with(",\"action\":\"scene\",\"quantise\":\"next_bar\",\"target\":\"verse\"}"),
            "{fire}"
        );
        let value = json_field_f64(fire, "value").expect("the fire line carries a value");
        assert!(
            value > 0.1 && value <= 1.0,
            "the onset flux is clamped into 0..1: {value}"
        );

        // Lines 1..: one tap reading per delivered frame, in tap frame order.
        let tap_lines = &lines[1..];
        assert_eq!(tap_lines.len(), 60);
        for (index, line) in tap_lines.iter().enumerate() {
            assert!(
                line.starts_with(&format!("{{\"source\":\"tap\",\"index\":{index},\"beat\":")),
                "tap line {index}: {line}"
            );
            assert!(
                line.contains("\"tempo_bpm\":null"),
                "no tempo with one onset: {line}"
            );
            let beat = json_field_f64(line, "beat").expect("a numeric beat");
            assert!(
                (beat - index as f64 / 30.0).abs() < 1e-9,
                "tap frame {index} sits at beat {} on the 120 bpm clock: {beat}",
                index as f64 / 30.0
            );
        }
        // The click at sample 4000 is tap frame 5: the one onset frame, and the one frame
        // whose flux crossed the row's 0.1 threshold.
        let onsets: Vec<&str> = tap_lines
            .iter()
            .copied()
            .filter(|line| line.contains("\"onset\":true"))
            .collect();
        assert_eq!(onsets.len(), 1, "one click, one onset frame");
        assert!(
            onsets[0].starts_with("{\"source\":\"tap\",\"index\":5,\"beat\":"),
            "{}",
            onsets[0]
        );
        let flux = json_field_f64(onsets[0], "flux").expect("a numeric flux");
        assert!(flux > 0.1, "frame 5 flux clears the 0.1 threshold: {flux}");
        assert!(
            json_field_f64(onsets[0], "level").unwrap_or(0.0) > 0.0,
            "{}",
            onsets[0]
        );

        // The scene launch lands on the bar line at beat 4.0 = render frame 120 (NextBar):
        // before it the timeline cue `intro` (oscillation `a`) plays, after it the launched
        // scene `verse` (oscillation `b`).
        let (frames, fs) = crate::wav::read_wav(&wav_a, 1600).expect("read the show WAV");
        assert_eq!(fs, 96_000.0);
        assert_eq!(frames.len(), 240);
        assert_ne!(
            frames[0].xy, frames[120].xy,
            "the audio trigger launches verse at beat 4.0 (frame 120)"
        );
        assert_ne!(
            frames[119].xy, frames[120].xy,
            "the launch lands on the bar line, not early"
        );

        // Two runs write byte-identical artifacts (no wall clock, deterministic tap log).
        for (a, b, what) in [
            (&wav_a, &wav_b, "WAV"),
            (&png_a, &png_b, "PNG"),
            (&log_a, &log_b, "control log"),
        ] {
            assert_eq!(
                std::fs::read(a).expect("first run output reads"),
                std::fs::read(b).expect("second run output reads"),
                "{what} must be byte-identical across runs"
            );
        }
        assert_eq!(
            b.to_string()
                .replace(b.wav.to_str().unwrap(), "WAV")
                .replace(b.out.to_str().unwrap(), "PNG")
                .replace(b.control.to_str().unwrap(), "JSONL"),
            a.to_string()
                .replace(a.wav.to_str().unwrap(), "WAV")
                .replace(a.out.to_str().unwrap(), "PNG")
                .replace(a.control.to_str().unwrap(), "JSONL"),
            "the replay's summary differs only in the output paths"
        );
    }

    #[test]
    fn show_tap_without_audio_rows_exits_zero_and_only_adds_tap_lines() {
        let mut scratch = Scratch::new("tap-no-rows");
        let input = write_project(&mut scratch, &show_project());
        let tap = write_click_wav(&mut scratch);
        let (wav_a, png_a, log_a) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );
        let (wav_b, png_b, log_b) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );
        let with_tap = run_show_tap(
            &input,
            &["--tap", tap.to_str().unwrap()],
            &wav_a,
            &png_a,
            &log_a,
        )
        .expect("a show with no audio rows still accepts --tap");
        let plain = run_show_tap(&input, &[], &wav_b, &png_b, &log_b)
            .expect("the same show without --tap renders");

        assert_eq!(with_tap.tap, Some(60), "the tap still replays every frame");
        assert_eq!(plain.tap, None);
        assert_eq!(with_tap.control_events, 0, "no audio row: nothing fires");
        assert_eq!(plain.control_events, 0);

        let tap_log = std::fs::read_to_string(&log_a).expect("read the tap control track");
        let plain_log = std::fs::read_to_string(&log_b).expect("read the plain control track");
        assert_eq!(plain_log, "", "no trigger fired without the tap");
        let runtime_lines: Vec<&str> = tap_log
            .lines()
            .filter(|line| !line.starts_with("{\"source\":\"tap\","))
            .collect();
        assert!(
            runtime_lines.is_empty(),
            "no ControlEvent was logged: {runtime_lines:?}"
        );
        assert_eq!(
            runtime_lines.join("\n"),
            plain_log,
            "the runtime (fire) part is exactly the no-tap log"
        );
        assert_eq!(
            tap_log.lines().count(),
            60,
            "one tap line per delivered frame"
        );
        assert!(
            tap_log
                .lines()
                .all(|line| line.starts_with("{\"source\":\"tap\",\"index\":")),
            "the tap adds reading lines only: {tap_log:?}"
        );
        assert!(
            tap_log.contains("\"onset\":true"),
            "the click shows up in the tap lines"
        );

        // The tap changes nothing in the audio render: WAV and PNG match the no-tap run.
        assert_eq!(
            std::fs::read(&wav_a).expect("tap WAV reads"),
            std::fs::read(&wav_b).expect("plain WAV reads"),
            "the tap does not change the WAV render"
        );
        assert_eq!(
            std::fs::read(&png_a).expect("tap PNG reads"),
            std::fs::read(&png_b).expect("plain PNG reads"),
            "the tap does not change the PNG"
        );
    }

    #[test]
    fn show_tap_modulators_drive_the_picture_from_the_replay() {
        // The show's `tap_modulators` map the high-band RMS onto `fit.margin` (0..=0.5).
        // Two replays of the same show — a silent music input and a click at sample 4000 —
        // must render identical frames except the one frame the click's tap frame lands on:
        // the modulator latches once per tap frame (`Layer::Track`) and the picture follows
        // the feature.
        let mut scratch = Scratch::new("tap-mod");
        let mut p = show_project();
        p.tap_modulators = vec![TapModulator {
            target: "fit.margin".into(),
            feature: TapFeature::High,
            amount: 1.0,
            offset: 0.0,
        }];
        let input = write_project(&mut scratch, &p);
        let silent = write_silence_wav(&mut scratch);
        let click = write_click_wav(&mut scratch);
        let (wav_s, png_s, log_s) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );
        let (wav_c, png_c, log_c) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );
        let a = run_show_tap(
            &input,
            &["--tap", silent.to_str().unwrap()],
            &wav_s,
            &png_s,
            &log_s,
        )
        .expect("the silent replay renders");
        let b = run_show_tap(
            &input,
            &["--tap", click.to_str().unwrap()],
            &wav_c,
            &png_c,
            &log_c,
        )
        .expect("the click replay renders");
        assert_eq!(a.tap, Some(60));
        assert_eq!(b.tap, Some(60));
        assert_eq!(a.control_events, 0, "no audio rows on this show");
        assert_eq!(b.control_events, 0);

        let n = 1_600usize;
        let frames_silent = wav_frames(&wav_s, n);
        let frames_click = wav_frames(&wav_c, n);
        assert_eq!(frames_silent.len(), a.frames as usize);
        assert_eq!(frames_click.len(), b.frames as usize);
        let differing: Vec<usize> = frames_silent
            .iter()
            .zip(&frames_click)
            .enumerate()
            .filter(|(_, (a, b))| a != b)
            .map(|(index, _)| index)
            .collect();
        // The click's 4 ms exponential decay (2 kHz, 0.9 amplitude) spills a tiny
        // high-band reading into the *next* tap frame (frame 6), so the modulator latches
        // a small margin there too; since #38 re-laid the scan samples those small margin
        // differences cross a 16-bit quantisation boundary and frame 6 differs as well
        // (on the old fixed gap layout it rounded to identical samples). Every other
        // frame — before the click and from frame 7 on — is untouched.
        assert_eq!(
            differing,
            vec![5, 6],
            "the tap frames of the click (5) and its decay tail (6) are the frames the modulator moves"
        );
        // And the modulated frame is the one the click's high-band reading maps to: the
        // silence latched `fit.margin` to 0, the click latches it above 0.
        assert_ne!(
            frames_silent[5], frames_click[5],
            "the high-band feature drives the picture"
        );
    }

    #[test]
    fn show_tap_bad_wav_is_a_usage_error_and_writes_nothing() {
        let mut scratch = Scratch::new("tap-bad");
        let input = write_project(&mut scratch, &show_project());
        let missing = scratch.path("wav");
        let bad = scratch.file("wav", "this is not a RIFF/WAVE file");
        let (wav, png, log) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );
        let (w, o, c) = (
            wav.to_str().unwrap().to_string(),
            png.to_str().unwrap().to_string(),
            log.to_str().unwrap().to_string(),
        );
        let missing_s = missing.to_str().unwrap().to_string();
        let bad_s = bad.to_str().unwrap().to_string();
        let i = input.to_str().unwrap().to_string();
        let cases: Vec<(&str, Vec<String>)> = vec![
            (
                "missing --tap WAV",
                args(&[
                    &i,
                    "--dry",
                    "--wav",
                    &w,
                    "--out",
                    &o,
                    "--control",
                    &c,
                    "--tap",
                    &missing_s,
                ]),
            ),
            (
                "malformed --tap WAV",
                args(&[
                    &i,
                    "--dry",
                    "--wav",
                    &w,
                    "--out",
                    &o,
                    "--control",
                    &c,
                    "--tap",
                    &bad_s,
                ]),
            ),
            (
                "empty --tap",
                args(&[
                    &i,
                    "--dry",
                    "--wav",
                    &w,
                    "--out",
                    &o,
                    "--control",
                    &c,
                    "--tap",
                    "",
                ]),
            ),
            (
                "dangling --tap",
                args(&[
                    &i,
                    "--dry",
                    "--wav",
                    &w,
                    "--out",
                    &o,
                    "--control",
                    &c,
                    "--tap",
                ]),
            ),
        ];
        for (what, argv) in &cases {
            let fail = execute(argv)
                .err()
                .unwrap_or_else(|| panic!("{what}: expected an error, got a success"));
            assert_eq!(fail.code, 2, "{what}: a usage-style error: {fail:?}");
            assert!(
                fail.msg.contains("--tap"),
                "{what}: the message names --tap: {}",
                fail.msg
            );
            assert_exit(run(argv), 2);
        }
        let fail = execute(&cases[0].1).expect_err("missing WAV");
        assert!(
            fail.msg.contains(&missing_s),
            "the message names the missing path: {}",
            fail.msg
        );
        let fail = execute(&cases[1].1).expect_err("malformed WAV");
        assert!(
            fail.msg.contains(&bad_s),
            "the message names the malformed path: {}",
            fail.msg
        );
        assert!(
            !wav.exists() && !png.exists() && !log.exists(),
            "a bad --tap must not write any output file"
        );
    }

    #[test]
    fn show_tap_stream_matches_replay_wav_frames() {
        let mut scratch = Scratch::new("tap-replay");
        let input = write_project(&mut scratch, &show_project());
        let tap = write_click_wav(&mut scratch);
        let (wav, png, log) = (
            scratch.path("wav"),
            scratch.path("png"),
            scratch.path("jsonl"),
        );
        let summary = run_show_tap(&input, &["--tap", tap.to_str().unwrap()], &wav, &png, &log)
            .expect("the tap show renders");

        // The library entry point produces the same stream the CLI replays: 60 frames,
        // deterministic, onset on frame 5.
        let bytes = std::fs::read(&tap).expect("read the tap WAV");
        let frames = replay_wav(&bytes, TapSettings::default()).expect("replay_wav parses it");
        assert_eq!(
            frames,
            replay_wav(&bytes, TapSettings::default()).expect("replayed twice"),
            "replay_wav is deterministic"
        );
        assert_eq!(frames.len(), 60, "1 s at 48 kHz / 60 fps is 60 tap frames");
        assert_eq!(
            frames.len(),
            summary.tap.expect("--tap delivered frames"),
            "every replay_wav frame was delivered"
        );
        let onsets: Vec<u64> = frames.iter().filter(|f| f.onset).map(|f| f.index).collect();
        assert_eq!(
            onsets,
            vec![5],
            "the click at sample 4000 onsets on frame 5"
        );

        // The CLI logged exactly one tap line per replay_wav frame and the same values.
        let text = std::fs::read_to_string(&log).expect("read the control track");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            frames.len(),
            "one tap line per replay_wav frame"
        );
        for (i, (line, frame)) in lines.iter().zip(frames.iter()).enumerate() {
            assert_eq!(frame.index, i as u64, "sequential tap frame indices");
            assert!(
                line.starts_with(&format!("{{\"source\":\"tap\",\"index\":{},", frame.index)),
                "line {i}: {line}"
            );
            let features = format!(
                "\"level\":{:?},\"low\":{:?},\"mid\":{:?},\"high\":{:?},\"flux\":{:?},",
                frame.level, frame.low, frame.mid, frame.high, frame.flux
            );
            assert!(
                line.contains(&features),
                "line {i} carries the replay_wav features: {line}"
            );
            let tempo = match frame.tempo_bpm {
                Some(bpm) => format!("{bpm:?}"),
                None => "null".to_string(),
            };
            let tail = format!(
                "\"onset\":{},\"tempo_bpm\":{tempo},\"phase_01\":{:?}}}",
                frame.onset, frame.phase_01
            );
            assert!(
                line.ends_with(&tail),
                "line {i} carries onset/tempo/phase: {line}"
            );
        }
    }
}
