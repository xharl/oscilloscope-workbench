//! `owb project play` — run a `.owb` live (clock → `Session` → device).
//!
//! ```text
//! owb project play <file.owb> [--clock internal|midi] [--midi-port NAME] [--device ID]
//! [--seconds S | --frames N] [--bpm X] [--quantise now|beat|bar]
//! [--list-devices] [--list-ports] [--dry]
//! ```
//!
//! The live counterpart of `owb project render`: `crates/owb-project`'s [`Session`] turns a
//! beat into a frame, this command turns wall time into a beat and hands every frame to the
//! audio device. One thread, one loop, `Instant` pacing: no render thread, no queue of
//! frames, nothing to keep in sync.
//!
//! # Frame <-> time
//!
//! Every frame is `n = Project::samples_per_frame()` samples at [`DEFAULT_FS`] Hz (96 000,
//! the same rate `owb project render` uses for its grid), so one frame lasts `dt = n / fs`
//! seconds and a run produces `fs / n` frames per second (60 fps for the usual 1600-sample
//! scan). One frame is one device write; the beat that frame shows is whatever the clock
//! says when the frame is produced.
//!
//! # Clocks
//!
//! * `--clock internal`: [`Session::transport_start`] at t0, then
//! [`Session::advance_internal`] with the measured elapsed time on every turn. A stalled
//! turn (the device refused a frame, the process was descheduled) advances the clock by at
//! most [`MAX_CLOCK_STEP`], so the beat cannot leap a whole section after a hiccup.
//! * `--clock midi`: `MidirSource::open(port)` — on failure the error and the available port
//! names are printed and the command exits 1. The port is then drained **non-blocking on
//! every turn** as *messages* ([`MidirSource::drain_messages`], the split-message carry
//! included) and every message goes to [`Session::on_midi`] at the turn's instant: `Clock` /
//! `Start` / `Continue` / `Stop` drive the session's `MidiClockFollower`, so the transport
//! locks once the follower has seen its 24 ticks, and note/CC presses fire the project's
//! triggers (quantised by `--quantise`) exactly as they would on an internal-clock session.
//! Before the clock locks `frame_now` is `None` and silence frames keep the device fed.
//!
//! # `--dry`: the deterministic CI path
//!
//! No device, no wall clock: the internal clock is stepped by exactly `dt` per frame, frames
//! are rendered (so the engine really runs) and dropped. Frame `k` is rendered at the centre
//! of its span, `(k + 0.5) . dt . bpm / 60` — the same grid `owb project render` and the
//! GUI live run use (`docs/mix.md`), so a `--dry --music` frame is the render's frame of the same
//! index. Without `--frames`/`--seconds` a dry run plays one pass of the set
//! (`ceil(total_beats / beats_per_frame)` frames, the count `project render` prints for the
//! same project). A pass past [`MAX_FRAMES`] is the *same* `limit 200000` usage error
//! `project render` raises: the pass is refused, not silently truncated to the ceiling
//! (issue #63).
//!
//! One line is printed per bar boundary (*bar N frame K beat B*) and one per cue reached or
//! changed (*cue I (name) frame K beat B (cue starts at beat S)*), plus a summary; the same
//! command line always prints the same bytes. `B` is the centre beat the frame was rendered
//! at, so the first frame whose centre reaches a cue start is the frame that shows the new
//! cue; the cue line's "(cue starts at beat S)" names the grid boundary itself.
//!
//! # The audio tap (`--music`)
//!
//! When the run mixes a music bed, the same bed (before the mix) is the live music input for
//! the audio tap: each frame's slice `k·n .. k·n+n` goes through `owb_react::TapPump` on the
//! run's one clock, so a tap frame lands on every video frame. Every completed tap frame is
//! latched into the session's parameter store (`Layer::Track`) — the project's
//! `tap_modulators` drive registry parameters, and therefore the picture — and its eight
//! `AudioEvent`s go to the project's `audio` trigger rows at the run's `--quantise`. The tap
//! never reads the post-mix frame: a tap on the output would include the generated shape and
//! modulate itself. A run with no `--music` has no live music input, so the tap is idle.
//!
//! # While the transport is stopped
//!
//! `frame_now` is `None` until the clock is running (a MIDI clock that has not locked, or a
//! stopped transport): the loop then writes a silence frame (`Frame::new(0, n)`) instead of
//! skipping the turn, so the device stays fed at the frame rate and a later `Start` lands on
//! an unbroken stream.
//!
//! # Exit codes
//!
//! `0` success, `2` bad command line (no file, unknown flag, bad `--quantise`/`--clock`/
//! `--bpm`/`--seconds`/`--frames`, `--seconds` together with `--frames`, a boundless
//! `--dry` whose one pass is past the frame ceiling, `--dry` together with `--clock midi`),
//! `1` unreadable/malformed/invalid project, no audio device, a dead MIDI port or a failed
//! write. Nothing here panics on user input.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use owb_audio::cpal_sink::{output_devices, CpalSink};
use owb_audio::device::AudioSink;
use owb_control::midi::MidiMsg;
#[cfg(test)]
use owb_control::midi_live::ByteSource;
use owb_control::midi_live::MidirSource;
use owb_core::frame::Frame;
use owb_graph::Registry;
use owb_project::{parse_project, prepare_project, ClockSource, Quantise, Session};
use owb_react::TapPump;

use super::args::{
    option_value, parse_bpm, parse_finite, parse_frames_between, parse_seconds, Fail,
};

/// Stream rate of the frames (the `ideal-dc` preset's rate, as in `owb project render`).
const DEFAULT_FS: f64 = 96_000.0;

/// Upper bound on the frames one run may produce (55 minutes at 60 fps): a typo in
/// `--frames`/`--seconds` must not turn a live command into an endless one.
const MAX_FRAMES: u64 = 200_000;

/// Beats closer than this count as *on* a bar line: the transport accumulates `dt` in `f64`,
/// so the beat at a bar line can land a few ULPs below it.
const BEAT_GRID_EPS: f64 = 1e-9;

/// Largest real-time step one turn may add to the internal clock (a stall must not skip a
/// section of the set).
const MAX_CLOCK_STEP: f64 = 0.25;

/// Default lead of the live feeder (`--lead-ms`): frames are produced this far
/// ahead of the device so a scheduling or render hiccup cannot drain the ring
/// (an empty ring is silence on the DAC). `--lead-ms 0` restores the old
/// edge-riding pace (one frame queued, no headroom).
const DEFAULT_LEAD_MS: f64 = 100.0;
/// Upper bound for `--lead-ms`.
const MAX_LEAD_MS: f64 = 5_000.0;

/// Usage text for `--help` and for argument errors.
fn usage() -> &'static str {
    "usage: owb project play <file.owb> [--clock <internal|midi>] [--midi-port <name>]\n\
     \x20                     [--device <id>] [--seconds <S> | --frames <N>]\n\
     \x20                     [--bpm <tempo>] [--quantise <now|beat|bar>]\n\
     \x20                     [--lead-ms <ms>] [--music <file.wav>]\n\
     \x20                     [--mix-shape <g|gx,gy>] [--mix-music <g|gl,gr>]\n\
     \x20      owb project play --list-devices | --list-ports\n\n\
     Plays a .owb project live: a beat source (the internal clock, or an incoming MIDI\n\
     clock) drives the project's Session and every frame (n samples at 96000 Hz) goes to\n\
     an audio output device. While the transport is stopped, silence frames keep the\n\
     device fed.\n\n\
     options:\n  \
     <file.owb>          the project to play\n  \
     --clock <name>      internal (default) or midi\n  \
     --midi-port <name>  MIDI input port to follow, default: the first one\n  \
     --device <id>       cpal output device id or name, default device when omitted\n  \
     --seconds <S>       stop after S seconds of frames (default: until interrupted)\n  \
     --frames <N>        stop after N frames (mutually exclusive with --seconds)\n  \
     --bpm <tempo>       internal clock tempo override, 20..=300\n  \
     --lead-ms <ms>      produce frames this far ahead of the device (internal clock only;\n\
     \x20                    default 100, 0 = no lead: one frame queued, no headroom)\n  \
     --music <file.wav>  mix this stereo WAV (the music signal) into every frame\n  \
     --mix-shape <g>     shape gain, one value or gx,gy, default 1,1 (|g| <= 8)\n  \
     --mix-music <g>     music gain, one value or gl,gr, default 1,1 with --music (|g| <= 8)\n  \
     --quantise <when>   when cue triggers apply: now, beat (default) or bar\n  \
     --list-devices      print the host's output devices and exit\n  \
     --list-ports        print the host's MIDI input ports and exit\n  \
     --dry               deterministic run with no audio device: render and drop\n\
     \x20                    every frame, print one line per bar boundary (CI path)"
}

/// Where the beat comes from (`--clock`).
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

    /// `"internal"` / `"midi"`, for the header line.
    fn name(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::Midi => "midi",
        }
    }

    /// The session's own clock source.
    fn source(self) -> ClockSource {
        match self {
            Self::Internal => ClockSource::Internal,
            Self::Midi => ClockSource::Midi,
        }
    }
}

/// When a cue trigger applies (`--quantise`): the session's [`Quantise`], default `beat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum When {
    Now,
    Beat,
    Bar,
}

impl When {
    /// `--quantise <when>`; anything but the three names is a usage error.
    fn parse(raw: &str) -> Result<Self, Fail> {
        match raw {
            "now" => Ok(Self::Now),
            "beat" => Ok(Self::Beat),
            "bar" => Ok(Self::Bar),
            other => Err(Fail::usage(format!(
                "--quantise needs now, beat or bar, got {other:?}"
            ))),
        }
    }

    /// The session quantisation this stands for.
    fn quantise(self) -> Quantise {
        match self {
            Self::Now => Quantise::Now,
            Self::Beat => Quantise::NextBeat,
            Self::Bar => Quantise::NextBar,
        }
    }

    /// `"now"` / `"beat"` / `"bar"`, for the header line.
    fn name(self) -> &'static str {
        match self {
            Self::Now => "now",
            Self::Beat => "beat",
            Self::Bar => "bar",
        }
    }
}

/// How long a run lasts (`--seconds` / `--frames`; neither = until interrupted).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Bound {
    None,
    Frames(u64),
    Seconds(f64),
}

/// Parsed command line (after the `play` subcommand word).
#[derive(Debug)]
struct Args {
    /// The `.owb` to play; `None` only for `--list-devices` / `--list-ports`.
    input: Option<PathBuf>,
    clock: Clock,
    /// `--midi-port`: the input port to follow (MIDI clock only).
    midi_port: Option<String>,
    /// `--device`: the cpal output device to open.
    device: Option<String>,
    bound: Bound,
    /// `--bpm`: internal clock tempo override.
    bpm: Option<f64>,
    /// `--lead-ms`: production lead in milliseconds (internal clock only;
    /// `None` = [`DEFAULT_LEAD_MS`]).
    lead_ms: Option<f64>,
    /// `--music`: a stereo WAV mixed into every frame (the music signal).
    music: Option<PathBuf>,
    /// `--mix-shape`: per-channel gain on the shape pair (X, Y), default 1,1.
    mix_shape: [f32; 2],
    /// `--mix-music`: per-channel gain on the music pair (left → X, right → Y).
    mix_music: Option<[f32; 2]>,
    quantise: When,
    list_devices: bool,
    list_ports: bool,
    dry: bool,
}

fn parse_args(args: &[String]) -> Result<Args, Fail> {
    let mut input: Option<PathBuf> = None;
    let mut clock = Clock::Internal;
    let mut midi_port: Option<String> = None;
    let mut device: Option<String> = None;
    let mut frames: Option<u64> = None;
    let mut seconds: Option<f64> = None;
    let mut bpm: Option<f64> = None;
    let mut lead_ms: Option<f64> = None;
    let mut music: Option<PathBuf> = None;
    let mut mix_shape: [f32; 2] = [1.0, 1.0];
    let mut mix_music: Option<[f32; 2]> = None;
    let mut quantise = When::Beat;
    let mut list_devices = false;
    let mut list_ports = false;
    let mut dry = false;

    let mut i = 0usize;
    while i < args.len() {
        let raw = args[i].clone();
        i += 1;
        if raw == "--list-devices" {
            list_devices = true;
            continue;
        }
        if raw == "--list-ports" {
            list_ports = true;
            continue;
        }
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
                let v = option_value(args, &mut i, inline, "--clock")?;
                clock = Clock::parse(&v)?;
            }
            "--midi-port" => {
                let v = option_value(args, &mut i, inline, "--midi-port")?;
                if v.is_empty() {
                    return Err(Fail::usage("--midi-port must not be empty"));
                }
                midi_port = Some(v);
            }
            "--device" => {
                let v = option_value(args, &mut i, inline, "--device")?;
                if v.is_empty() {
                    return Err(Fail::usage("--device must not be empty"));
                }
                device = Some(v);
            }
            "--seconds" => {
                let v = option_value(args, &mut i, inline, "--seconds")?;
                seconds = Some(parse_seconds(&v)?);
            }
            "--frames" => {
                let v = option_value(args, &mut i, inline, "--frames")?;
                frames = Some(parse_frames_between(&v, MAX_FRAMES)?);
            }
            "--bpm" => {
                let v = option_value(args, &mut i, inline, "--bpm")?;
                bpm = Some(parse_bpm(&v)?);
            }
            "--lead-ms" => {
                let v = option_value(args, &mut i, inline, "--lead-ms")?;
                let ms = parse_finite(&v, "--lead-ms")?;
                if !(0.0..=MAX_LEAD_MS).contains(&ms) {
                    return Err(Fail::usage(format!(
                        "--lead-ms must be 0..={MAX_LEAD_MS} ms, got {ms}"
                    )));
                }
                lead_ms = Some(ms);
            }
            "--music" => {
                music = Some(PathBuf::from(option_value(
                    args, &mut i, inline, "--music",
                )?))
            }
            "--mix-shape" => {
                let v = option_value(args, &mut i, inline, "--mix-shape")?;
                mix_shape = super::pipeline::parse_gain_pair(&v, "--mix-shape")?;
            }
            "--mix-music" => {
                let v = option_value(args, &mut i, inline, "--mix-music")?;
                mix_music = Some(super::pipeline::parse_gain_pair(&v, "--mix-music")?);
            }
            "--quantise" => {
                let v = option_value(args, &mut i, inline, "--quantise")?;
                quantise = When::parse(&v)?;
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

    let bound = match (frames, seconds) {
        (Some(_), Some(_)) => {
            return Err(Fail::usage(
                "--seconds and --frames bound the same run: give one of them",
            ))
        }
        (Some(n), None) => Bound::Frames(n),
        (None, Some(s)) => Bound::Seconds(s),
        (None, None) => Bound::None,
    };
    if bpm.is_some() && clock == Clock::Midi {
        return Err(Fail::usage(
            "--bpm overrides the internal clock's tempo; a MIDI clock has its own (use --clock internal)",
        ));
    }
    if lead_ms.is_some() && clock == Clock::Midi {
        return Err(Fail::usage(
            "--lead-ms leads the internal clock's feed; a MIDI clock is the beat itself (use --clock internal)",
        ));
    }
    if midi_port.is_some() && clock != Clock::Midi {
        return Err(Fail::usage(
            "--midi-port names the input to follow; it needs --clock midi",
        ));
    }
    if dry && clock == Clock::Midi {
        return Err(Fail::usage(
            "--dry steps the internal clock deterministically; drop --clock midi (or the MIDI port)",
        ));
    }
    if !list_devices && !list_ports && input.is_none() {
        return Err(Fail::usage(
            "missing <file.owb> (or use --list-devices / --list-ports)",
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

    Ok(Args {
        input,
        clock,
        midi_port,
        device,
        bound,
        bpm,
        lead_ms,
        music,
        mix_shape,
        mix_music,
        quantise,
        list_devices,
        list_ports,
        dry,
    })
}

/// The `--music` bed for a run: read and converted to the stream rate before any input
/// opens (a missing or unreadable bed never leaves a device open).
fn load_music(args: &Args, fs: f64) -> Result<Option<owb_audio::music::MusicBed>, Fail> {
    match &args.music {
        Some(path) => owb_audio::music::MusicBed::load(path, fs)
            .map(Some)
            .map_err(|err| Fail::failed(format!("--music {err}"))),
        None => Ok(None),
    }
}

/// The gains the run mixes with (`--mix-shape` / `--mix-music`; music 1,1 by default).
fn mix_gains(args: &Args) -> owb_dsp::mix::MixGains {
    owb_dsp::mix::MixGains::new(args.mix_shape, args.mix_music.unwrap_or([1.0, 1.0]))
}

/// The line naming the music bed and the gains, printed by both the dry and the live run.
fn music_line(
    args: &Args,
    bed: &owb_audio::music::MusicBed,
    gains: owb_dsp::mix::MixGains,
) -> String {
    let path = args
        .music
        .as_deref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    format!(
        "owb project play: music {path} ({} stereo pairs at {} Hz, shape {},{} / music {},{} gains)",
        bed.pairs(),
        DEFAULT_FS,
        gains.shape[0],
        gains.shape[1],
        gains.music[0],
        gains.music[1]
    )
}

/// What one completed run did (the structured counterpart of the printed lines).
#[derive(Debug, Clone, PartialEq)]
struct Outcome {
    /// The project's name.
    name: String,
    /// Cues in the setlist.
    cues: usize,
    /// Sum of the cue lengths.
    total_beats: f64,
    /// Tempo of the run (the project's, or `--bpm`).
    bpm: f64,
    /// Samples per frame.
    n: u32,
    /// Stream rate of the frames.
    fs: f64,
    /// Frames produced.
    frames: u64,
    /// Frames whose transport had no beat (silence written instead).
    silent: u64,
    /// Bar lines reported (including bar 0 at frame 0).
    bars: u64,
    /// Cue changes after the first frame.
    cue_changes: u64,
    /// Frames as seconds at `fs`.
    seconds: f64,
    /// `true` for a `--dry` run.
    dry: bool,
    /// Device the frames went to, when a device was opened.
    device: Option<String>,
    /// Tap frames the music bed delivered (0 without `--music`).
    tap: u64,
    /// `audio` trigger rows the tap stream fired (the control log's audio entries).
    tap_fires: u64,
}

impl Outcome {
    /// The one-line summary printed at the end of a run.
    fn line(&self) -> String {
        let kind = if self.dry { "dry run" } else { "played" };
        let mut line = format!(
            "owb project play: {kind}: {} frame{} ({:.3} s) of {} samples @ {} Hz @ {} bpm, \
             {} bar line{}, {} cue change{}, {} silent frame{}",
            self.frames,
            plural(self.frames),
            self.seconds,
            self.n,
            self.fs,
            self.bpm,
            self.bars,
            plural(self.bars),
            self.cue_changes,
            plural(self.cue_changes),
            self.silent,
            plural(self.silent),
        );
        if let Some(device) = &self.device {
            line.push_str(&format!(" on {device}"));
        }
        if self.tap > 0 {
            line.push_str(&format!(
                ", tap {} frame{}, {} audio fire{}",
                self.tap,
                plural(self.tap),
                self.tap_fires,
                plural(self.tap_fires)
            ));
        }
        line
    }
}

/// How many `audio` trigger rows the run's tap stream fired (the control log's audio
/// entries; `0` without `--music`).
fn audio_fires(session: &Session) -> u64 {
    session
        .control_log()
        .iter()
        .filter(|event| event.source == "audio")
        .count() as u64
}

/// `""` for one, `"s"` for everything else.
fn plural(count: u64) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// The bar index of `beat` (`meter[0]` beats per bar), tolerating the transport's `f64`
/// accumulation: a beat a few ULPs below a bar line is *on* it.
fn bar_index(beat: f64, bar_beats: f64) -> u64 {
    if !(bar_beats.is_finite() && bar_beats > 0.0) || !beat.is_finite() || beat < 0.0 {
        return 0;
    }
    let index = ((beat + BEAT_GRID_EPS) / bar_beats).floor();
    if index.is_finite() {
        index.max(0.0) as u64
    } else {
        0
    }
}

/// Prints one line per bar boundary and one per cue change, and counts both.
struct Reporter<'a> {
    /// Beats per bar (`meter[0]`, at least 1).
    bar_beats: f64,
    /// Cue index -> the oscillation it plays (the cue's display name).
    cue_names: &'a [String],
    /// Cue index -> the beat it starts at, so a line can say where the cue begins.
    cue_starts: &'a [f64],
    /// Last bar index reported.
    bar: Option<u64>,
    /// Last cue index reported.
    cue: Option<usize>,
    /// Bar lines printed so far.
    bars: u64,
    /// Cue changes after the first frame.
    cue_changes: u64,
}

impl<'a> Reporter<'a> {
    fn new(bar_beats: f64, cue_names: &'a [String], cue_starts: &'a [f64]) -> Self {
        Self {
            bar_beats,
            cue_names,
            cue_starts,
            bar: None,
            cue: None,
            bars: 0,
            cue_changes: 0,
        }
    }

    /// The oscillation name behind cue `index`, or `"?"` for an index the setlist does not
    /// have (a defensive branch: `locate` never returns one).
    fn cue_name(&self, index: usize) -> &str {
        self.cue_names.get(index).map(String::as_str).unwrap_or("?")
    }

    /// The beat cue `index` starts at, normalised to `+0.0`.
    ///
    /// `Project::cue_start_beats` folds with `f64::Sum`, whose identity is `-0.0`, so cue 0
    /// starts at negative zero and `{:.3}` would print `-0.000`.
    fn cue_start(&self, index: usize) -> f64 {
        self.cue_starts.get(index).copied().unwrap_or(0.0) + 0.0
    }

    /// Report the musical position at `frame`: the bar line, and the cue line the first time
    /// a cue is reached or changes.
    ///
    /// The two are separate lines because they answer different questions: the bar line is
    /// the grid, the cue line is the setlist. A cut that lands on a bar line therefore prints
    /// both, one after the other.
    fn observe(&mut self, out: &mut dyn fmt::Write, frame: u64, beat: f64, cue: usize) {
        let bar = bar_index(beat, self.bar_beats);
        if self.bar != Some(bar) {
            self.bar = Some(bar);
            self.bars += 1;
            let _ = writeln!(out, "bar {bar}  frame {frame}  beat {beat:.3}");
        }
        if self.cue != Some(cue) {
            if self.cue.is_some() {
                self.cue_changes += 1;
            }
            self.cue = Some(cue);
            let _ = writeln!(
                out,
                "cue {cue} ({})  frame {frame}  beat {beat:.3}  (cue starts at beat {:.3})",
                self.cue_name(cue),
                self.cue_start(cue)
            );
        }
    }
}

/// Prefill frames for a lead in milliseconds at a frame period `dt`:
/// `round(lead / 1000 / dt)`. A lead of 0 (or a non-finite value) is 0.
fn lead_frames_for(lead_ms: f64, dt: f64) -> u64 {
    if !(lead_ms.is_finite() && lead_ms > 0.0) || !(dt.is_finite() && dt > 0.0) {
        return 0;
    }
    (lead_ms / 1000.0 / dt).round() as u64
}

/// Frame `k` is due on the wall clock at `max(0, k - lead_frames) * dt` after
/// the loop starts: the first `lead_frames` frames are the prefill, written
/// back to back with no sleep.
fn due_frames(k: u64, lead_frames: u64) -> u64 {
    k.saturating_sub(lead_frames)
}

/// How far the internal clock advances for frame `k`: nothing for frame 0,
/// one grid beat (`dt`) for each prefilled frame — so the prefill is beats
/// 0, dt, 2·dt … rather than `lead` copies of beat 0 — and the measured
/// wall-clock step (capped at `max_step`) after the prefill. The result is
/// that frame k keeps its grid beat `k·dt` whether it was prefilled or paced.
fn internal_step(k: u64, lead_frames: u64, measured: f64, dt: f64, max_step: f64) -> f64 {
    if k == 0 {
        0.0
    } else if k <= lead_frames {
        dt
    } else {
        measured.min(max_step)
    }
}

/// Frames a run is bounded to; `None` = run until interrupted.
fn bound_frames(bound: Bound, dt: f64) -> Result<Option<u64>, Fail> {
    match bound {
        Bound::None => Ok(None),
        Bound::Frames(frames) => Ok(Some(frames)),
        Bound::Seconds(seconds) => {
            let raw = seconds / dt;
            if !raw.is_finite() {
                return Err(Fail::usage(format!(
                    "--seconds {seconds} is not a usable bound: one frame is {dt} s"
                )));
            }
            let frames = raw.round();
            if frames > MAX_FRAMES as f64 {
                return Err(Fail::usage(format!(
                    "--seconds {seconds} is {} frames at {} fps (limit {MAX_FRAMES})",
                    frames,
                    1.0 / dt
                )));
            }
            // A duration shorter than one frame still plays the frame it lands in.
            Ok(Some(if frames < 1.0 { 1 } else { frames as u64 }))
        }
    }
}

/// Frames one pass of the set takes in `--dry` mode: `ceil(total_beats / beats_per_frame)`,
/// with the same relative snap `owb project render` uses so a whole number of frames does not
/// gain one from an ULP.
///
/// A pass past [`MAX_FRAMES`] is the usage error `owb project render` already raises for the
/// same project (issue #63): the old code silently clamped the run to 200 000 frames, so a
/// dry run of a huge set played a truncated pass with no message while `render` refused it,
/// and the doc promise that the two agree held only below the ceiling.
fn one_pass_frames(total_beats: f64, beats_per_frame: f64, dt: f64) -> Result<u64, Fail> {
    if !(total_beats.is_finite() && total_beats > 0.0)
        || !(beats_per_frame.is_finite() && beats_per_frame > 0.0)
    {
        return Ok(1);
    }
    let ratio = total_beats / beats_per_frame;
    let nearest = ratio.round();
    let frames = if (ratio - nearest).abs() <= 1e-9 * ratio.max(1.0) {
        nearest
    } else {
        ratio.ceil()
    };
    if !frames.is_finite() || frames < 1.0 {
        return Ok(1);
    }
    if frames > MAX_FRAMES as f64 {
        return Err(Fail::usage(format!(
            "one pass of the project is {} frames at {} fps (limit {MAX_FRAMES}): it spans \
             {total_beats} beats of {beats_per_frame} beats per frame; pass --frames or \
             --seconds to play part of it",
            frames.round(),
            1.0 / dt
        )));
    }
    Ok(frames as u64)
}

/// Where the raw MIDI bytes come from.
///
/// The loop only ever calls [`MidiInput::drain_messages`], so the scripted arm drives the whole
/// pump — carry rule, parse, [`Session::on_midi`] — without hardware; the device arm is then the
/// one line a test cannot reach.
enum MidiInput {
    /// A `midir` connection, drained as it delivers (the only untested arm).
    Device(MidirSource),
    /// A byte script handed out in fixed-size chunks, one chunk per turn (tests).
    #[cfg(test)]
    Script(ByteSource),
}

impl MidiInput {
    /// Whatever arrived since the last turn, parsed to messages (never blocking).
    fn drain_messages(&mut self) -> Vec<MidiMsg> {
        match self {
            Self::Device(source) => source.drain_messages(),
            #[cfg(test)]
            Self::Script(source) => source.drain_messages(),
        }
    }
}

/// A MIDI input feeding the session from its raw message stream: transport bytes and the
/// project's note/CC triggers both arrive through [`Session::on_midi`].
struct MidiClock {
    input: MidiInput,
    /// The port that was opened, for the header line.
    port: String,
}

impl MidiClock {
    /// Open `port` (or the first input when `None`).
    ///
    /// A missing port is exit 1 with the host's port names listed: a live command that cannot
    /// hear the clock must say what it *could* hear instead.
    fn open(port: Option<&str>) -> Result<Self, Fail> {
        match MidirSource::open(port) {
            Ok((source, name)) => Ok(Self {
                input: MidiInput::Device(source),
                port: name,
            }),
            Err(err) => {
                let ports = match MidirSource::ports() {
                    Ok(names) if names.is_empty() => "(none)".to_string(),
                    Ok(names) => names.join(", "),
                    Err(list_err) => format!("(cannot list them: {list_err})"),
                };
                Err(Fail::failed(format!(
                    "cannot follow the MIDI clock: {err}\n  available MIDI input ports: {ports}\n  \
                     `owb project play --list-ports` prints them; `--clock internal` plays without one"
                )))
            }
        }
    }

    /// A scripted input for tests: `bytes` released `chunk` at a time, one chunk per turn.
    #[cfg(test)]
    fn scripted(bytes: &[u8], chunk: usize) -> Self {
        Self {
            input: MidiInput::Script(ByteSource::chunked(bytes, chunk)),
            port: "script".to_string(),
        }
    }

    /// Drain everything the port delivered since the last turn and feed every message to
    /// `session` at `now_secs`: `Clock` / `Start` / `Continue` / `Stop` move the follower, a
    /// note/CC press queues the project's trigger action at `quantise`. Returns the number of
    /// messages the turn saw.
    fn pump(&mut self, session: &mut Session, now_secs: f64, quantise: Quantise) -> usize {
        let messages = self.input.drain_messages();
        for msg in &messages {
            session.on_midi(msg, now_secs, quantise);
        }
        messages.len()
    }
}

/// Print the host's output devices; always exit 0 (the listing *is* the answer).
fn list_devices() {
    match output_devices() {
        Ok(devices) if devices.is_empty() => {
            println!("owb project play: no output devices reported by the host");
        }
        Ok(devices) => {
            for d in devices {
                println!(
                    "{} {}  id={}  default={} Hz {}ch {}",
                    if d.is_default { "*" } else { " " },
                    d.name,
                    d.id,
                    d.default_sample_rate,
                    d.default_channels,
                    d.default_sample_format
                );
            }
        }
        Err(err) => println!("owb project play: {err}"),
    }
}

/// Print the host's MIDI input ports; always exit 0.
fn list_ports() {
    match MidirSource::ports() {
        Ok(ports) if ports.is_empty() => {
            println!("owb project play: no MIDI input ports reported by the host");
        }
        Ok(ports) => {
            for name in ports {
                println!("{name}");
            }
        }
        Err(err) => println!("owb project play: {err}"),
    }
}

/// Queue one frame on the device, waiting for ring room instead of failing when the producer
/// runs ahead of the callback (the `owb play` rule).
fn push_frame(sink: &mut CpalSink, frame: &Frame) -> Result<(), Fail> {
    let need = sink.slots_for(frame.n as usize);
    if need > sink.ring_capacity_samples() {
        return Err(Fail::failed(format!(
            "one frame needs {need} ring slots but the ring holds {}",
            sink.ring_capacity_samples()
        )));
    }
    let mut spins = 0u32;
    while sink.queued_samples() + need > sink.ring_capacity_samples() {
        std::thread::sleep(Duration::from_millis(1));
        spins += 1;
        if spins > 5_000 {
            return Err(Fail::failed(format!(
                "the device stopped draining (queued {} of {} samples); last error: {:?}",
                sink.queued_samples(),
                sink.ring_capacity_samples(),
                sink.last_error()
            )));
        }
    }
    sink.write(frame)
        .map_err(|err| Fail::failed(format!("cannot write to the device: {err}")))
}

/// The facts about one run that the header, the loop and the summary all need.
///
/// Gathered once, before [`Session::new`] takes ownership of the project.
struct RunInfo {
    name: String,
    cues: usize,
    /// Cue index -> the oscillation it plays (the cue's display name).
    cue_names: Vec<String>,
    /// Cue index -> the beat it starts at.
    cue_starts: Vec<f64>,
    total_beats: f64,
    bpm: f64,
    /// Beats per bar (`meter[0]`, at least 1).
    bar_beats: f64,
    /// Samples per frame.
    n: u32,
}

impl RunInfo {
    /// The one-line header: what plays, how fast, and in which mode.
    fn header(&self, args: &Args, mode: &str) -> String {
        let fps = 1.0 / (f64::from(self.n) / DEFAULT_FS);
        format!(
            "owb project play: {:?}: {} cue{}, {} beats @ {} bpm, {} samples/frame @ {} Hz \
             ({fps:.3} fps), {} clock, quantise {}, {mode}",
            self.name,
            self.cues,
            if self.cues == 1 { "" } else { "s" },
            self.total_beats,
            self.bpm,
            self.n,
            DEFAULT_FS,
            args.clock.name(),
            args.quantise.name(),
        )
    }

    /// A report for this run with every counter at zero.
    fn outcome(&self, dry: bool) -> Outcome {
        Outcome {
            name: self.name.clone(),
            cues: self.cues,
            total_beats: self.total_beats,
            bpm: self.bpm,
            n: self.n,
            fs: DEFAULT_FS,
            frames: 0,
            silent: 0,
            bars: 0,
            cue_changes: 0,
            seconds: 0.0,
            dry,
            device: None,
            tap: 0,
            tap_fires: 0,
        }
    }
}

/// Read, parse and validate the project and build its session.
///
/// Nothing is printed here: a project, port or device that cannot start the run must not
/// leave a half-written header on stdout.
fn prepare(args: &Args, input: &PathBuf) -> Result<(Session, RunInfo), Fail> {
    let bytes = fs::read(input)
        .map_err(|err| Fail::failed(format!("cannot read {}: {err}", input.display())))?;
    let mut project = parse_project(&String::from_utf8_lossy(&bytes))
        .map_err(|err| Fail::failed(format!("cannot load {}: {err}", input.display())))?;

    // `--bpm` re-times the performance: the override replaces the project's tempo for the
    // clock *and* for the engine, so both agree on what a beat is.
    if let Some(bpm) = args.bpm {
        project.bpm = bpm;
        project
            .validate()
            .map_err(|err| Fail::failed(format!("cannot play {}: {err}", input.display())))?;
    }

    // Import paths belong to the document, not the process CWD (issue #90): a `.owb` that
    // says `assets/logo.svg` must play the same whether `owb project play` was started in
    // the project's directory or from a launcher, and a missing asset must fail here —
    // before the header, the device or the first frame — naming the node and the path.
    prepare_project(
        &mut project,
        input.parent().unwrap_or_else(|| Path::new("")),
    )
    .map_err(|err| Fail::failed(format!("cannot play {}: {err}", input.display())))?;

    let info = RunInfo {
        name: project.name.clone(),
        cues: project.cues.len(),
        cue_names: project
            .cues
            .iter()
            .map(|cue| cue.oscillation.clone())
            .collect(),
        cue_starts: (0..project.cues.len())
            .map(|index| project.cue_start_beats(index))
            .collect(),
        total_beats: project.total_beats(),
        bpm: project.bpm,
        bar_beats: f64::from(project.meter[0].max(1)),
        n: 0,
    };

    let session = Session::new(project, args.clock.source())
        .map_err(|err| Fail::failed(format!("cannot play {}: {err}", input.display())))?;
    let n = session
        .project()
        .samples_per_frame(&Registry::default())
        .map_err(|err| Fail::failed(format!("cannot play {}: {err}", input.display())))?;
    Ok((session, RunInfo { n, ..info }))
}

/// Do the work for a loaded project: `--dry` or the live loop, then the summary.
fn run_project(args: &Args, input: &PathBuf, out: &mut dyn fmt::Write) -> Result<Outcome, Fail> {
    let (mut session, info) = prepare(args, input)?;
    // The document mixer notes (`stream` is Rack-only, `mute` silences the output), once
    // per project and on stderr so the stdout header is unchanged.
    for note in session.project().mix_notes() {
        eprintln!("{note}");
    }
    if args.dry {
        dry_run(args, &mut session, &info, out)
    } else {
        live_run(args, &mut session, &info, out)
    }
}

/// `--dry`: the deterministic virtual clock. No device, no wall clock — frame `k` is
/// produced at the centre of its span, beat `(k + 0.5) . dt . bpm / 60` (the grid
/// `owb project render` and `owb project play --music` use), and dropped.
fn dry_run(
    args: &Args,
    session: &mut Session,
    info: &RunInfo,
    out: &mut dyn fmt::Write,
) -> Result<Outcome, Fail> {
    let dt = f64::from(info.n) / DEFAULT_FS;
    let beats_per_frame = dt * (info.bpm / 60.0);
    let frames = match bound_frames(args.bound, dt)? {
        Some(frames) => frames,
        None => one_pass_frames(info.total_beats, beats_per_frame, dt)?,
    };
    // The bed loads before the header: an unreadable `--music` prints no header.
    let music = load_music(args, DEFAULT_FS)?;
    let gains = mix_gains(args);
    // The live music input for the tap: the bed itself, pre-mix, one tap frame per video
    // frame (`TapPump::for_frames`).
    let mut tap = music
        .as_ref()
        .map(|_| TapPump::for_frames(DEFAULT_FS, info.n));
    let _ = writeln!(out, "{}", info.header(args, "dry run (no device)"));
    if let Some(bed) = &music {
        let _ = writeln!(out, "{}", music_line(args, bed, gains));
        let _ = writeln!(
            out,
            "owb project play: audio tap on the music bed (one tap frame per video frame)"
        );
    }

    let mut reporter = Reporter::new(info.bar_beats, &info.cue_names, &info.cue_starts);
    let mut outcome = info.outcome(true);
    session.transport_start(0.0);
    // Frame k is rendered at the centre of its span, `(k + 0.5)·beats_per_frame` — the grid
    // `owb project render` and `owb project play --music` use (`docs/mix.md`). Half a step first, then
    // one whole step per frame; the internal transport ignores the `now_secs` argument.
    session.advance_internal(dt * 0.5);
    for k in 0..frames {
        // The music slice for frame k is the tap's input too (pre-mix), pushed before the
        // frame renders so a latched modulator drives this frame's picture.
        if let (Some(pump), Some(bed)) = (tap.as_mut(), music.as_ref()) {
            let frames = pump
                .push(session, bed.frame(k, info.n), 2, args.quantise.quantise())
                .map_err(|err| Fail::failed(format!("cannot tap the music bed: {err}")))?;
            outcome.tap += frames.len() as u64;
        }
        // Produce frame k at the centre of its span; the transport is stepped by the session
        // (`advance_internal` below), so the wall-clock argument is not read.
        match session.frame_now(0.0) {
            Ok(Some(mut frame)) => {
                // The same slice-and-sum the live run and `project render --music` do:
                // the frame is then dropped (dry), the engine and the bed still work.
                if let Some(bed) = &music {
                    owb_dsp::mix::mix_into(&mut frame.xy, bed.frame(k, info.n), gains);
                }
            }
            Ok(None) => outcome.silent += 1,
            Err(err) => return Err(Fail::failed(format!("cannot render frame {k}: {err}"))),
        }
        if let Some(position) = session.position(0.0) {
            reporter.observe(out, k, position.beat, position.cue_index);
        }
        session.advance_internal(dt);
    }
    outcome.frames = frames;
    outcome.seconds = frames as f64 * dt;
    outcome.bars = reporter.bars;
    outcome.cue_changes = reporter.cue_changes;
    outcome.tap_fires = audio_fires(session);
    let _ = writeln!(out, "{}", outcome.line());
    Ok(outcome)
}

/// One live turn without a device: drain the MIDI input, if any, then ask the session for the
/// frame at `now_secs`.
///
/// `Ok(None)` means the transport has no beat (stopped, or a MIDI clock that has not locked):
/// the caller writes a silence frame instead of skipping the turn. The loop and the tests share
/// this, so a scripted run drives exactly the pump a port does.
fn turn_frame(
    session: &mut Session,
    midi: Option<&mut MidiClock>,
    now_secs: f64,
    quantise: Quantise,
) -> Result<Option<Frame>, String> {
    if let Some(source) = midi {
        source.pump(session, now_secs, quantise);
    }
    session.frame_now(now_secs)
}

/// The live loop: clock → `Session` → device, one thread, `Instant` pacing.
fn live_run(
    args: &Args,
    session: &mut Session,
    info: &RunInfo,
    out: &mut dyn fmt::Write,
) -> Result<Outcome, Fail> {
    let fs = DEFAULT_FS;
    let n = info.n;
    let dt = f64::from(n) / fs;
    // A bound that cannot be converted is a usage error and must not open anything.
    let limit = bound_frames(args.bound, dt)?;

    // The music bed first too: a missing or unreadable file fails like a dead MIDI port,
    // before any device is opened or a header is printed.
    let music = load_music(args, fs)?;
    let gains = mix_gains(args);
    let mut tap = music.as_ref().map(|_| TapPump::for_frames(fs, n));

    // Inputs first (no output yet): a dead MIDI port never opens the device, and a dead
    // device never leaves a header behind.
    let mut midi = match args.clock {
        Clock::Midi => Some(MidiClock::open(args.midi_port.as_deref())?),
        Clock::Internal => None,
    };
    let mut sink = CpalSink::new();
    if let Some(device) = &args.device {
        sink = sink.with_device(device.clone());
    }
    if let Err(err) = sink.open(fs, 2) {
        return Err(Fail::failed(format!(
            "no audio output at {fs} Hz stereo: {err}\n  try --dry (deterministic, no device) \
             or --list-devices"
        )));
    }
    let device_label = format!("{:?} ({})", sink.device_name(), sink.device_id());

    let mode = if args.bound == Bound::None {
        "playing until interrupted"
    } else {
        "playing"
    };
    let _ = writeln!(out, "{}", info.header(args, mode));
    if let Some(source) = &midi {
        let _ = writeln!(
            out,
            "owb project play: listening to MIDI input {:?} (clock + note/CC triggers)",
            source.port
        );
    }
    let _ = writeln!(
        out,
        "owb project play: device {device_label} @ {fs} Hz stereo {:?}",
        sink.sample_format()
    );
    if let Some(bed) = &music {
        let _ = writeln!(out, "{}", music_line(args, bed, gains));
        let _ = writeln!(
            out,
            "owb project play: audio tap on the music bed (one tap frame per video frame)"
        );
    }

    let mut reporter = Reporter::new(info.bar_beats, &info.cue_names, &info.cue_starts);
    let mut outcome = info.outcome(false);
    outcome.device = Some(device_label.clone());

    let silence = Frame::new(0, n);
    let start = Instant::now();
    let mut last = start;
    let mut k: u64 = 0;
    let mut failed = None;
    // Lead (internal clock only): frames are produced this far ahead of the
    // device, so the ring holds a cushion of audio instead of one frame riding
    // the edge of the callback. Frame k is due on the wall clock at
    // max(0, k - lead_frames) * dt; the first lead_frames frames are written
    // back to back, each advancing the clock one grid beat (dt) so they are
    // beats 0, dt, 2·dt ... and not `lead` copies of beat 0. A MIDI clock is
    // the beat itself — there is nothing to lead, so the old pace is kept.
    let lead_frames: u64 = match args.clock {
        Clock::Internal => lead_frames_for(args.lead_ms.unwrap_or(DEFAULT_LEAD_MS), dt),
        Clock::Midi => 0,
    };
    session.transport_start(0.0);
    loop {
        if let Some(limit) = limit {
            if k >= limit {
                break;
            }
        }
        // Every turn: the MIDI port first (non-blocking), so a clock tick or a trigger applies
        // to the beat this turn is about to render. The internal clock follows the wall clock
        // (after the prefill, where it steps one dt per frame); a stalled turn is capped so
        // the beat cannot leap a section.
        if args.clock == Clock::Internal {
            let tick = Instant::now();
            let measured = tick.saturating_duration_since(last).as_secs_f64();
            session.advance_internal(internal_step(k, lead_frames, measured, dt, MAX_CLOCK_STEP));
            last = tick;
        }
        let now = start.elapsed().as_secs_f64();
        // The tap's input is frame k's bed slice (pre-mix), pushed before the turn renders so
        // a latched modulator lands on this frame. It never reads the post-mix frame.
        if let (Some(pump), Some(bed)) = (tap.as_mut(), music.as_ref()) {
            let frames = pump
                .push(session, bed.frame(k, n), 2, args.quantise.quantise())
                .map_err(|err| Fail::failed(format!("cannot tap the music bed: {err}")))?;
            outcome.tap += frames.len() as u64;
        }
        let frame = match turn_frame(session, midi.as_mut(), now, args.quantise.quantise()) {
            Ok(frame) => frame,
            Err(err) => {
                failed = Some(Fail::failed(format!("cannot render frame {k}: {err}")));
                break;
            }
        };
        // The mixer: frame k takes bed samples k·n .. k·n+n and sums them into the shape
        // (shape·gs + music·gm) — the offline `--music` rule, so a live run and a render
        // of the same project at the same frame agree sample for sample. A stopped
        // transport still plays the music (the shape is the silence frame).
        let mut picture = match frame {
            Some(frame) => frame,
            None => {
                // Stopped (or a MIDI clock that has not locked): keep the stream fed.
                outcome.silent += 1;
                silence.clone()
            }
        };
        if let Some(bed) = &music {
            owb_dsp::mix::mix_into(&mut picture.xy, bed.frame(k, n), gains);
        }
        if let Err(err) = push_frame(&mut sink, &picture) {
            failed = Some(err);
            break;
        }
        if let Some(position) = session.position(now) {
            reporter.observe(out, k, position.beat, position.cue_index);
        }
        k += 1;
        // Pace to the frame grid: frame k is due at t0 + max(0, k - lead) . dt.
        let due = due_frames(k, lead_frames) as f64 * dt;
        if due > 0.0 {
            let target = start + Duration::from_secs_f64(due);
            let now = Instant::now();
            if target > now {
                std::thread::sleep(target - now);
            }
        }
        if sink.stream_errors() > 0 {
            break;
        }
    }

    // Let the device finish what is queued, then report (the `owb play` teardown).
    // The queue may hold the lead (or the whole ring with a large `--lead-ms`),
    // so the wait is sized from what is still queued. The stream is finished:
    // silence from here on is the drain tail, not an xrun (issue #49).
    sink.begin_drain();
    let queued_secs = sink.queued_samples() as f64 / (2.0 * f64::from(sink.sample_rate()));
    let drain_deadline = Instant::now() + Duration::from_secs_f64(queued_secs + 0.5);
    while sink.queued_samples() > 0 && Instant::now() < drain_deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    let errors = sink.stream_errors();
    let last_error = sink.last_error();
    let played = sink.samples_played();
    let underruns = sink.underruns();
    let callbacks = sink.callbacks();
    sink.close();

    outcome.frames = k;
    outcome.seconds = k as f64 * dt;
    outcome.bars = reporter.bars;
    outcome.cue_changes = reporter.cue_changes;
    outcome.tap_fires = audio_fires(session);
    let _ = writeln!(
        out,
        "owb project play: device {device_label}: {played} samples played in {callbacks} \
         callbacks, {} silence samples (startup {}, drain {}, xrun {})",
        underruns.total(),
        underruns.startup,
        underruns.drain,
        underruns.xrun
    );
    let _ = writeln!(out, "{}", outcome.line());
    if let Some(fail) = failed {
        return Err(fail);
    }
    if errors > 0 {
        return Err(Fail::failed(format!(
            "the stream reported {errors} error(s); last: {last_error:?}"
        )));
    }
    Ok(outcome)
}

/// Parse and run one command line, writing stdout text to `out`.
///
/// Returns the exit code and, for a run that reached the end, what it did (`None` for
/// `--list-devices` / `--list-ports`, which have nothing to report).
fn run_with_writer(args: &[String], out: &mut dyn fmt::Write) -> (ExitCode, Option<Outcome>) {
    let args = match parse_args(args) {
        Ok(args) => args,
        Err(fail) => {
            eprintln!("owb project play: {}", fail.msg);
            if fail.code == 2 {
                eprintln!("{}", usage());
            }
            return (ExitCode::from(fail.code), None);
        }
    };
    if args.list_devices {
        list_devices();
        return (ExitCode::SUCCESS, None);
    }
    if args.list_ports {
        list_ports();
        return (ExitCode::SUCCESS, None);
    }
    let Some(input) = args.input.clone() else {
        // `parse_args` refuses this combination; keep the branch total.
        eprintln!("owb project play: missing <file.owb>");
        eprintln!("{}", usage());
        return (ExitCode::from(2), None);
    };
    match run_project(&args, &input, out) {
        Ok(outcome) => (ExitCode::SUCCESS, Some(outcome)),
        Err(fail) => {
            eprintln!("owb project play: {}", fail.msg);
            if fail.code == 2 {
                eprintln!("{}", usage());
            }
            (ExitCode::from(fail.code), None)
        }
    }
}

pub fn run(args: &[String]) -> ExitCode {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    let mut out = String::new();
    let (code, _) = run_with_writer(args, &mut out);
    print!("{out}");
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_graph::{Graph, Node};
    use owb_project::{
        to_project_json, AudioBand, AudioKind, AudioTrigger, Cue, Oscillation, Project, TapFeature,
        TapModulator, Transition, Trigger, TriggerAction, TriggerOn,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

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
                base: format!("owb-cli-live-{}-{seq}-{tag}", std::process::id()),
                paths: Vec::new(),
            }
        }

        /// A scratch file with `ext` holding `body`.
        fn file(&mut self, ext: &str, body: &str) -> PathBuf {
            let mut path = std::env::temp_dir();
            path.push(format!("{}-{}.{ext}", self.base, self.paths.len()));
            std::fs::write(&path, body)
                .unwrap_or_else(|err| panic!("cannot write {}: {err}", path.display()));
            self.paths.push(path.clone());
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            for path in &self.paths {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// `run_with_writer` takes `&[String]`; keep the call sites readable.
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

    /// Two oscillations (A then B), two 4-beat cues, 120 bpm, n = 1600, cut, no loop.
    fn project(name: &str) -> Project {
        let mut p = Project::new(name);
        p.bpm = BPM;
        p.meter = [4, 4];
        p.oscillations = vec![
            Oscillation::new("a", graph("A", N)),
            Oscillation::new("b", graph("B", N)),
        ];
        p.cues = vec![
            Cue {
                oscillation: "a".into(),
                scene: None,
                length_beats: 4.0,
                transition: Transition::cut(),
            },
            Cue {
                oscillation: "b".into(),
                scene: None,
                length_beats: 4.0,
                transition: Transition::cut(),
            },
        ];
        p
    }

    /// Write `p` as a `.owb` in the scratch dir and return its path.
    fn write_project(scratch: &mut Scratch, p: &Project) -> PathBuf {
        let json = to_project_json(p).expect("the fixture project serialises");
        scratch.file("owb", &json)
    }

    /// Run one command line, capturing stdout; `None` when the run refused to start.
    fn run_capture(argv: &[String]) -> (ExitCode, String, Option<Outcome>) {
        let mut text = String::new();
        let (code, outcome) = run_with_writer(argv, &mut text);
        (code, text, outcome)
    }

    /// Run one command line that must succeed, and return its output and its report.
    fn run_ok(argv: &[String]) -> (String, Outcome) {
        let (code, text, outcome) = run_capture(argv);
        assert_exit(code, 0);
        let outcome = outcome.expect("a completed run reports what it did");
        (text, outcome)
    }

    // ---- the dry run: beat mapping, bars, cue changes ------------------------------

    #[test]
    fn live_dry_frames_40_produces_40_frames_and_one_bar_line() {
        let mut scratch = Scratch::new("dry40");
        let input = write_project(&mut scratch, &project("tiny"));
        let i = input.to_str().unwrap().to_string();

        let (text, outcome) = run_ok(&args(&[&i, "--dry", "--frames", "40"]));

        assert_eq!(outcome.name, "tiny");
        assert_eq!(outcome.cues, 2);
        assert_eq!(outcome.total_beats, 8.0);
        assert_eq!(outcome.bpm, 120.0, "the project's own tempo");
        assert_eq!(outcome.n, 1600, "n comes from the project's scan node");
        assert_eq!(outcome.fs, 96_000.0);
        assert_eq!(outcome.frames, 40, "the summary reports 40 frames");
        assert_eq!(
            outcome.silent, 0,
            "a running transport has a frame every time"
        );
        assert_eq!(
            outcome.bars, 1,
            "40 frames is 1.333 beats: only the opening bar"
        );
        assert_eq!(outcome.cue_changes, 0);
        assert_eq!(outcome.seconds, 40.0 * 1600.0 / 96_000.0);
        assert!(outcome.dry);
        assert_eq!(outcome.device, None, "--dry opens no device");

        // Frame 0 is rendered at its centre, (0 + 0.5)·beats_per_frame = 1/60 beat = 0.017;
        // the cue starts at the grid boundary 0.000.
        assert!(
            text.contains("bar 0  frame 0  beat 0.017"),
            "the run opens on bar 0 at frame 0's centre: {text}"
        );
        assert!(
            text.contains("cue 0 (a)  frame 0  beat 0.017  (cue starts at beat 0.000)"),
            "the setlist opens on cue 0 (A) at frame 0's centre, cue starts at 0.000: {text}"
        );
        assert!(
            text.contains("dry run: 40 frames"),
            "the summary line reports the frames: {text}"
        );
        assert!(
            text.lines().count() >= 3,
            "header, one bar line and the summary: {text}"
        );
    }

    #[test]
    fn live_dry_reports_bar_lines_and_the_cue_change_at_their_frames() {
        let mut scratch = Scratch::new("bars");
        let input = write_project(&mut scratch, &project("tiny"));
        let i = input.to_str().unwrap().to_string();

        // 250 frames × 1/30 beat: frame k's centre is (k + 0.5)/30, so bars at beats 0, 4 and
        // 8 are frames 0, 120 and 240, and the setlist cuts from A to B at beat 4.
        let (text, outcome) = run_ok(&args(&[&i, "--dry", "--frames", "250"]));

        assert_eq!(outcome.frames, 250);
        assert_eq!(outcome.bars, 3, "beats 0, 4 and 8: {text}");
        assert_eq!(outcome.cue_changes, 1, "A -> B once: {text}");
        assert!(
            text.contains("bar 1  frame 120  beat 4.017"),
            "bar 1 must land on frame 120 (centre 120.5/30): {text}"
        );
        assert!(
            text.contains("bar 2  frame 240  beat 8.017"),
            "bar 2 must land on frame 240 (centre 240.5/30): {text}"
        );
        // A frame is rendered at the centre of its span, (k + 0.5)·beats_per_frame, so the
        // cut to cue 1 lands on the first frame whose centre *reaches* 4.0 — frame 120 at
        // beat 4.017. The cue line names the grid boundary (4.000) itself.
        assert!(
            text.contains("cue 1 (b)  frame 120  beat 4.017  (cue starts at beat 4.000)"),
            "the cut to B must land on the first frame whose centre reaches beat 4: {text}"
        );
        assert!(
            text.contains("3 bar lines, 1 cue change"),
            "the summary counts both: {text}"
        );
    }

    /// The dry run renders frame k at its centre: `(k + 0.5)·beats_per_frame`, the grid
    /// `owb project render` and `owb project play --music` use (docs/mix.md). Pinned at the `Session`
    /// level too: a fresh internal transport reads beat 0, half a frame step reads half a
    /// frame of beats.
    #[test]
    fn dry_frame_k_is_rendered_at_the_frame_centre() {
        let mut scratch = Scratch::new("centre");
        let input = write_project(&mut scratch, &project("tiny"));
        let i = input.to_str().unwrap().to_string();
        let dt = 1600.0 / 96_000.0;
        let bpf = dt * (BPM / 60.0);

        let mut session =
            Session::new(project("tiny"), ClockSource::Internal).expect("the session builds");
        session.transport_start(0.0);
        assert_eq!(
            session.beat_now(0.0),
            Some(0.0),
            "a fresh internal transport is at beat 0"
        );
        session.advance_internal(dt * 0.5);
        let centre = session.beat_now(0.0).expect("the transport is playing");
        assert!(
            (centre - 0.5 * bpf).abs() < 1e-12,
            "half a frame step is half a frame of beats: {centre} != {}",
            0.5 * bpf
        );

        let (text, outcome) = run_ok(&args(&[&i, "--dry", "--frames", "1"]));
        assert_eq!(outcome.frames, 1);
        assert!(
            text.contains("bar 0  frame 0  beat 0.017"),
            "frame 0's centre is (0.5)/30 beat and the line prints it: {text}"
        );
    }

    #[test]
    fn live_dry_run_is_deterministic() {
        let mut scratch = Scratch::new("determinism");
        let input = write_project(&mut scratch, &project("tiny"));
        let i = input.to_str().unwrap().to_string();
        let argv = args(&[&i, "--dry", "--frames", "250"]);

        let (first, first_outcome) = run_ok(&argv);
        let (second, second_outcome) = run_ok(&argv);
        assert_eq!(
            first, second,
            "the same command line must print the same bytes"
        );
        assert_eq!(first_outcome, second_outcome);

        // ...and a re-run of the whole command (parse included) agrees too.
        let (code, text, _) = run_capture(&argv);
        assert_exit(code, 0);
        assert_eq!(text, first);
    }

    #[test]
    fn live_dry_bpm_override_re_times_the_set() {
        let mut scratch = Scratch::new("bpm");
        let input = write_project(&mut scratch, &project("tiny"));
        let i = input.to_str().unwrap().to_string();

        // At 60 bpm one frame is 1/60 beat, so 130 frames is 2.16 beats: still cue 0.
        let (_, slow) = run_ok(&args(&[&i, "--dry", "--frames", "130", "--bpm", "60"]));
        assert_eq!(slow.bpm, 60.0);
        assert_eq!(
            slow.cue_changes, 0,
            "--bpm 60 must reach the session's tempo"
        );
        assert_eq!(slow.bars, 1);

        // The project's own 120 bpm reaches the cue change inside the same bound.
        let (_, fast) = run_ok(&args(&[&i, "--dry", "--frames", "130"]));
        assert_eq!(fast.bpm, 120.0);
        assert_eq!(fast.cue_changes, 1);
        assert_eq!(fast.bars, 2);
    }

    // ---- bounds -------------------------------------------------------------------

    #[test]
    fn live_dry_seconds_bound_converts_to_frames() {
        let mut scratch = Scratch::new("seconds");
        let input = write_project(&mut scratch, &project("tiny"));
        let i = input.to_str().unwrap().to_string();
        let dt = 1600.0 / 96_000.0;

        for (seconds, want) in [("2", 120u64), ("0.5", 30), ("0.001", 1)] {
            let (text, outcome) = run_ok(&args(&[&i, "--dry", "--seconds", seconds]));
            let expected = (seconds.parse::<f64>().unwrap() / dt).round().max(1.0) as u64;
            assert_eq!(
                outcome.frames, expected,
                "--seconds {seconds} must convert to {expected} frames of {dt} s"
            );
            assert_eq!(outcome.frames, want, "--seconds {seconds}");
            assert!(text.contains(&format!("{want} frame")));
        }

        // The two bounds are exclusive.
        let (code, _, _) = run_capture(&args(&[&i, "--dry", "--seconds", "1", "--frames", "1"]));
        assert_exit(code, 2);
    }

    #[test]
    fn live_dry_without_a_bound_plays_one_pass_of_the_set() {
        let mut scratch = Scratch::new("one-pass");
        let input = write_project(&mut scratch, &project("tiny"));
        let i = input.to_str().unwrap().to_string();

        // 8 beats / (1/30 beat per frame) = 240 frames, the same count `project render`
        // produces for this set. Frames 0..239 cover 7.97 beats, so bars 0 and 4 are the
        // only bar lines and the cut to B still happens.
        let (_, outcome) = run_ok(&args(&[&i, "--dry"]));
        assert_eq!(outcome.frames, 240);
        assert_eq!(outcome.bars, 2);
        assert_eq!(outcome.cue_changes, 1);
    }

    #[test]
    fn live_dry_frame_bounds_are_usage_errors() {
        let mut scratch = Scratch::new("bounds");
        let input = write_project(&mut scratch, &project("tiny"));
        let i = input.to_str().unwrap().to_string();

        for (what, argv) in [
            ("--frames 0", args(&[&i, "--dry", "--frames", "0"])),
            ("--frames -1", args(&[&i, "--dry", "--frames", "-1"])),
            ("--frames huge", args(&[&i, "--dry", "--frames", "200001"])),
            ("--seconds 0", args(&[&i, "--dry", "--seconds", "0"])),
            ("--seconds -2", args(&[&i, "--dry", "--seconds", "-2"])),
            ("--seconds NaN", args(&[&i, "--dry", "--seconds", "NaN"])),
        ] {
            let (code, text, _) = run_capture(&argv);
            assert_exit(code, 2);
            assert!(
                text.is_empty(),
                "{what} must print nothing on stdout: {text:?}"
            );
        }
    }

    #[test]
    fn issue_63_dry_run_refuses_a_pass_past_the_frame_limit() {
        // A set whose one pass is 30 000 120 frames (1 000 004 beats at 1/30 beat per frame).
        // `project play --dry` clamped that at MAX_FRAMES and played a truncated pass with no
        // message, while `project render` refused the same project with "would render ...
        // frames (limit 200000)". Both now refuse, with the same ceiling.
        let mut scratch = Scratch::new("issue63");
        let mut p = project("huge");
        p.cues[1].length_beats = 1_000_000.0;
        let input = write_project(&mut scratch, &p);
        let i = input.to_str().unwrap().to_string();

        let parsed = parse_args(&args(&[&i, "--dry"])).expect("the command line parses");
        let mut text = String::new();
        let fail = run_project(&parsed, &input, &mut text).expect_err("a 30M-frame pass is out");
        assert_eq!(fail.code, 2, "the refusal is a usage error: {fail:?}");
        assert!(
            fail.msg.contains("30000120 frames"),
            "the message quotes the pass: {}",
            fail.msg
        );
        assert!(
            fail.msg.contains("(limit 200000)"),
            "the ceiling is the one `project render` names: {}",
            fail.msg
        );
        assert!(
            text.is_empty(),
            "a refused run must not leave a header on stdout: {text:?}"
        );

        // The CLI exits 2 like `project render` does, and prints nothing.
        let (code, text, outcome) = run_capture(&args(&[&i, "--dry"]));
        assert_exit(code, 2);
        assert!(text.is_empty(), "stdout: {text:?}");
        assert_eq!(outcome, None, "no run to report");

        // The refusal is about the *unbounded* pass: an explicit bound still plays.
        let (_, outcome) = run_ok(&args(&[&i, "--dry", "--frames", "8"]));
        assert_eq!(outcome.frames, 8);
    }

    // ---- listings, MIDI errors and the live path -----------------------------------

    #[test]
    fn live_list_ports_and_devices_exit_0_without_hardware() {
        // This container has neither a sound card nor a MIDI port; both listings must
        // report that and exit 0 (a listing is a successful query, not a failure).
        for flag in ["--list-ports", "--list-devices"] {
            let (code, _, outcome) = run_capture(&args(&[flag]));
            assert_exit(code, 0);
            assert_eq!(outcome, None, "{flag} has no run to report");
        }
        // ...and they need no project file.
        let (code, _, _) = run_capture(&args(&["--list-ports"]));
        assert_exit(code, 0);
    }

    #[test]
    fn live_midi_port_missing_is_exit_1_with_the_port_list() {
        let mut scratch = Scratch::new("midi-missing");
        let input = write_project(&mut scratch, &project("tiny"));
        let i = input.to_str().unwrap().to_string();

        let (code, text, outcome) = run_capture(&args(&[
            &i,
            "--clock",
            "midi",
            "--midi-port",
            "owb-no-such-controller",
        ]));
        assert_exit(code, 1);
        assert!(outcome.is_none(), "a refused run reports nothing");
        assert!(text.is_empty(), "the error goes to stderr: {text:?}");
    }

    #[test]
    fn live_midi_port_missing_error_names_the_ports() {
        // The same case, checked through the message the user sees: `MidiClock::open` is the
        // only path that builds it, and it must mention ports and `--list-ports`.
        let err = match MidiClock::open(Some("owb-no-such-controller")) {
            Ok(_) => panic!("no port on this host carries that name"),
            Err(err) => err,
        };
        assert_eq!(err.code, 1);
        assert!(
            err.msg.to_ascii_lowercase().contains("port"),
            "the message must mention ports: {}",
            err.msg
        );
        assert!(
            err.msg.contains("--list-ports"),
            "the message must name the listing flag: {}",
            err.msg
        );
        assert!(
            err.msg.contains("available MIDI input ports"),
            "the message must list the ports it could see: {}",
            err.msg
        );
    }

    /// 120 bpm at 24 ppqn: one clock tick every 1/48 s.
    const TICK_120: f64 = 1.0 / 48.0;

    /// Run `turns` turns of the live loop on a scripted input, starting at turn `from`, with
    /// one byte per turn at the 120 bpm tick schedule. Returns the next turn index.
    fn run_turns(
        session: &mut Session,
        midi: &mut MidiClock,
        from: u32,
        turns: u32,
    ) -> Result<u32, String> {
        let mut turn = from;
        for _ in 0..turns {
            let now = f64::from(turn) * TICK_120;
            turn_frame(session, Some(midi), now, Quantise::Now)?;
            turn += 1;
        }
        Ok(turn)
    }

    #[test]
    fn live_midi_script_locks_after_24_ticks() {
        // The brief's case: `Start` then 30 clocks on a steady 120 bpm schedule, one byte per
        // turn. Silence until the follower's 24-tick gate, a real frame after it, and a beat
        // that counts the ticks at 24 per beat.
        let mut session =
            Session::new(project("tiny"), ClockSource::Midi).expect("the fixture validates");
        let mut bytes = vec![0xFAu8];
        bytes.extend_from_slice(&[0xF8; 30]);
        let mut midi = MidiClock::scripted(&bytes, 1);

        // Turn 0: `Start` reaches the follower; nothing has ticked yet, so the frame is silence.
        assert!(
            turn_frame(&mut session, Some(&mut midi), 0.0, Quantise::Now)
                .expect("the start turn renders")
                .is_none(),
            "Start alone must not produce a frame"
        );
        assert!(session.is_playing(0.0), "Start starts the transport");

        // Turns 1..=23: 23 ticks is short of the gate, so every frame is silence.
        for tick in 1..24u32 {
            let now = f64::from(tick) * TICK_120;
            assert!(
                turn_frame(&mut session, Some(&mut midi), now, Quantise::Now)
                    .expect("a turn renders")
                    .is_none(),
                "tick {tick}: the transport must stay silent before the 24-tick gate"
            );
            assert!(
                session.beat_now(now).is_none(),
                "tick {tick}: a clock short of the gate has no beat"
            );
        }

        // Turn 24: the gate opens. 24 ticks are exactly one beat, and the frame is real.
        let now = 24.0 * TICK_120;
        let frame = turn_frame(&mut session, Some(&mut midi), now, Quantise::Now)
            .expect("a turn renders")
            .expect("a locked clock renders a frame");
        assert_eq!(frame.n, 1600, "one frame is the project's n samples");
        assert_eq!(frame.xy.len(), 3200, "interleaved X/Y: 2 n samples");
        let beat = session.beat_now(now).expect("24 ticks lock the clock");
        assert!(
            (beat - 1.0).abs() < 1e-12,
            "24 ticks are one beat, got {beat}"
        );

        // ...and it keeps counting: 30 ticks is 1.25 beats.
        for tick in 25..=30u32 {
            let now = f64::from(tick) * TICK_120;
            assert!(
                turn_frame(&mut session, Some(&mut midi), now, Quantise::Now)
                    .expect("a turn renders")
                    .is_some(),
                "tick {tick}: a locked clock renders every turn"
            );
        }
        let beat = session.beat_now(30.0 * TICK_120).expect("still locked");
        assert!(
            (beat - 1.25).abs() < 1e-9,
            "30 ticks are 1.25 beats, got {beat}"
        );
    }

    #[test]
    fn live_midi_script_goto_triggers_reach_the_session() {
        // A port's presses travel with its clock: every message goes to `Session::on_midi`, so
        // a `goto` trigger on note 60 (by index) and on CC 21 (by name) name their cues, and an
        // unbound press changes nothing.
        use owb_project::{CueRef, Trigger, TriggerAction, TriggerOn};

        let mut p = project("tiny");
        p.triggers = vec![
            Trigger::new(TriggerOn::Note(60), TriggerAction::Goto(CueRef::Index(1))),
            Trigger::new(
                TriggerOn::Cc(21),
                TriggerAction::Goto(CueRef::Name("a".into())),
            ),
            Trigger::new(TriggerOn::Note(61), TriggerAction::Next),
        ];
        let mut session = Session::new(p, ClockSource::Midi).expect("the fixture validates");

        // Start, 24 clocks to lock, then: note 60 (goto cue 1 = "b"), CC 21 (goto cue 0 = "a"),
        // note 99 (unbound). One byte per turn.
        let mut bytes = vec![0xFAu8];
        bytes.extend_from_slice(&[0xF8; 24]);
        bytes.extend_from_slice(&[0x90, 60, 100]);
        bytes.extend_from_slice(&[0xB0, 21, 127]);
        bytes.extend_from_slice(&[0x90, 99, 100]);
        let mut midi = MidiClock::scripted(&bytes, 1);

        // Turns 0..=24: Start and the 24 ticks. The clock now plays cue 0.
        let mut turn = run_turns(&mut session, &mut midi, 0, 25).expect("a turn renders");
        let now = f64::from(turn) * TICK_120;
        assert_eq!(
            session.position(now).expect("locked and playing").cue_index,
            0,
            "the setlist opens on cue 0"
        );

        // Turns 25..=27 complete the note-on: `goto` cue 1 at beat 4.
        turn = run_turns(&mut session, &mut midi, turn, 3).expect("a turn renders");
        let now = f64::from(turn) * TICK_120;
        assert_eq!(
            session.position(now).expect("locked and playing").cue_index,
            1,
            "note 60 -> goto cue 1 -> cue \"b\""
        );

        // Turns 28..=30 complete the control change: back to cue "a" by name.
        turn = run_turns(&mut session, &mut midi, turn, 3).expect("a turn renders");
        let now = f64::from(turn) * TICK_120;
        assert_eq!(
            session.position(now).expect("locked and playing").cue_index,
            0,
            "cc 21 -> goto cue \"a\""
        );

        // Turns 31..=33 complete the unbound note: it must not move the playhead.
        turn = run_turns(&mut session, &mut midi, turn, 3).expect("a turn renders");
        let now = f64::from(turn) * TICK_120;
        assert_eq!(
            session.position(now).expect("locked and playing").cue_index,
            0,
            "an unbound note stays inert"
        );
        assert_eq!(turn, bytes.len() as u32, "the whole script was fed");
    }

    #[test]
    fn live_mode_without_a_device_is_exit_1_and_suggests_dry() {
        let mut scratch = Scratch::new("no-device");
        let input = write_project(&mut scratch, &project("tiny"));
        let i = input.to_str().unwrap().to_string();

        // A device id no host can have: the sink refuses before opening anything, so this
        // is the "no audio device" path on a machine with a sound card too.
        let (code, text, _) = run_capture(&args(&[
            &i,
            "--device",
            "owb-no-such-device-xyz",
            "--frames",
            "1",
        ]));
        assert_exit(code, 1);
        assert!(text.is_empty(), "the error goes to stderr: {text:?}");
    }

    #[test]
    fn live_no_device_error_suggests_dry() {
        // Same failure, inspected as a message: it must name the fix.
        let mut scratch = Scratch::new("no-device-msg");
        let input = write_project(&mut scratch, &project("tiny"));
        let args = parse_args(&args(&[
            input.to_str().unwrap(),
            "--device",
            "owb-no-such-device-xyz",
            "--frames",
            "1",
        ]))
        .expect("valid args");
        let mut text = String::new();
        let err = run_project(&args, &input, &mut text).expect_err("no such device");
        assert_eq!(err.code, 1, "{err:?}");
        assert!(
            err.msg.contains("--dry"),
            "the error must suggest --dry: {}",
            err.msg
        );
    }

    // ---- usage errors and bad projects --------------------------------------------

    #[test]
    fn live_usage_errors_exit_2() {
        let mut scratch = Scratch::new("usage");
        let input = write_project(&mut scratch, &project("tiny"));
        let i = input.to_str().unwrap().to_string();

        let cases: [(&str, Vec<String>); 14] = [
            ("no file", args(&["--dry"])),
            ("unknown option", args(&[&i, "--dry", "--bogus"])),
            ("extra positional", args(&[&i, "--dry", "stray.owb"])),
            ("bad --clock", args(&[&i, "--dry", "--clock", "sun"])),
            ("bad --quantise", args(&[&i, "--dry", "--quantise", "soon"])),
            ("--quantise dangling", args(&[&i, "--dry", "--quantise"])),
            ("--clock dangling", args(&[&i, "--clock"])),
            ("--seconds dangling", args(&[&i, "--seconds"])),
            ("--frames dangling", args(&[&i, "--frames"])),
            ("--device empty", args(&[&i, "--device", ""])),
            ("--midi-port without midi", args(&[&i, "--midi-port", "x"])),
            (
                "--bpm with midi",
                args(&[&i, "--clock", "midi", "--bpm", "120"]),
            ),
            ("--dry with midi", args(&[&i, "--dry", "--clock", "midi"])),
            ("--bpm out of range", args(&[&i, "--dry", "--bpm", "600"])),
        ];
        for (what, argv) in cases {
            let (code, text, outcome) = run_capture(&argv);
            assert_exit(code, 2);
            assert!(outcome.is_none(), "{what}: no run");
            assert!(text.is_empty(), "{what} must not print to stdout: {text:?}");
        }
    }

    #[test]
    fn live_usage_errors_reach_the_dispatch_too() {
        // `owb project play` with no file is the command's own exit-2 usage error.
        let (code, text, _) = run_capture(&[]);
        assert_exit(code, 2);
        assert!(text.is_empty());
    }

    #[test]
    fn live_bad_project_files_are_exit_1() {
        let mut scratch = Scratch::new("bad-project");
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

        let cases: [(&str, PathBuf); 3] = [
            (
                "truncated json",
                scratch.file("owb", "{\"format\": \"owb.project/1\""),
            ),
            ("no cues", scratch.file("owb", no_cues)),
            (
                "missing file",
                PathBuf::from(format!("{}-absent.owb", std::process::id())),
            ),
        ];
        for (what, input) in cases {
            let argv = args(&[input.to_str().unwrap(), "--dry", "--frames", "1"]);
            let (code, text, outcome) = run_capture(&argv);
            assert_exit(code, 1);
            assert!(outcome.is_none(), "{what}: no run");
            assert!(text.is_empty(), "{what} must not print to stdout: {text:?}");
        }
    }

    // ---- help ---------------------------------------------------------------------

    #[test]
    fn live_help_names_every_flag() {
        let text = usage();
        assert!(
            text.contains("usage: owb project play <file.owb>"),
            "usage names the command: {text}"
        );
        for flag in [
            "--clock",
            "--midi-port",
            "--device",
            "--seconds",
            "--frames",
            "--bpm",
            "--lead-ms",
            "--music",
            "--mix-shape",
            "--mix-music",
            "--quantise",
            "--list-devices",
            "--list-ports",
            "--dry",
        ] {
            assert!(text.contains(flag), "usage must mention {flag}");
        }
        assert_exit(run(&["--help".to_string()]), 0);
        assert_exit(run(&["-h".to_string()]), 0);
    }

    #[test]
    fn live_lead_keeps_the_frame_grid() {
        // 100 ms default at 60 fps = 6 frames of lead.
        let dt = 1.0 / 60.0;
        let lead = lead_frames_for(100.0, dt);
        assert_eq!(lead, 6);
        assert_eq!(lead_frames_for(0.0, dt), 0);
        assert_eq!(lead_frames_for(f64::NAN, dt), 0);
        // first `lead` frames due at t0, then one per dt
        for k in 0..12u64 {
            assert_eq!(due_frames(k, lead), k.saturating_sub(lead), "k = {k}");
        }
        // With the nominal measured step (= dt), every frame keeps its grid
        // beat k*dt — prefilled frames included: the lead changes when a frame
        // is produced, never its beat.
        let mut clock = 0.0;
        for k in 0..120u64 {
            clock += internal_step(k, lead, dt, dt, MAX_CLOCK_STEP);
            assert!(
                (clock - k as f64 * dt).abs() < 1.0e-12,
                "frame {k}: clock {clock} != {}",
                k as f64 * dt
            );
        }
        // Without a lead the clock is the measured wall time from frame 0 on.
        assert_eq!(internal_step(0, 0, 0.02, dt, MAX_CLOCK_STEP), 0.0);
        assert_eq!(internal_step(1, 0, 0.02, dt, MAX_CLOCK_STEP), 0.02);
        // A stalled turn is capped, as before.
        assert_eq!(
            internal_step(lead + 1, lead, 0.5, dt, MAX_CLOCK_STEP),
            MAX_CLOCK_STEP
        );
    }

    #[test]
    fn live_lead_ms_parses_and_is_refused_under_a_midi_clock() {
        let a = parse_args(&args(&["x.owb", "--lead-ms", "50"])).expect("lead 50");
        assert_eq!(a.lead_ms, Some(50.0));
        let d = parse_args(&args(&["x.owb"])).expect("default: no explicit lead");
        assert_eq!(d.lead_ms, None);
        assert_eq!(
            parse_args(&args(&["x.owb", "--lead-ms", "0"]))
                .expect("0 turns the lead off")
                .lead_ms,
            Some(0.0)
        );
        for bad in ["-1", "6000", "not-a-number"] {
            assert_eq!(
                parse_args(&args(&["x.owb", "--lead-ms", bad]))
                    .unwrap_err()
                    .code,
                2,
                "--lead-ms {bad} is a usage error"
            );
        }
        // A MIDI clock is the beat itself: there is nothing to lead.
        assert_eq!(
            parse_args(&args(&["x.owb", "--clock", "midi", "--lead-ms", "50"]))
                .unwrap_err()
                .code,
            2
        );
    }

    #[test]
    fn live_music_flags_parse_and_are_validated() {
        let a = parse_args(&args(&[
            "x.owb",
            "--music",
            "bed.wav",
            "--mix-shape",
            "0.5,0.25",
            "--mix-music",
            "1",
        ]))
        .expect("music flags parse");
        assert_eq!(a.music.as_deref(), Some(Path::new("bed.wav")));
        assert_eq!(a.mix_shape, [0.5, 0.25]);
        assert_eq!(
            a.mix_music,
            Some([1.0, 1.0]),
            "one value sets both channels"
        );
        let d = parse_args(&args(&["x.owb"])).expect("defaults");
        assert!(d.music.is_none(), "no bed by default");
        assert_eq!(d.mix_shape, [1.0, 1.0]);
        assert!(d.mix_music.is_none());
        for bad in [
            vec!["x.owb", "--mix-music", "1"],
            vec!["x.owb", "--music", "b.wav", "--mix-shape", "9"],
            vec!["x.owb", "--music", "b.wav", "--mix-shape", "1,2,3"],
            vec!["x.owb", "--music", ""],
        ] {
            assert_eq!(
                parse_args(&args(&bad)).unwrap_err().code,
                2,
                "{bad:?} is a usage error"
            );
        }
    }

    /// A 24-bit stereo WAV at 96 kHz: both channels `(i % 97) / 128 - 0.5`.
    fn write_bed(path: &Path, pairs: usize) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 96_000,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).expect("create the bed");
        let scale = 8_388_608.0f32;
        for i in 0..pairs {
            let s = ((i % 97) as f32) / 128.0 - 0.5;
            w.write_sample((s * scale).round() as i32).unwrap();
            w.write_sample((s * scale).round() as i32).unwrap();
        }
        w.finalize().expect("finalise the bed");
    }

    /// A 96 kHz stereo 24-bit bed with one 2 kHz click burst at `pairs[0]`: the click is
    /// 1440 samples at 96 kHz (15 ms) with a 4 ms decay, shorter than one 1600-sample video
    /// frame at 60 fps, so it onsets on its own frame.
    fn write_click_bed(path: &Path, pairs: usize) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 96_000,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).expect("create the bed");
        let scale = 8_388_608.0f64;
        let at = 4_000usize;
        for i in 0..pairs {
            let mut s = 0.0f64;
            if i >= at && i < at + 1_440 {
                let t = (i - at) as f64 / 96_000.0;
                s = 0.9 * (-t / 0.004).exp() * (2.0 * std::f64::consts::PI * 2_000.0 * t).sin();
            }
            let sample = (s * scale).round() as i32;
            w.write_sample(sample).unwrap();
            w.write_sample(sample).unwrap();
        }
        w.finalize().expect("finalise the bed");
    }

    #[test]
    fn live_dry_music_bed_drives_the_tap_modulators_and_audio_rows() {
        let mut scratch = Scratch::new("livetap");
        let mut p = project("tapbed");
        // `fit.margin` (0..=0.5) follows the high-band RMS; a band-scoped high onset row
        // jumps to the next cue. Both are driven by the music bed, pre-mix.
        p.tap_modulators = vec![TapModulator {
            target: "fit.margin".into(),
            feature: TapFeature::High,
            amount: 1.0,
            offset: 0.0,
        }];
        p.triggers = vec![Trigger::new(
            TriggerOn::Audio(AudioTrigger {
                kind: AudioKind::Onset,
                band: Some(AudioBand::High),
                threshold: 0.05,
            }),
            TriggerAction::Next,
        )];
        let input = write_project(&mut scratch, &p);
        let i = input.to_str().unwrap().to_string();
        let bed = scratch.file("music.wav", "");
        write_click_bed(&bed, 40 * 1_600);
        let m = bed.to_str().unwrap().to_string();

        let (text, outcome) = run_ok(&args(&[&i, "--dry", "--frames", "40", "--music", &m]));

        assert_eq!(outcome.tap, 40, "one tap frame per video frame");
        assert_eq!(
            outcome.tap_fires, 1,
            "the band-scoped high onset row fired from the tap stream: {text}"
        );
        assert!(
            text.contains("owb project play: audio tap on the music bed"),
            "the run reports the tap input: {text}"
        );
        assert!(
            text.contains(", tap 40 frames, 1 audio fire"),
            "the summary reports the tap stream: {text}"
        );

        // The same run without --music has no live music input: the tap is idle and the row
        // never fires.
        let (text, outcome) = run_ok(&args(&[&i, "--dry", "--frames", "40"]));
        assert_eq!(outcome.tap, 0);
        assert_eq!(outcome.tap_fires, 0);
        assert!(!text.contains("audio tap"), "{text}");
    }

    #[test]
    fn live_dry_with_a_music_bed_reports_it_and_a_missing_bed_is_exit_1() {
        let mut scratch = Scratch::new("livemusic");
        let input = write_project(&mut scratch, &project("tiny"));
        let i = input.to_str().unwrap().to_string();
        let bed = scratch.file("music.wav", "");
        write_bed(&bed, 5_000);
        let m = bed.to_str().unwrap().to_string();

        let (text, outcome) = run_ok(&args(&[
            &i,
            "--dry",
            "--frames",
            "4",
            "--music",
            &m,
            "--mix-shape",
            "0.5,0.5",
            "--mix-music",
            "0.25",
        ]));
        assert_eq!(outcome.frames, 4);
        assert!(
            text.contains("music ") && text.contains("music.wav"),
            "the run names the bed: {text}"
        );
        assert!(
            text.contains("shape 0.5,0.5 / music 0.25,0.25 gains"),
            "the run names the gains: {text}"
        );

        let (code, _, _) = run_capture(&args(&[
            &i,
            "--dry",
            "--frames",
            "2",
            "--music",
            "/nonexistent/owb-live-bed-missing.wav",
        ]));
        assert_exit(code, 1);
    }
}
