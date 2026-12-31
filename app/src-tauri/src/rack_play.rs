//! The Rack's audible play thread: one paced worker renders the Rack frame loop,
//! mixes channel B into it and feeds the configured audio output (`owb-rack-play`).
//!
//! The thread is the live twin of the offline Rack render (`owb_cli::api::render_rack`):
//! frame `k` is [`rack_graph`] built at `req.frame = k`, compiled, evaluated at
//! `FrameCtx::new(k, n, fs)`, mixed with [`mix_gains`] (channel A is the generator, channel
//! B a stereo WAV bed or a live input capture — `owb_audio::capture::CaptureSource`) through
//! a 5 ms [`RampedGains`] ramp, then written to the output sink — `CpalSink`, whose SPSC
//! ring paces the producer and whose stereo-linked resampler matches the device rate, or
//! `NullSink` in `dry` mode for host-free tests. The frame loop is `k = 0, 1, 2, …`
//! continuously: the Rack has no stop bar. The post-mix frame — the exact slice written to
//! the sink — is published on the one frame bus ([`owb_project::FrameBus`], issue #36):
//! the preview thread draws that block (latest-wins) instead of evaluating the graph a
//! second time, and it carries the gains echo and the frame's beat.
//!
//! # Snapshot, mute, status
//!
//! `rack_play_start` prepares the run (validates the request, loads the bed or opens the
//! capture stream, compiles the first frame) and opens the device before anything runs: a
//! refusal (bad bed, unknown or unavailable input, dead output device) is its `Err` and no
//! thread is left behind. A `source = stream` snapshot whose saved device id does not exist
//! on this host falls back to the default input and reports the D7 note in
//! `status.mix.deviceNote`.
//! `rack_play_update` swaps the request snapshot; the thread adopts it at the next frame
//! boundary (the graph recompiles when its JSON changes; a gain/fader/law change only
//! retargets the ramp). `rack_play_mute` is the live mute flag the loop reads each frame:
//! the gain target goes to zero through the same 5 ms ramp and the frame counter keeps
//! rising, so un-muting is instant. `RackMix.mute` on the start request seeds the flag (a
//! document saved muted starts muted).
//!
//! `rack_play_status` returns [`RackPlayStatus`]: `running`, `muted`, `dry`, `device`,
//! `fs`, `n`, `fps`, `requestedFs` (the rate the snapshot asked for; `fs` differs from
//! it after a device-rate fallback), `rateFallback` (true when the device runs a
//! fallback rate), `frame` (the last rendered absolute frame index), `frames` (frames
//! rendered since start), `bufferedMs` (device ring fill), `latencyMs` (estimated output
//! latency: ring fill + the device's own lead from `OutputCallbackInfo`), `dropouts`
//! (frames the sink refused), `underruns` (device underrun samples) with the same
//! samples split by cause in `underrunsStartup` / `underrunsDrain` / `underrunsXrun`
//! (issue #49; drain stays 0 for a run that never drains), `realtimeDenied` (the backend
//! refused the real-time promotion), `error` (a run that
//! ended by itself) and the `mix` echo (`source`, `gainA` / `gainB` in dB, `xfade`, `law`,
//! `file`, `device`, `bufferedMs`, `underruns`, `overruns`, `deviceRate`,
//! `deviceChannels`, `deviceNote`).
//!
//! # Rate negotiation: settle the device rate before the frame is built
//!
//! `rack_play_start` asks the output device what rate it will accept for the request's
//! `fs` ([`CpalSink::negotiate_rate`]) **before** the [`RackRunner`] builds a frame
//! (issue #39). A 96 kHz request on a 48 kHz device is retargeted to the device's rate
//! with the frame rate preserved — `N = round(fs_device / fps)`, the scan and any
//! rate-derived filter built at the real rate — and the sink opens at that exact rate:
//! the producer-side resampler is not in the live path, so the frame that reaches the
//! DAC is the frame the budget was computed for. `status.fs` / `n` / `fps` report the
//! stream's real geometry, `status.requestedFs` the requested rate and
//! `status.rateFallback` says the two differ. Every `rack_play_update` snapshot is
//! retargeted the same way, so a mid-run edit cannot move the stream back to a rate
//! the device would have to resample.
//!
//! # Latency: the ring is paced on its fill, not on a wall clock
//!
//! The live sink is sized from the frame ([`rack_ring_ms`], ~4 frames of capacity) and
//! the loop paces the producer on the ring **fill**: it waits until `queued + need`
//! fits under [`fill_target_slots`] (2 frames, or one device callback block when that is
//! larger) and lets the DAC's drain be the clock. A control change is adopted at the next
//! frame the producer renders, which sits at most the fill target ahead of the DAC —
//! `fill + device buffer` (tens of ms), not the ring capacity. The dry sink has no clock
//! and keeps the wall-clock grid.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::State;

use owb_audio::capture::CaptureSource;
use owb_audio::cpal_sink::{CpalSink, UnderrunCounts};
use owb_audio::device::{AudioSink, NullSink};
use owb_audio::music::MusicBed;
use owb_core::frame::Frame;
use owb_dsp::mix::{MixGains, RampedGains};
use owb_graph::{FrameCtx, Plan, Registry};
use owb_project::osc::MixSource;
use owb_project::rack::{frame_samples, mix_gains, rack_graph, RackRequest};
use owb_project::{modulated_value, validate_tap_modulators, FrameBlock, FrameBus, TapModulator};
use owb_react::{Tap, TapFrame, TapSettings};

use crate::CcRuntime;

/// Gain ramp length for a live gain/law/mute change, milliseconds (`RampedGains`).
const RAMP_MS: f64 = 5.0;
/// Ring fill the live loop keeps ahead of the DAC, in frames: the knob -> audible budget
/// (fill + device buffer + the frame's own quantization). Issue #35.
const RACK_FILL_FRAMES: f64 = 2.0;
/// Ring capacity in frames of the run: the fill target + the frame in flight + one frame
/// of slack. Capacity is a cap on a runaway producer, not the latency.
const RACK_RING_FRAMES: f64 = 4.0;
/// Ring capacity floor in frames: a device whose callback block is one 2048-frame ALSA
/// period still fits its block plus a frame.
const RACK_RING_MIN_FRAMES: f64 = 4096.0;
/// Longest `rack_play_start` waits for the thread to prepare the run and open the device.
const START_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest one frame write waits for ring room before the device is declared wedged.
const RING_WAIT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Wire types

/// `rack_play_start` options (camelCase from the webview; every field optional).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RackPlayOptions {
    /// cpal output device id or name; absent = the host's default output device.
    pub device: Option<String>,
    /// Render and discard every frame through a `NullSink` (no device, host-free tests).
    pub dry: bool,
    /// First absolute frame index of the run; absent = `0`.
    pub from_frame: Option<u64>,
}

/// The mixer state the running thread echoes in [`RackPlayStatus::mix`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RackPlayMix {
    /// Channel B source (`none` | `file` | `stream`).
    pub source: String,
    /// Channel A gain in dB (the resolved `mix.gain_a` registry value).
    pub gain_a: f64,
    /// Channel B gain in dB (the resolved `mix.gain_b` registry value).
    pub gain_b: f64,
    /// Crossfade position `0..=1` (the resolved `mix.xfade` registry value).
    pub xfade: f64,
    /// Crossfade law name (`linear` | `equal_power` | `smooth`).
    pub law: String,
    /// The stereo WAV bed path when `source = file`.
    pub file: Option<String>,
    /// The input device id when `source = stream` (the device the capture is open on).
    pub device: Option<String>,
    /// Buffer fill of the capture stream in ms (0 when no capture is open).
    pub buffered_ms: f64,
    /// Capture underruns (stereo frames zero-filled by the read side).
    pub underruns: u64,
    /// Capture overruns (stereo frames the callback dropped on a full ring).
    pub overruns: u64,
    /// The opened capture device's native sample rate, Hz (`source = stream`).
    pub device_rate: Option<u32>,
    /// The opened capture device's native channel count (`source = stream`).
    pub device_channels: Option<u16>,
    /// A note about the capture device (D7: `saved device not found — using default input`).
    pub device_note: Option<String>,
}

impl Default for RackPlayMix {
    fn default() -> Self {
        Self {
            source: MixSource::None.name().to_string(),
            gain_a: 0.0,
            gain_b: 0.0,
            xfade: 0.0,
            law: "smooth".to_string(),
            file: None,
            device: None,
            buffered_ms: 0.0,
            underruns: 0,
            overruns: 0,
            device_rate: None,
            device_channels: None,
            device_note: None,
        }
    }
}

/// The running Rack player as `rack_play_status` reports it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RackPlayStatus {
    /// The play thread is alive (a stopped run keeps its last snapshot).
    pub running: bool,
    /// The live mute flag (the `M` key's; seeded from `mix.mute` at start).
    pub muted: bool,
    /// The run renders through a null sink (no audio device).
    pub dry: bool,
    /// The opened device (`"name" (id)`), `None` in dry mode or before a run.
    pub device: Option<String>,
    /// Sample rate of the frame stream, Hz.
    pub fs: f64,
    /// Samples per frame of the run.
    pub n: u32,
    /// Frame rate of the loop (`fs / n`), frames per second.
    pub fps: f64,
    /// The rate the latest request asked for, Hz. Equals `fs` unless the output
    /// device took a fallback rate (issue #39): the stream is then built at the
    /// device's rate (`fs`) with the same frame rate.
    pub requested_fs: f64,
    /// `true` when the output device runs at a fallback rate: the frames are built at
    /// the device's real rate (`fs`, `N = fs_device / fps`, filters at the real rate)
    /// instead of the requested one — no producer-side resampling. The audio line and
    /// the status carry the note.
    pub rate_fallback: bool,
    /// The last rendered absolute frame index (the start frame before the first frame).
    pub frame: u64,
    /// Frames rendered since the run started.
    pub frames: u64,
    /// Device ring fill in milliseconds (`0` in dry mode).
    pub buffered_ms: f64,
    /// Estimated output latency in milliseconds: the ring fill plus the device's own
    /// lead (`OutputCallbackInfo` `playback - callback`; `0` when the backend reports
    /// no timestamp or before the first callback). `0` in dry mode.
    pub latency_ms: f64,
    /// Frames the output sink refused because the ring was full (`0` in dry mode).
    pub dropouts: u64,
    /// Device underrun samples since the run started (`0` in dry mode): all three
    /// causes summed. Split in `underruns_startup` / `underruns_drain` /
    /// `underruns_xrun` (issue #49).
    pub underruns: u64,
    /// Underrun samples the callback filled before the first frame was queued
    /// (device startup, issue #49).
    pub underruns_startup: u64,
    /// Underrun samples after the producer finished the stream (drain tail; `0`
    /// for a continuous live run, which never drains).
    pub underruns_drain: u64,
    /// Underrun samples while a primed producer was late: real xruns (issue #49).
    pub underruns_xrun: u64,
    /// The backend refused the real-time priority promotion (`RealtimeDenied`): the
    /// audio thread runs at normal priority. `false` in dry mode and on a backend
    /// that did not attempt promotion (not proof the thread is real-time).
    pub realtime_denied: bool,
    /// A run that ended by itself leaves its error here; a `rack_play_update` snapshot
    /// the runner refused (a bad bed path, an input device that cannot be opened) is
    /// reported here too while the last good request keeps playing. `None` while healthy.
    pub error: Option<String>,
    /// The mixer state in force for the run.
    pub mix: RackPlayMix,
}

impl Default for RackPlayStatus {
    fn default() -> Self {
        Self {
            running: false,
            muted: false,
            dry: false,
            device: None,
            fs: 0.0,
            n: 0,
            fps: 0.0,
            requested_fs: 0.0,
            rate_fallback: false,
            frame: 0,
            frames: 0,
            buffered_ms: 0.0,
            latency_ms: 0.0,
            dropouts: 0,
            underruns: 0,
            underruns_startup: 0,
            underruns_drain: 0,
            underruns_xrun: 0,
            realtime_denied: false,
            error: None,
            mix: RackPlayMix::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Pure helpers

/// Lock `mutex`, recovering from a poisoned lock instead of treating it as absent: a
/// panicked holder leaves a valid snapshot behind, and reporting a stopped run on a live
/// player (or silently dropping a `rack_play_update`) is worse than reading it.
fn lock_slot<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[inline]
fn finite(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

/// Mix channel B (`music`, interleaved L/R) into `xy` (interleaved X/Y) sample by sample
/// through the gain ramp. The arithmetic is [`owb_dsp::mix::mix_into`]'s, with the gains
/// taken from [`RampedGains::next`] per sample: once the ramp has settled the two are
/// bit-identical. A short `music` slice plays the shape alone from its end; non-finite
/// samples read as silence.
fn mix_ramped(xy: &mut [f32], music: &[f32], ramped: &mut RampedGains) {
    let pairs = xy.len() / 2;
    let mpairs = music.len() / 2;
    for i in 0..pairs {
        let gains = ramped.next().sanitised();
        let sx = finite(xy[2 * i]);
        let sy = finite(xy[2 * i + 1]);
        let (ml, mr) = if i < mpairs {
            (finite(music[2 * i]), finite(music[2 * i + 1]))
        } else {
            (0.0, 0.0)
        };
        xy[2 * i] = sx * gains.shape[0] + ml * gains.music[0];
        xy[2 * i + 1] = sy * gains.shape[1] + mr * gains.music[1];
    }
}

/// Open the capture for a `source = stream` snapshot, applying D7: a saved device id
/// that does not exist on this host falls back to the default input with a visible
/// note; every other refusal (no default input, device busy, unsupported config) is
/// the error.
fn open_capture(want: Option<&str>, fs: f64) -> Result<(CaptureSource, Option<String>), String> {
    match CaptureSource::open(want, fs) {
        Ok(capture) => Ok((capture, None)),
        Err(err) if want.is_some() && err.contains("not found") => {
            let capture = CaptureSource::open(None, fs)
                .map_err(|fallback| format!("{err}; the default input also failed: {fallback}"))?;
            Ok((
                capture,
                Some("saved device not found — using default input".to_string()),
            ))
        }
        Err(err) => Err(err),
    }
}

/// The mixer state a request carries, resolved through the registry specs: the `mix`
/// echo of [`RackPlayStatus`]. Gains are the dB registry values (the document's units).
/// `values` is the tick's registry map with the CC overrides applied.
fn mix_echo(request: &RackRequest, values: &BTreeMap<String, f64>) -> RackPlayMix {
    let mix = request.mix.as_ref();
    let source = mix.map_or(MixSource::None, |m| m.source);
    let table = owb_params::table::registry();
    let value = |id: &str, default: f64| -> f64 {
        let raw = values.get(id).copied().unwrap_or(default);
        match table.get(id) {
            Some(spec) => owb_params::resolve(spec, raw),
            None => raw,
        }
    };
    let gain_a = value("mix.gain_a", 0.0);
    let gain_b = value("mix.gain_b", 0.0);
    let xfade = value("mix.xfade", 0.0);
    let laws = owb_params::table::MIX_LAWS;
    let law_idx = value("mix.law", 2.0)
        .round()
        .clamp(0.0, (laws.len().saturating_sub(1)) as f64) as usize;
    let law = laws.get(law_idx).copied().unwrap_or("smooth").to_string();
    RackPlayMix {
        source: source.name().to_string(),
        gain_a,
        gain_b,
        xfade,
        law,
        file: mix
            .and_then(|m| m.path.clone())
            .filter(|path| !path.trim().is_empty()),
        device: mix.and_then(|m| m.device.clone()),
        ..RackPlayMix::default()
    }
}

/// One registry id's resolved value: the entry in `values`, or the spec default when
/// the key is absent, clamped through the spec (`owb_params::resolve`).
fn registry_value(values: &BTreeMap<String, f64>, id: &str) -> f64 {
    let table = owb_params::table::registry();
    let Some(spec) = table.get(id) else {
        return values.get(id).copied().unwrap_or(0.0);
    };
    let raw = values.get(id).copied().unwrap_or(spec.default);
    owb_params::resolve(spec, raw)
}

/// Retarget a Rack snapshot to the output device's rate without changing its frame
/// rate (issue #39).
///
/// The frame rate is what the run promises (`fps = fs / n`): the loop pitch and the
/// motion timing are `fs / n`, so the budget is rescaled to
/// `N = round(fs_device / fps)` — the scan, the frame context and any rate-derived
/// filter then run at the rate the DAC plays instead of at the rate the webview asked
/// for, and the sink needs no producer-side conversion. `scan.samples` is a pin: when
/// the snapshot pins it (>= 1) the pinned budget is rescaled too, like the `samples`
/// fallback.
///
/// A snapshot whose `fs` or `n` is unusable is returned unchanged — the runner's own
/// validation refuses it with its usual message.
fn retarget_to_rate(mut request: RackRequest, device_rate: f64) -> RackRequest {
    let n = frame_samples(&request);
    if n == 0
        || !request.fs.is_finite()
        || request.fs <= 0.0
        || !device_rate.is_finite()
        || device_rate <= 0.0
    {
        return request;
    }
    let fps = request.fs / f64::from(n);
    if !(fps.is_finite() && fps > 0.0) {
        return request;
    }
    let scaled = (device_rate / fps).round();
    if !(scaled >= 1.0 && scaled <= f64::from(u32::MAX)) {
        return request;
    }
    let scaled = scaled as u32;
    if registry_value(&request.values, "scan.samples") >= 1.0 {
        request
            .values
            .insert("scan.samples".to_string(), f64::from(scaled));
    }
    request.samples = scaled;
    request.fs = device_rate;
    request
}

/// Negotiate the output rate of a live Rack run **before** its frame stream is built
/// (issue #39): ask the selected output device (without opening it) what rate it will
/// accept for the request's `fs`, then retarget the request to that rate with the same
/// frame rate ([`retarget_to_rate`]).
///
/// Returns the request to build from and the pinned device rate (`None` in dry mode:
/// there is no device and nothing to negotiate). On a device that cannot run the
/// requested rate this is the difference between a frame built for the device (800
/// samples at 48 kHz, 60 fps) and a 96 kHz frame the sink resamples behind a 24 kHz
/// anti-alias filter. The error names the device and the rate, like `open`.
fn negotiate_run_rate(
    request: RackRequest,
    options: &RackPlayOptions,
) -> Result<(RackRequest, Option<f64>), String> {
    if options.dry {
        return Ok((request, None));
    }
    if !request.fs.is_finite() || request.fs <= 0.0 {
        return Err(format!(
            "rack: sample rate fs must be finite and > 0, got {}",
            request.fs
        ));
    }
    let device = options
        .device
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty());
    let label = match device {
        Some(device) => format!("device {device:?}"),
        None => "the default output device".to_string(),
    };
    let mut probe = CpalSink::new();
    if let Some(device) = device {
        probe = probe.with_device(device.to_string());
    }
    let choice = probe.negotiate_rate(request.fs).map_err(|err| {
        format!(
            "rack: cannot open audio output at {} Hz stereo on {label}: {err}",
            request.fs
        )
    })?;
    let rate = f64::from(choice.device);
    Ok((retarget_to_rate(request, rate), Some(rate)))
}

// ---------------------------------------------------------------------------
// The frame loop core (deterministic, no device, no thread)

/// One Rack play run's frame loop without a device or a thread: the snapshot, the plan
/// cache, the bed cache, the gain ramp and the frame counter. The play thread and the
/// tests both drive it, so the tested path is the path that plays.
pub(crate) struct RackRunner {
    /// The current request snapshot (its `frame` is ignored: the loop owns `k`).
    request: RackRequest,
    /// Samples per frame of the current snapshot (`frame_samples`).
    n: u32,
    /// Sample rate of the frame stream, Hz (`request.fs`; the negotiated output rate
    /// after a rate fallback — issue #39).
    fs: f64,
    /// The output rate a live run negotiated before its frame stream was built, Hz
    /// (`None` in dry mode / for a device-less run). Every adopted snapshot is
    /// retargeted to it ([`retarget_to_rate`]) so an update never moves the stream
    /// back to a rate the device would have to resample.
    device_rate: Option<f64>,
    /// The rate the latest snapshot asked for, before the retarget (what
    /// [`RackPlayStatus::requested_fs`] reports).
    requested_fs: f64,
    /// Next absolute frame index to render.
    next_frame: u64,
    /// Last rendered absolute frame index (the start frame before the first frame).
    last_frame: u64,
    /// Frames rendered since `prepare`.
    frames: u64,
    /// Live mute flag: `true` makes the gain target all zeros.
    muted: bool,
    /// Channel B source of the current snapshot.
    source: MixSource,
    /// Channel B path of the current snapshot (`source = file`).
    mix_file: Option<String>,
    /// Channel B input device of the current snapshot (`source = stream`).
    mix_device: Option<String>,
    /// The loaded stereo WAV bed with the path and stream rate it was loaded for
    /// (`(path, fs bits, bed)`): a rate change reloads it, like the project engine's
    /// `mix_bed_for`.
    bed: Option<(String, u64, MusicBed)>,
    /// The 5 ms gain ramp.
    gains: RampedGains,
    /// The compiled plan and the graph JSON it was compiled from.
    plan: Option<Plan>,
    graph_key: Option<String>,
    registry: Registry,
    /// Registry values of the current snapshot with the CC bindings applied at the top
    /// of the frame (the graph and the mixer gains both read these).
    values_eff: BTreeMap<String, f64>,
    /// MIDI CC runtime shared with the app's MIDI-IN input (`None` = no CC control).
    cc: Option<CcRuntime>,
    /// Channel B input capture (`source = stream`): the opened cpal input stream (or a
    /// scripted source in tests) and its read side.
    capture: Option<CaptureSource>,
    /// One frame's stereo capture buffer (`2 · n` samples at the stream rate).
    capture_buf: Vec<f32>,
    /// D7 note about the capture device (a saved id missing on this host fell back to
    /// the default input).
    capture_note: Option<String>,
    /// A capture injected by a test is kept as-is across snapshot updates.
    capture_locked: bool,
    /// The frame bus: every frame's post-mix block (the slice the sink gets) is
    /// published here for the preview (`None` = no bus attached).
    live: Option<FrameBus>,
    /// The snapshot's audio-tap modulators (`RackRequest::tap_modulators`, the Rack
    /// document's `Oscillation::tap_modulators`).
    tap_modulators: Vec<TapModulator>,
    /// The tap on channel B (pre-mix), created on the first frame with a source and at
    /// least one modulator, one tap frame per video frame (`frame_rate = fs / n`). Reset
    /// when the source, bed, device or frame geometry changes.
    tap: Option<Tap>,
    /// The last tap frame's latched modulator values: the `Layer::Track` row over the
    /// request's registry values, under the CC automation layer `sample_cc` applies on top.
    tap_values: BTreeMap<String, f64>,
}

impl RackRunner {
    /// Validate `request`, load its channel-B bed and compile the first frame at
    /// `from_frame`: everything a run needs except the device.
    #[cfg(test)]
    fn prepare(request: RackRequest, from_frame: u64) -> Result<Self, String> {
        Self::prepare_with_cc(request, from_frame, None)
    }

    /// [`RackRunner::prepare`] with the app's MIDI CC runtime: the bound CCs override
    /// the registry values at every frame boundary (the graph and the mixer gains follow
    /// — a gain/law change through the existing 5 ms ramp, a signal change at the frame
    /// boundary).
    #[cfg(test)]
    fn prepare_with_cc(
        request: RackRequest,
        from_frame: u64,
        cc: Option<CcRuntime>,
    ) -> Result<Self, String> {
        Self::prepare_at(request, from_frame, cc, None, None, None)
    }

    /// [`RackRunner::prepare`] with a test-injected scripted capture (`source = stream`
    /// without a device) and an optional live-frame slot: the same conversion, ring and
    /// mixing path a real input device drives.
    #[cfg(test)]
    fn prepare_with_capture(
        request: RackRequest,
        from_frame: u64,
        capture: Option<CaptureSource>,
        live: Option<FrameBus>,
    ) -> Result<Self, String> {
        Self::prepare_at(request, from_frame, None, capture, live, None)
    }

    /// [`RackRunner::prepare_with_capture`] pinned to a negotiated output rate
    /// (`device_rate`): the live thread resolves the device's rate before building the
    /// stream (issue #39) and passes it here, so the first snapshot and every later one
    /// are retargeted to the rate the DAC plays instead of the rate the webview asked
    /// for.
    fn prepare_at(
        request: RackRequest,
        from_frame: u64,
        cc: Option<CcRuntime>,
        capture: Option<CaptureSource>,
        live: Option<FrameBus>,
        device_rate: Option<f64>,
    ) -> Result<Self, String> {
        let muted = request.mix.as_ref().is_some_and(|mix| mix.mute);
        let capture_locked = capture.is_some();
        let mut runner = Self {
            request: request.clone(),
            n: 0,
            fs: 0.0,
            device_rate,
            requested_fs: 0.0,
            next_frame: from_frame,
            last_frame: from_frame,
            frames: 0,
            muted,
            source: MixSource::None,
            mix_file: None,
            mix_device: None,
            bed: None,
            gains: RampedGains::new(MixGains::SHAPE_ONLY, 1),
            plan: None,
            graph_key: None,
            registry: Registry::builtin(),
            values_eff: request.values.clone(),
            cc,
            capture,
            capture_buf: Vec::new(),
            capture_note: None,
            capture_locked,
            live,
            tap_modulators: Vec::new(),
            tap: None,
            tap_values: BTreeMap::new(),
        };
        runner.adopt(request)?;
        let ramp = runner.ramp_samples();
        let target = runner.target_gains();
        runner.gains = RampedGains::new(target, ramp);
        runner.compile_for(from_frame)?;
        Ok(runner)
    }

    /// Swap the request snapshot for the next frame: validate the mixer block, load a
    /// new bed and adopt the new frame size / sample rate. Gains, fader, law and source
    /// changes take effect through the ramp at the next `next_frame`.
    fn update(&mut self, request: RackRequest) -> Result<(), String> {
        self.adopt(request)
    }

    /// Sample the shared controller runtime at the top of the frame: clone the snapshot's
    /// registry values and merge the runtime's overrides onto them — the bound CCs' resolved
    /// values and the live OSC parameter writes (issue #33), the same map the preview graph
    /// rebuild reads (`CcRuntime::overrides`; no lock held across the render, the tap itself
    /// is lock-free).
    fn sample_cc(&mut self) {
        let mut values = self.request.values.clone();
        // Tap modulators sit in the Track slot: above the request's registry values, below
        // the CC / OSC automation layer applied on top (`Base < Track < Automation`).
        for (id, value) in &self.tap_values {
            values.insert(id.clone(), *value);
        }
        if let Some(cc) = &self.cc {
            for (id, value) in cc.overrides() {
                values.insert(id, value);
            }
        }
        self.values_eff = values;
    }

    fn adopt(&mut self, request: RackRequest) -> Result<(), String> {
        let requested_fs = request.fs;
        // Issue #39: a live run is pinned to the output rate negotiated before its
        // stream was built; every snapshot is retargeted to it (`N = fs_device / fps`)
        // so an update never moves the stream back to a rate the device would have to
        // resample.
        let request = match self.device_rate {
            Some(rate) => retarget_to_rate(request, rate),
            None => request,
        };
        let fs = request.fs;
        if !fs.is_finite() || fs <= 0.0 {
            return Err(format!(
                "rack: sample rate fs must be finite and > 0, got {fs}"
            ));
        }
        let n = frame_samples(&request);
        if n == 0 {
            return Err("rack: samples per frame must be at least 1".to_string());
        }
        // The document's tap modulators are validated before the snapshot commits, so a
        // bad target keeps the previous snapshot playing (the graph builder's rule).
        validate_tap_modulators(&owb_params::table::registry(), &request.tap_modulators)
            .map_err(|err| format!("rack: {err}"))?;
        let mix = request.mix.clone();
        let source = mix.as_ref().map_or(MixSource::None, |m| m.source);
        let mix_file = mix.as_ref().and_then(|m| m.path.clone());
        let mix_device = mix.as_ref().and_then(|m| m.device.clone());
        // Fallible preparation first: a refusal leaves the previous snapshot's channel B
        // (bed or capture) in place, so the last good request keeps playing.
        match source {
            MixSource::None => {}
            MixSource::File => {
                let path = mix_file.as_deref().map(str::trim).unwrap_or("");
                if path.is_empty() {
                    return Err("rack: mix file path is empty".to_string());
                }
                let cached = matches!(
                    &self.bed,
                    Some((cached_path, cached_fs, _))
                        if cached_path == path && *cached_fs == fs.to_bits()
                );
                if !cached {
                    let bed = MusicBed::load(Path::new(path), fs)
                        .map_err(|err| format!("rack: mix file {err}"))?;
                    self.bed = Some((path.to_string(), fs.to_bits(), bed));
                }
            }
            MixSource::Stream => {
                let want = mix_device
                    .as_deref()
                    .map(str::trim)
                    .filter(|d| !d.is_empty());
                if !self.capture_locked {
                    let same = self
                        .capture
                        .as_ref()
                        .is_some_and(|capture| capture.matches(want, fs));
                    if !same {
                        let (capture, note) = open_capture(want, fs)?;
                        self.capture = Some(capture);
                        self.capture_note = note;
                        self.capture_buf.clear();
                    }
                }
            }
        }
        // Commit: channel B is whichever source the new snapshot names.
        match source {
            MixSource::None => {
                self.bed = None;
                self.capture = None;
                self.capture_note = None;
            }
            MixSource::File => {
                self.capture = None;
                self.capture_note = None;
            }
            MixSource::Stream => {
                self.bed = None;
            }
        }
        let fs_changed = (self.fs - fs).abs() > 1.0e-9;
        // The tap follows the channel-B source and the frame geometry: a changed source,
        // bed, device, frame size or rate restarts its filter/feature state (the new music
        // input starts a fresh stream), and a snapshot with no modulators clears the
        // latched values.
        let tap_input_changed = fs_changed
            || n != self.n
            || source != self.source
            || mix_file != self.mix_file
            || mix_device != self.mix_device;
        let tap_modulators = request.tap_modulators.clone();
        self.n = n;
        self.fs = fs;
        self.requested_fs = requested_fs;
        self.source = source;
        self.mix_file = mix_file;
        self.mix_device = mix_device;
        self.request = request;
        self.tap_modulators = tap_modulators;
        if tap_input_changed || self.tap_modulators.is_empty() {
            self.tap = None;
            self.tap_values.clear();
        }
        if fs_changed {
            let current = self.gains.current();
            let ramp = self.ramp_samples();
            self.gains = RampedGains::new(current, ramp);
        }
        self.sample_cc();
        Ok(())
    }

    /// Rebuild and compile the graph when its JSON differs from the cached plan. The
    /// Rack graph bakes motion at the frame's beat, so a motion preset changes the JSON
    /// per frame (compiled per frame, like the offline render); a static snapshot
    /// compiles once.
    fn compile_for(&mut self, frame: u64) -> Result<(), String> {
        let mut req = self.request.clone();
        req.frame = frame;
        req.values = self.values_eff.clone();
        let graph = rack_graph(&req)?;
        let json = graph
            .to_json()
            .map_err(|err| format!("rack: graph JSON: {err}"))?;
        if self.graph_key.as_deref() != Some(json.as_str()) {
            let plan = graph
                .compile(&self.registry)
                .map_err(|err| format!("rack: cannot compile the rack graph: {err}"))?;
            self.plan = Some(plan);
            self.graph_key = Some(json);
        }
        Ok(())
    }

    /// Render the next frame (post-mix, through the 5 ms ramp) and advance the counter.
    fn next_frame(&mut self) -> Result<Frame, String> {
        let k = self.next_frame;
        let n = self.n;
        let fs = self.fs;
        // Channel B first: one frame of captured input (`source = stream`) is read before
        // anything is built, because it is both the mixer input and the audio tap's live
        // music input. The file bed's frame k is read the same way below.
        if self.source == MixSource::Stream {
            let want = n as usize * 2;
            self.capture_buf.clear();
            self.capture_buf.resize(want, 0.0);
            if let Some(capture) = self.capture.as_mut() {
                let _ = capture.read(&mut self.capture_buf);
            }
        }
        // The audio tap reads channel B, never the post-mix frame: each completed tap frame
        // latches the document's `tap_modulators` (`Layer::Track`) before the graph and the
        // mixer gains are built.
        self.pump_tap(k);
        // Top of the frame: sample the lock-free CC tap and apply the bindings (over the
        // latched tap values) to the registry values before the graph and the mixer gains
        // are built.
        self.sample_cc();
        self.compile_for(k)?;
        let plan = self
            .plan
            .as_mut()
            .ok_or_else(|| "rack: no compiled graph".to_string())?;
        let ctx = FrameCtx::new(k, n, fs);
        let mut frame = plan
            .eval_frame(&ctx)
            .map_err(|err| format!("frame {k}: {err}"))?;
        let target = self.target_gains();
        // A ramp in flight keeps its target across frames: only a changed target
        // restarts the 5 ms ramp (from where it got to).
        if self.gains.target() != target {
            self.gains.set(target);
        }
        // Channel B: the bed slice (file) or one frame of captured input (stream). The
        // capture read zero-fills a shortage and counts it, so a starved capture plays
        // channel A alone for the missing samples (and the count lands in the status).
        let music: &[f32] = match self.source {
            MixSource::File => match self.bed.as_ref() {
                Some((_, _, bed)) => bed.frame(k, frame.n),
                None => &[],
            },
            MixSource::Stream => &self.capture_buf,
            MixSource::None => &[],
        };
        mix_ramped(&mut frame.xy, music, &mut self.gains);
        self.last_frame = k;
        self.next_frame = k + 1;
        self.frames += 1;
        if let Some(bus) = &self.live {
            // The block is the frame the caller writes to the sink: same xy, same n, plus
            // the gains the ramp settled on and the frame's beat (issue #36).
            let gains = self.gains.current();
            let echo = [gains.shape[0], gains.shape[1], gains.music[0], gains.music[1]];
            let beat = self.frame_beat(k);
            bus.publish(FrameBlock::new(k, frame.n, self.fs, frame.xy.clone(), echo, beat));
        }
        Ok(frame)
    }

    /// Feed one frame of channel B (pre-mix) through the tap: every completed tap frame
    /// latches the document's modulators into `tap_values` (one latch per tap frame, the
    /// tap frame cadence is the lock boundary). No channel B or an empty modulator list
    /// leaves the tap idle.
    fn pump_tap(&mut self, k: u64) {
        if self.tap_modulators.is_empty() || self.source == MixSource::None || self.n == 0 {
            return;
        }
        if self.tap.is_none() {
            self.tap = Some(Tap::new(
                self.fs,
                TapSettings {
                    frame_rate: self.fs / f64::from(self.n),
                    sample_rate: self.fs,
                    ..TapSettings::default()
                },
            ));
        }
        let frames = {
            let slice: &[f32] = match self.source {
                MixSource::File => match self.bed.as_ref() {
                    Some((_, _, bed)) => bed.frame(k, self.n),
                    None => &[],
                },
                MixSource::Stream => &self.capture_buf,
                MixSource::None => &[],
            };
            match self.tap.as_mut() {
                Some(tap) if !slice.is_empty() => tap.push_samples(slice, 2),
                _ => Vec::new(),
            }
        };
        for frame in &frames {
            self.latch_tap(frame);
        }
    }

    /// Latch one tap frame: every modulator's native-unit value
    /// ([`owb_project::modulated_value`] over the spec range) replaces the previous
    /// frame's latch in `tap_values`; the next `sample_cc` reads them under the request's
    /// registry values and below the CC layer.
    fn latch_tap(&mut self, frame: &TapFrame) {
        let registry = owb_params::table::registry();
        let mut values = BTreeMap::new();
        for modulator in &self.tap_modulators {
            let Some(spec) = registry.get(&modulator.target) else {
                continue;
            };
            let feature =
                modulator.feature_of(frame.level, frame.low, frame.mid, frame.high, frame.flux);
            values.insert(
                modulator.target.clone(),
                modulated_value(
                    spec.min,
                    spec.max,
                    modulator.offset,
                    modulator.amount,
                    feature,
                ),
            );
        }
        self.tap_values = values;
    }

    fn ramp_samples(&self) -> u32 {
        if self.fs > 0.0 {
            ((self.fs * RAMP_MS / 1000.0).round().max(1.0)) as u32
        } else {
            1
        }
    }

    /// The mixer gains in force for the current snapshot and mute flag: all zeros while
    /// muted, else `rack::mix_gains` over the registry values (channel B counts as
    /// present for both a file bed and a capture stream).
    fn target_gains(&self) -> MixGains {
        if self.muted {
            MixGains::new([0.0, 0.0], [0.0, 0.0])
        } else {
            mix_gains(&self.values_eff, self.source != MixSource::None)
        }
    }

    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    fn muted(&self) -> bool {
        self.muted
    }

    /// The timeline beat of frame `k`: the Rack's frame-derived clock (`docs/gui.md`,
    /// the play thread's beat echo — `k · n / fs · bpm / 60`, bpm default 120).
    fn frame_beat(&self, k: u64) -> f64 {
        let bpm = if self.request.bpm.is_finite() && self.request.bpm > 0.0 {
            self.request.bpm
        } else {
            120.0
        };
        if self.fs > 0.0 && self.n > 0 {
            k as f64 * (f64::from(self.n) / self.fs) * (bpm / 60.0)
        } else {
            0.0
        }
    }

    fn fps(&self) -> f64 {
        if self.n > 0 {
            self.fs / f64::from(self.n)
        } else {
            0.0
        }
    }

    /// `true` when the output device runs at a fallback rate: the stream is built at
    /// `fs` (the negotiated device rate) while the snapshot asked for `requested_fs`
    /// (issue #39). `false` in dry mode and when the device took the requested rate.
    fn rate_fallback(&self) -> bool {
        self.device_rate.is_some() && (self.fs - self.requested_fs).abs() > 1.0e-9
    }
}

// ---------------------------------------------------------------------------
// Sink + thread

/// The device telemetry one status snapshot carries, read from the sink: zeros
/// in dry mode.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct SinkTelemetry {
    /// Ring fill in milliseconds.
    buffered_ms: f64,
    /// Ring fill + the device's own lead (`playback - callback`).
    latency_ms: f64,
    /// Frames refused because the ring was full.
    dropouts: u64,
    /// Underrun samples split by cause (issue #49).
    underruns: UnderrunCounts,
    /// The backend refused the real-time promotion.
    realtime_denied: bool,
}

/// The play loop's output: the real cpal device or the host-free null sink.
enum RackSink {
    Dry(NullSink),
    Live(CpalSink),
}

impl RackSink {
    fn device_label(&self) -> Option<String> {
        match self {
            RackSink::Dry(_) => None,
            RackSink::Live(sink) => {
                Some(format!("{:?} ({})", sink.device_name(), sink.device_id()))
            }
        }
    }

    /// Ring fill in milliseconds (`0` in dry mode).
    fn buffered_ms(&self) -> f64 {
        match self {
            RackSink::Dry(_) => 0.0,
            RackSink::Live(sink) => {
                let rate = f64::from(sink.sample_rate());
                if rate <= 0.0 {
                    0.0
                } else {
                    sink.queued_samples() as f64 / (2.0 * rate) * 1000.0
                }
            }
        }
    }

    fn dropouts(&self) -> u64 {
        match self {
            RackSink::Dry(_) => 0,
            RackSink::Live(sink) => sink.rejected_full(),
        }
    }

    /// Estimated output latency in milliseconds: the ring fill plus the device's own
    /// lead (`playback - callback`). `0` in dry mode, or when the backend reports no
    /// device timestamp.
    fn latency_ms(&self) -> f64 {
        match self {
            RackSink::Dry(_) => 0.0,
            RackSink::Live(sink) => self.buffered_ms() + sink.device_latency_ms(),
        }
    }

    fn underruns(&self) -> UnderrunCounts {
        match self {
            RackSink::Dry(_) => UnderrunCounts::default(),
            RackSink::Live(sink) => sink.underruns(),
        }
    }

    fn realtime_denied(&self) -> bool {
        match self {
            RackSink::Dry(_) => false,
            RackSink::Live(sink) => sink.realtime_denied(),
        }
    }

    /// Everything a status snapshot reports about the device.
    fn telemetry(&self) -> SinkTelemetry {
        SinkTelemetry {
            buffered_ms: self.buffered_ms(),
            latency_ms: self.latency_ms(),
            dropouts: self.dropouts(),
            underruns: self.underruns(),
            realtime_denied: self.realtime_denied(),
        }
    }

    fn close(&mut self) {
        match self {
            RackSink::Dry(sink) => sink.close(),
            RackSink::Live(sink) => sink.close(),
        }
    }
}

/// Why one frame write stopped: the run is shutting down, or the device failed.
enum RackPushError {
    Stopped,
    Failed(String),
}

/// Ring capacity request in milliseconds for a run of `n`-sample frames at `fs`:
/// [`RACK_RING_FRAMES`] frames of audio, floored at [`RACK_RING_MIN_FRAMES`] — the
/// capacity is a cap on a runaway producer, not the latency (the fill target is).
fn rack_ring_ms(n: u32, fs: f64) -> f64 {
    let frames = (RACK_RING_FRAMES * f64::from(n)).max(RACK_RING_MIN_FRAMES);
    frames / fs * 1000.0
}

/// Ring fill target in ring slots for one frame (`need` = `slots_for(n)`, the frame's
/// upper bound in slots): [`RACK_FILL_FRAMES`] frames of fill, never below one device
/// callback block (`block_slots` = `block_frames() * 2` — a target under the block
/// drains the ring to zero mid-block) and never below the frame itself, so the wait
/// terminates.
fn fill_target_slots(need: usize, block_slots: usize) -> usize {
    ((RACK_FILL_FRAMES * need as f64).round() as usize)
        .max(block_slots)
        .max(need)
}

/// Queue one frame on the sink: the null sink takes it directly; the device sink waits
/// until the frame fits under the fill target instead of failing when the producer runs
/// ahead of the callback, giving up only on a stop or a device that stopped draining.
/// The DAC's drain is the clock: the fill stays at `target_slots`, so a control change
/// is adopted within the fill (issue #35).
fn push_rack_frame(
    sink: &mut RackSink,
    frame: &Frame,
    stop: &AtomicBool,
    target_slots: usize,
) -> Result<(), RackPushError> {
    match sink {
        RackSink::Dry(sink) => sink
            .write(frame)
            .map_err(|err| RackPushError::Failed(format!("rack: cannot write the frame: {err}"))),
        RackSink::Live(sink) => {
            let need = sink.slots_for(frame.n as usize);
            let cap = sink.ring_capacity_samples();
            if need > cap {
                return Err(RackPushError::Failed(format!(
                    "rack: one frame needs {need} ring slots but the ring holds {cap}"
                )));
            }
            let target = target_slots.clamp(need, cap);
            let deadline = Instant::now() + RING_WAIT;
            while sink.queued_samples() + need > target {
                if stop.load(Ordering::Relaxed) {
                    return Err(RackPushError::Stopped);
                }
                if Instant::now() >= deadline {
                    return Err(RackPushError::Failed(format!(
                        "rack: the audio device stopped draining (queued {} of {} samples); \
                         last error: {:?}",
                        sink.queued_samples(),
                        cap,
                        sink.last_error()
                    )));
                }
                // Sleep for the excess over the target, capped at 2 ms: the wait is the
                // clock, so a sub-millisecond frame still gets a fine-grained poll.
                let excess = (sink.queued_samples() + need - target) as f64;
                let rate = f64::from(sink.sample_rate()).max(1.0);
                let sleep = Duration::from_secs_f64((excess / (2.0 * rate)).min(0.002));
                std::thread::sleep(sleep.max(Duration::from_micros(200)));
            }
            sink.write(frame).map_err(|err| {
                RackPushError::Failed(format!("rack: cannot write to the device: {err}"))
            })
        }
    }
}

/// Open the run's sink: `NullSink` in dry mode, else the configured (or default) cpal
/// output at the stream's sample rate in stereo, with a ring sized from the frame
/// ([`rack_ring_ms`]). The error names the device, the way the live transport's refusal
/// does; a frame that cannot fit whole in the ring is a start refusal naming both numbers.
fn open_sink(fs: f64, n: u32, options: &RackPlayOptions) -> Result<RackSink, String> {
    if options.dry {
        let mut sink = NullSink::default();
        sink.open(fs, 2)
            .map_err(|err| format!("rack: cannot open the null sink: {err}"))?;
        return Ok(RackSink::Dry(sink));
    }
    let mut sink = CpalSink::new().with_ring_ms(rack_ring_ms(n, fs));
    if let Some(device) = options
        .device
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        sink = sink.with_device(device.to_string());
    }
    if let Err(err) = sink.open(fs, 2) {
        let label = options
            .device
            .as_deref()
            .map(|device| format!("device {device:?}"))
            .unwrap_or_else(|| "the default output device".to_string());
        return Err(format!(
            "rack: cannot open audio output at {fs} Hz stereo on {label}: {err}"
        ));
    }
    // The run negotiated its rate before building (issue #39): an open that still
    // needs the producer-side converter means the device's offer changed between the
    // negotiation and the open. Refuse loudly instead of playing a resampled frame.
    if sink.resampled() {
        return Err(format!(
            "rack: the output device runs at {} Hz after {fs} Hz was negotiated (the \
             device's rate offer changed?); start the run again",
            sink.sample_rate()
        ));
    }
    // A frame that does not fit whole in the ring is refused here, naming both
    // numbers, instead of failing on frame k behind the 5 s drain watchdog.
    let need = sink.slots_for(n as usize);
    if need > sink.ring_capacity_samples() {
        return Err(format!(
            "rack: one frame of {n} samples needs {need} ring slots but the ring holds {} \
             (lower the frame size)",
            sink.ring_capacity_samples()
        ));
    }
    Ok(RackSink::Live(sink))
}

/// The play thread's shared state: the stop flag, the live mute flag, the request
/// snapshot `rack_play_update` leaves for the next frame boundary, and the snapshot the
/// UI polls.
struct RackPlayShared {
    stop: AtomicBool,
    muted: AtomicBool,
    pending: Mutex<Option<RackRequest>>,
    status: Mutex<RackPlayStatus>,
}

fn publish_status(shared: &RackPlayShared, status: RackPlayStatus) {
    if let Ok(mut slot) = shared.status.lock() {
        *slot = status;
    }
}

/// The error a `rack_play_start` whose thread never completed its ready handshake reports:
/// a dead thread is not shown as a 15-second timeout.
fn rack_start_failure(error: &mpsc::RecvTimeoutError, timeout: Duration) -> String {
    match error {
        mpsc::RecvTimeoutError::Timeout => format!(
            "rack: the play thread did not start within {} s",
            timeout.as_secs()
        ),
        mpsc::RecvTimeoutError::Disconnected => {
            "rack: the play thread exited before it started (a panic in the audio backend?)"
                .to_string()
        }
    }
}

/// Build a status snapshot from the runner and the sink telemetry.
fn runner_status(
    runner: &RackRunner,
    running: bool,
    dry: bool,
    device: Option<String>,
    sink: SinkTelemetry,
    error: Option<String>,
) -> RackPlayStatus {
    let mut mix = mix_echo(&runner.request, &runner.values_eff);
    if let Some(capture) = runner
        .capture
        .as_ref()
        .filter(|_| runner.source == MixSource::Stream)
    {
        let st = capture.status();
        mix.device = Some(st.device_id);
        mix.device_rate = Some(st.device_rate);
        mix.device_channels = Some(st.channels);
        mix.buffered_ms = st.buffered_ms;
        mix.underruns = st.underruns;
        mix.overruns = st.overruns;
        mix.device_note = runner.capture_note.clone();
        if let Some(err) = st.error {
            if mix.device_note.is_none() {
                mix.device_note = Some(err);
            }
        }
    }
    RackPlayStatus {
        running,
        muted: runner.muted(),
        dry,
        device,
        fs: runner.fs,
        n: runner.n,
        fps: runner.fps(),
        requested_fs: runner.requested_fs,
        rate_fallback: runner.rate_fallback(),
        frame: runner.last_frame,
        frames: runner.frames,
        buffered_ms: sink.buffered_ms,
        latency_ms: sink.latency_ms,
        dropouts: sink.dropouts,
        underruns: sink.underruns.total(),
        underruns_startup: sink.underruns.startup,
        underruns_drain: sink.underruns.drain,
        underruns_xrun: sink.underruns.xrun,
        realtime_denied: sink.realtime_denied,
        error,
        mix,
    }
}

/// One play run's thread: prepare the runner and open the sink (reporting any refusal
/// through `ready` before the loop starts), then render and write frame `k` on the frame
/// grid until stopped.
fn rack_play_thread(
    request: RackRequest,
    options: RackPlayOptions,
    shared: Arc<RackPlayShared>,
    ready: mpsc::Sender<Result<RackPlayStatus, String>>,
    cc: Option<CcRuntime>,
    live: FrameBus,
) {
    let from_frame = options.from_frame.unwrap_or(0);
    live.clear();
    // Issue #39: negotiate the output device's rate *before* building the frame
    // stream. The frames are then scanned at the rate the device plays
    // (`N = fs_device / fps`) and the sink opens at that exact rate — the producer-side
    // resampler is left for a device that refuses what it reported.
    let (request, device_rate) = match negotiate_run_rate(request, &options) {
        Ok(pair) => pair,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    let mut runner = match RackRunner::prepare_at(
        request,
        from_frame,
        cc,
        None,
        Some(live.clone()),
        device_rate,
    ) {
        Ok(runner) => runner,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    let mut sink = match open_sink(runner.fs, runner.n, &options) {
        Ok(sink) => sink,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    let dry = options.dry;
    let device = sink.device_label();
    let startup = runner_status(
        &runner,
        true,
        dry,
        device.clone(),
        SinkTelemetry::default(),
        None,
    );
    publish_status(&shared, startup.clone());
    if ready.send(Ok(startup)).is_err() {
        // The command that asked for this run is gone: do not play on, and leave a
        // stopped snapshot so `rack_play_status` never reports a dead run as running.
        sink.close();
        let final_status = runner_status(
            &runner,
            false,
            dry,
            device,
            SinkTelemetry::default(),
            Some("rack: start canceled".to_string()),
        );
        publish_status(&shared, final_status);
        return;
    }

    // The wall-clock grid, dry mode only (the null sink has no clock): frame k is due at
    // k . dt after the start. The live sink is paced by the DAC through the ring fill
    // target in `push_rack_frame`, so no sleep on a clock is involved there.
    let mut dt = f64::from(runner.n) / runner.fs;
    let mut start = Instant::now();
    let mut k = from_frame;
    let mut written = 0u64;
    let mut error: Option<String> = None;
    // A snapshot the runner refused (a bad bed path, an input device that cannot be
    // opened, typed mid-run) is reported in the status; the last good request keeps playing.
    let mut update_error: Option<String> = None;
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        // Snapshot swap at the frame boundary.
        let pending = {
            let mut slot = lock_slot(&shared.pending);
            slot.take()
        };
        if let Some(request) = pending {
            match runner.update(request) {
                Ok(()) => {
                    update_error = None;
                    // The frame length / rate may have changed: the dry grid follows it
                    // (rebase the origin so the frames already written keep their time);
                    // the live ring's need/target are re-derived from the runner every
                    // frame, so a resolution change paces itself.
                    let new_dt = f64::from(runner.n) / runner.fs;
                    if (new_dt - dt).abs() > f64::EPSILON {
                        dt = new_dt;
                        let due = (written as f64 - 1.0).max(0.0);
                        start = Instant::now() - Duration::from_secs_f64(due * dt);
                    }
                }
                Err(err) => update_error = Some(err),
            }
        }
        runner.set_muted(shared.muted.load(Ordering::Relaxed));
        let frame = match runner.next_frame() {
            Ok(frame) => frame,
            Err(err) => {
                error = Some(format!("rack: frame {k}: {err}"));
                break;
            }
        };
        // The live sink's fill target: 2 frames, or one device callback block once the
        // callback has reported one (0 before the first callback).
        let target_slots = match &sink {
            RackSink::Dry(_) => 0,
            RackSink::Live(s) => fill_target_slots(
                s.slots_for(runner.n as usize),
                s.block_frames() as usize * 2,
            ),
        };
        match push_rack_frame(&mut sink, &frame, &shared.stop, target_slots) {
            Ok(()) => {}
            Err(RackPushError::Stopped) => break,
            Err(RackPushError::Failed(err)) => {
                error = Some(err);
                break;
            }
        }
        k += 1;
        written += 1;
        let mut status = runner_status(
            &runner,
            true,
            dry,
            device.clone(),
            sink.telemetry(),
            update_error.clone(),
        );
        status.muted = shared.muted.load(Ordering::Relaxed);
        publish_status(&shared, status);
        // Dry mode keeps the wall-clock grid; the live sink was paced inside
        // `push_rack_frame` by the ring filling to its target.
        if dry {
            let due = written as f64 - 1.0;
            if due > 0.0 {
                let target = start + Duration::from_secs_f64(due * dt);
                let now = Instant::now();
                if target > now {
                    std::thread::sleep(target - now);
                }
            }
        }
    }
    let telemetry = sink.telemetry();
    sink.close();
    let mut final_status = runner_status(&runner, false, dry, device, telemetry, error);
    final_status.muted = shared.muted.load(Ordering::Relaxed);
    publish_status(&shared, final_status);
    live.clear();
}

// ---------------------------------------------------------------------------
// Handle + Tauri commands

/// The app's one Rack player. `rack_play_start` refuses a second run by stopping the
/// previous one (joining its thread) first; `rack_play_stop` leaves the last snapshot in
/// place so the UI can still read where the run stopped.
#[derive(Clone, Default)]
pub struct RackPlayHandle {
    slot: Arc<Mutex<RackPlaySlot>>,
    /// The app's MIDI CC runtime (bound CCs drive the played frames); `None` = no CC.
    cc: Option<CcRuntime>,
    /// The frame bus: the play thread publishes every post-mix block here and the
    /// preview handle reads it latest-wins (issue #36).
    live: FrameBus,
}

#[derive(Default)]
struct RackPlaySlot {
    shared: Option<Arc<RackPlayShared>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RackPlayHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// A player whose play thread applies the app's CC bindings at every frame boundary.
    pub fn with_cc(cc: Option<CcRuntime>) -> Self {
        Self {
            slot: Arc::new(Mutex::new(RackPlaySlot::default())),
            cc,
            live: FrameBus::new(),
        }
    }

    /// The frame bus this player publishes its post-mix frames on (shared with the
    /// preview handle, which draws the newest block).
    pub fn live_frames(&self) -> FrameBus {
        self.live.clone()
    }

    /// Start a run and return its first snapshot. Blocks until the thread has prepared
    /// the run and opened the device, so a refusal (bad bed, unknown/ unavailable input
    /// device, a broken graph, a dead output device) is this call's `Err` and nothing runs.
    fn start(
        &self,
        request: RackRequest,
        options: RackPlayOptions,
    ) -> Result<RackPlayStatus, String> {
        self.stop();
        let initial_muted = request.mix.as_ref().is_some_and(|mix| mix.mute);
        let shared = Arc::new(RackPlayShared {
            stop: AtomicBool::new(false),
            muted: AtomicBool::new(initial_muted),
            pending: Mutex::new(None),
            status: Mutex::new(RackPlayStatus::default()),
        });
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        let thread_cc = self.cc.clone();
        let thread_live = self.live.clone();
        let thread = std::thread::Builder::new()
            .name("owb-rack-play".into())
            .spawn(move || {
                rack_play_thread(
                    request,
                    options,
                    thread_shared,
                    ready_tx,
                    thread_cc,
                    thread_live,
                )
            })
            .map_err(|err| format!("rack: cannot spawn the play thread: {err}"))?;
        {
            let mut slot = lock_slot(&self.slot);
            slot.shared = Some(Arc::clone(&shared));
            slot.thread = Some(thread);
        }
        match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(status)) => Ok(status),
            Ok(Err(err)) => {
                self.stop();
                Err(err)
            }
            Err(kind) => {
                self.stop();
                Err(rack_start_failure(&kind, START_TIMEOUT))
            }
        }
    }

    /// Replace the request snapshot; the thread adopts it at the next frame boundary.
    /// A no-op when no run is active.
    fn update(&self, request: RackRequest) -> RackPlayStatus {
        let shared = lock_slot(&self.slot).shared.clone();
        if let Some(shared) = shared {
            // Only a live run can consume a snapshot: a stopped slot keeps its last
            // snapshot for `status`, and a pending request written into it would never
            // be read (or worse, read by a later run as an update).
            let running = lock_slot(&shared.status).running;
            if running {
                *lock_slot(&shared.pending) = Some(request);
            }
        }
        self.status()
    }

    /// Set the live mute flag (the loop zeros the output through the 5 ms ramp and keeps
    /// the frame counter running) and return the status.
    fn set_muted(&self, muted: bool) -> RackPlayStatus {
        let shared = lock_slot(&self.slot).shared.clone();
        match shared {
            Some(shared) => {
                shared.muted.store(muted, Ordering::Release);
                lock_slot(&shared.status).muted = muted;
                self.status()
            }
            None => {
                let mut status = RackPlayStatus::default();
                status.muted = muted;
                status
            }
        }
    }

    /// Stop the run (if any), join its thread and return the last snapshot.
    fn stop(&self) -> RackPlayStatus {
        let (shared, thread) = {
            let mut slot = lock_slot(&self.slot);
            (slot.shared.clone(), slot.thread.take())
        };
        if let Some(shared) = &shared {
            shared.stop.store(true, Ordering::Relaxed);
        }
        if let Some(thread) = thread {
            let _ = thread.join();
        }
        if let Some(shared) = &shared {
            // After the join no thread can publish again: a snapshot still claiming
            // `running: true` (a panic in the backend) must not outlive the run.
            lock_slot(&shared.status).running = false;
        }
        self.status()
    }

    /// The last snapshot; `running: false` once the thread has ended.
    fn status(&self) -> RackPlayStatus {
        let shared = lock_slot(&self.slot).shared.clone();
        match shared {
            Some(shared) => lock_slot(&shared.status).clone(),
            None => RackPlayStatus::default(),
        }
    }
}

/// Start the Rack's audible play thread: `request` is the current Rack request (values,
/// source and the `mix` block), `options` picks the device (or `dry` for a null sink) and
/// the start frame. Returns the first [`RackPlayStatus`]; a refusal (bad bed, input device
/// that cannot be opened, output device missing, graph that does not compile) is this
/// call's `Err` and nothing runs — the frontend then previews only.
#[tauri::command]
pub async fn rack_play_start(
    handle: State<'_, RackPlayHandle>,
    request: RackRequest,
    options: RackPlayOptions,
) -> Result<RackPlayStatus, String> {
    let handle = handle.inner().clone();
    tauri::async_runtime::spawn_blocking(move || handle.start(request, options))
        .await
        .map_err(|err| format!("rack play start task failed: {err}"))?
}

/// Swap the play thread's request snapshot (adopted at the next frame boundary); a no-op
/// reply when no run is active.
#[tauri::command]
pub fn rack_play_update(handle: State<'_, RackPlayHandle>, request: RackRequest) -> RackPlayStatus {
    handle.update(request)
}

/// Set the live mute flag: the loop ramps its gain target to zero (or back) over 5 ms
/// while the frame counter keeps running.
#[tauri::command]
pub fn rack_play_mute(handle: State<'_, RackPlayHandle>, muted: bool) -> RackPlayStatus {
    handle.set_muted(muted)
}

/// Stop the Rack play thread (joining it) and return the last snapshot.
#[tauri::command]
pub async fn rack_play_stop(handle: State<'_, RackPlayHandle>) -> Result<RackPlayStatus, String> {
    let handle = handle.inner().clone();
    tauri::async_runtime::spawn_blocking(move || Ok(handle.stop()))
        .await
        .map_err(|err| format!("rack play stop task failed: {err}"))?
}

/// The Rack player's last snapshot: `running`, the frame counter, the output device, the
/// counters and the mixer echo.
#[tauri::command]
pub fn rack_play_status(handle: State<'_, RackPlayHandle>) -> RackPlayStatus {
    handle.status()
}

// ---------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicU64;

    use owb_dsp::mix::{mix_into, FaderLaw};
    use owb_project::rack::RackSource;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempWav(PathBuf);

    impl TempWav {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let mut p = std::env::temp_dir();
            p.push(format!(
                "owb-gui-rack-play-{}-{}-{}.wav",
                std::process::id(),
                seq,
                tag
            ));
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
        fn text(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }

    impl Drop for TempWav {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// A 24-bit stereo WAV at `rate`: both channels `(i % 97) / 128 - 0.5`.
    fn write_bed(path: &Path, rate: u32, pairs: usize) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: rate,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).expect("create the bed");
        let scale = 8_388_608.0f32;
        for i in 0..pairs {
            let v = ((i % 97) as f32) / 128.0 - 0.5;
            w.write_sample((v * scale).round() as i32).unwrap();
            w.write_sample((v * scale).round() as i32).unwrap();
        }
        w.finalize().expect("finalise the bed");
    }

    const FS: f64 = 96_000.0;
    const N: u32 = 400;

    fn base_values() -> BTreeMap<String, f64> {
        crate::params::default_values().into_iter().collect()
    }

    fn request(
        values: BTreeMap<String, f64>,
        mix: Option<owb_project::rack::RackMix>,
    ) -> RackRequest {
        RackRequest {
            source: RackSource::Text {
                text: "OWB".to_string(),
                height: 1.0,
            },
            values,
            frame: 0,
            samples: N,
            fs: FS,
            bpm: 120.0,
            mix,
            tap_modulators: Vec::new(),
            motion_tracks: None,
        }
    }

    fn file_mix(path: &str, mute: bool) -> owb_project::rack::RackMix {
        owb_project::rack::RackMix {
            source: MixSource::File,
            path: Some(path.to_string()),
            device: None,
            mute,
        }
    }

    /// The frame `RackRunner` must produce for `req` at frame `k`, computed with the
    /// offline path (`rack_graph` → compile → eval → `mix_into`) at the settled gains.
    fn offline_frame(req: &RackRequest, bed: &MusicBed, muted: bool) -> Frame {
        let mut req = req.clone();
        req.frame = 0;
        let graph = rack_graph(&req).expect("the graph builds");
        let n = frame_samples(&req);
        let mut plan = graph
            .compile(&Registry::builtin())
            .expect("the graph compiles");
        let mut frame = plan
            .eval_frame(&FrameCtx::new(0, n, req.fs))
            .expect("the frame evaluates");
        let has_b = req
            .mix
            .as_ref()
            .map_or(false, |m| m.source == MixSource::File);
        let gains = if muted {
            MixGains::new([0.0, 0.0], [0.0, 0.0])
        } else {
            mix_gains(&req.values, has_b)
        };
        if has_b {
            mix_into(&mut frame.xy, bed.frame(0, frame.n), gains);
        } else {
            mix_into(&mut frame.xy, &[], gains);
        }
        frame
    }

    /// Each crossfade law's settled gains reach the samples: the runner's frame is
    /// bit-identical to the offline `mix_into` path for every law, with dB gains.
    #[test]
    fn gains_per_law_reach_the_samples() {
        let bed_file = TempWav::new("laws");
        write_bed(bed_file.path(), 96_000, 4_000);
        let bed = MusicBed::load(bed_file.path(), FS).expect("load the bed");

        for (idx, law) in [
            (0.0, FaderLaw::Linear),
            (1.0, FaderLaw::EqualPower),
            (2.0, FaderLaw::Smooth),
        ] {
            let mut values = base_values();
            values.insert("mix.gain_a".into(), -0.5);
            values.insert("mix.gain_b".into(), -1.9);
            values.insert("mix.xfade".into(), 0.25);
            values.insert("mix.law".into(), idx);
            let req = request(values, Some(file_mix(&bed_file.text(), false)));

            let mut runner = RackRunner::prepare(req.clone(), 0).expect("the run prepares");
            let frame = runner.next_frame().expect("frame 0 renders");
            let want = offline_frame(&req, &bed, false);
            assert_eq!(
                frame.xy, want.xy,
                "law {law:?}: the live mix must equal the offline mix_into bit for bit"
            );

            // The fader really reached the gains: the two sides differ per law at xfade 0.25.
            let gains = mix_gains(&req.values, true);
            assert!(
                (gains.shape[0] - gains.music[0]).abs() > 1e-4,
                "law {law:?}: fader at 0.25 must not be unity on both sides"
            );
        }

        // The three laws differ from one another at the same fader position.
        let mut samples = Vec::new();
        for idx in [0.0, 1.0, 2.0] {
            let mut values = base_values();
            values.insert("mix.xfade".into(), 0.25);
            values.insert("mix.law".into(), idx);
            let req = request(values, Some(file_mix(&bed_file.text(), false)));
            let mut runner = RackRunner::prepare(req, 0).expect("prepare");
            samples.push(runner.next_frame().expect("frame").xy);
        }
        assert_ne!(samples[0], samples[1], "linear and equal_power differ");
        assert_ne!(samples[1], samples[2], "equal_power and smooth differ");
    }

    /// `rack_play_update` mid-run changes the next frame: the snapshot swap retargets the
    /// 5 ms ramp at the next frame boundary; once the ramp spans 480 samples the tail of
    /// frame 2 is the bed alone (xfade 1, channel B only).
    #[test]
    fn update_mid_run_changes_the_next_frame() {
        let bed_file = TempWav::new("update");
        write_bed(bed_file.path(), 96_000, 4_000);
        let bed = MusicBed::load(bed_file.path(), FS).expect("load the bed");

        let mut values = base_values();
        values.insert("mix.xfade".into(), 0.25);
        values.insert("mix.law".into(), 2.0);
        let req_a = request(values.clone(), Some(file_mix(&bed_file.text(), false)));

        // Baseline: no update, frames 0 and 1 at the original snapshot.
        let mut baseline = RackRunner::prepare(req_a.clone(), 0).expect("prepare");
        let _ = baseline.next_frame().expect("frame 0");
        let base1 = baseline.next_frame().expect("frame 1").xy;

        // Updated run: frame 0 as above, then xfade = 1 (channel B only).
        let mut runner = RackRunner::prepare(req_a.clone(), 0).expect("prepare");
        let _ = runner.next_frame().expect("frame 0");
        let mut values_b = values.clone();
        values_b.insert("mix.xfade".into(), 1.0);
        let req_b = request(values_b, Some(file_mix(&bed_file.text(), false)));
        runner.update(req_b).expect("the update is adopted");
        let f1 = runner.next_frame().expect("frame 1").xy;
        let f2 = runner.next_frame().expect("frame 2").xy;

        assert_ne!(f1, base1, "the update must change the next frame");
        // Frame 1 covers ramp samples 0..400 of the 480-sample ramp; frame 2 tail (from
        // sample 80 on) is fully settled on channel B alone: exact bed slice.
        let bed_slice = bed.frame(2, N);
        let tail_start = 2 * 80;
        assert_eq!(
            &f2[tail_start..],
            &bed_slice[2 * 80..],
            "after the ramp the output is the bed alone"
        );
        assert!(
            f1.iter().any(|v| v.abs() > 1e-3),
            "frame 1 still carries the signal during the ramp"
        );
    }

    /// Mute ramps both gain pairs to zero monotonically over 5 ms (480 samples at 96 kHz),
    /// silence holds while the frame counter keeps rising, and un-muting ramps back to
    /// the exact pre-mute signal.
    #[test]
    fn mute_ramps_to_zero_monotonically_and_silence_holds() {
        let mut values = base_values();
        values.insert("mix.gain_a".into(), 0.0);
        let req = request(values, None);
        // Baseline frames, unmuted.
        let mut base = RackRunner::prepare(req.clone(), 0).expect("prepare");
        let mut base_frames = Vec::new();
        for _ in 0..7 {
            base_frames.push(base.next_frame().expect("base frame"));
        }
        assert!(
            base_frames[0].xy.iter().any(|v| v.abs() > 1e-3),
            "the test source must have deflection to silence"
        );

        let mut runner = RackRunner::prepare(req, 0).expect("prepare");
        assert!(!runner.muted());
        let f0 = runner.next_frame().expect("frame 0");
        assert_eq!(
            f0.xy, base_frames[0].xy,
            "unmuted start equals the baseline"
        );
        runner.set_muted(true);
        let f1 = runner.next_frame().expect("frame 1");
        let f2 = runner.next_frame().expect("frame 2");
        let f3 = runner.next_frame().expect("frame 3");

        // Frame 1: ramp sample i (0-based) scales by 1 - (i + 1) / 480.
        let ramp = 480.0f32;
        let mut prev = 1.0f32;
        for i in 0..N as usize {
            let factor = 1.0 - (i as f32 + 1.0) / ramp;
            let want = base_frames[1].xy[2 * i] * factor;
            let got = f1.xy[2 * i];
            assert!(
                (got - want).abs() <= 1e-5 + want.abs() * 1e-3,
                "frame 1 sample {i}: {got} != {want} (factor {factor})"
            );
            let b = base_frames[1].xy[2 * i];
            if b.abs() > 1e-2 {
                let ratio = got / b;
                assert!(
                    ratio <= prev + 1e-3,
                    "the ramp must be monotonic: ratio {ratio} after {prev} at sample {i}"
                );
                prev = ratio;
            }
        }
        // Frame 2: samples 0..80 finish the ramp (scaled), 80.. are exact silence.
        for i in 0..80usize {
            let factor = 1.0 - (400.0 + i as f32 + 1.0) / ramp;
            let want = base_frames[2].xy[2 * i] * factor.max(0.0);
            assert!(
                (f2.xy[2 * i] - want).abs() <= 2e-5 + want.abs() * 1e-3,
                "frame 2 sample {i}: {} != {want}",
                f2.xy[2 * i]
            );
        }
        assert!(
            f2.xy[2 * 80..].iter().all(|v| *v == 0.0),
            "frame 2 tail must be exact silence"
        );
        assert!(
            f3.xy.iter().all(|v| *v == 0.0),
            "frame 3 must be silence while muted"
        );
        assert_eq!(
            runner.frames, 4,
            "the frame counter keeps running while muted"
        );
        assert_eq!(runner.last_frame, 3);
        assert!(runner.muted());

        // Un-mute: ramps back and settles on the exact pre-mute signal.
        runner.set_muted(false);
        let _ = runner.next_frame().expect("frame 4"); // ramp restarts (400 of 480)
        let _ = runner.next_frame().expect("frame 5"); // ramp finishes at sample 80
        let f6 = runner.next_frame().expect("frame 6");
        assert_eq!(
            f6.xy, base_frames[6].xy,
            "un-muting must restore the exact signal after the ramp"
        );
    }

    /// A muted `mix.mute` on the start request starts muted: every sample is silence from
    /// the first frame, with no ramp-in.
    #[test]
    fn muted_start_is_silent_from_the_first_sample() {
        let bed_file = TempWav::new("muted-start");
        write_bed(bed_file.path(), 96_000, 4_000);
        let mut values = base_values();
        values.insert("mix.xfade".into(), 0.5);
        let req = request(values.clone(), Some(file_mix(&bed_file.text(), true)));
        let mut runner = RackRunner::prepare(req, 0).expect("prepare");
        assert!(runner.muted(), "mix.mute seeds the live mute flag");
        for _ in 0..2 {
            let frame = runner.next_frame().expect("frame");
            assert!(
                frame.xy.iter().all(|v| *v == 0.0),
                "a muted start is exact silence from sample 0"
            );
        }
        // The same request with mute false is audible.
        let loud = request(values, Some(file_mix(&bed_file.text(), false)));
        let mut runner = RackRunner::prepare(loud, 0).expect("prepare");
        assert!(!runner.muted());
        let frame = runner.next_frame().expect("frame");
        assert!(frame.xy.iter().any(|v| v.abs() > 1e-6));
    }

    /// Bad starts are refused before any device is touched: a missing bed, an empty
    /// path and a source graph that cannot build.
    #[test]
    fn bad_requests_are_refused_at_prepare() {
        let values = base_values();

        let missing = file_mix("/nonexistent/owb-rack-play-bed.wav", false);
        let err = RackRunner::prepare(request(values.clone(), Some(missing)), 0)
            .err()
            .expect("a missing bed is refused");
        assert!(
            err.contains("owb-rack-play-bed.wav"),
            "the error names the file: {err}"
        );
        assert!(
            err.contains("rack: mix file"),
            "the Rack error style: {err}"
        );

        let empty = owb_project::rack::RackMix {
            source: MixSource::File,
            path: Some("   ".to_string()),
            device: None,
            mute: false,
        };
        let err = RackRunner::prepare(request(values.clone(), Some(empty)), 0)
            .err()
            .expect("an empty path is refused");
        assert!(err.contains("mix file path is empty"), "{err}");

        let mut blank = request(values, None);
        blank.source = RackSource::Text {
            text: "   ".to_string(),
            height: 1.0,
        };
        let err = RackRunner::prepare(blank, 0)
            .err()
            .expect("an empty text source is refused");
        assert!(err.contains("text source is empty"), "{err}");
    }

    /// Issue #39: a 96 kHz request on a 48 kHz device is retargeted before the stream
    /// is built — fs becomes 48 kHz, the budget `N = fs_device / fps` halves with the
    /// rate and the frame rate `fs / n` stays what the request asked for — instead of
    /// a 96 kHz frame the sink would resample behind a 24 kHz anti-alias filter.
    #[test]
    fn rate_fallback_retargets_a_96k_request_to_a_48k_device() {
        // The test request is `N` samples at `FS` Hz: `fps = FS / N`.
        let req = request(base_values(), None);
        assert_eq!(req.fs, FS);
        assert_eq!(frame_samples(&req), N);
        let fps = FS / f64::from(N);

        // Dry mode has no device: nothing is negotiated and the request is untouched.
        let (dry_req, dry_rate) = negotiate_run_rate(
            req.clone(),
            &RackPlayOptions {
                dry: true,
                ..RackPlayOptions::default()
            },
        )
        .expect("dry negotiation");
        assert_eq!(dry_rate, None);
        assert_eq!(dry_req.fs, FS);
        assert_eq!(frame_samples(&dry_req), N);

        // 96 kHz asked for, 48 kHz device (half the rate): same fps, N = fs_device /
        // fps = N / 2.
        let rt = retarget_to_rate(req.clone(), 48_000.0);
        assert_eq!(rt.fs, 48_000.0);
        assert_eq!(frame_samples(&rt), N / 2);
        assert!((rt.fs / f64::from(frame_samples(&rt)) - fps).abs() < 1e-9);

        // A pinned scan.samples is a budget at the requested rate too: rescaled with it.
        let mut pinned = req.clone();
        pinned.values.insert("scan.samples".into(), f64::from(N));
        let rt = retarget_to_rate(pinned, 48_000.0);
        assert_eq!(rt.fs, 48_000.0);
        assert_eq!(registry_value(&rt.values, "scan.samples"), f64::from(N / 2));
        assert_eq!(frame_samples(&rt), N / 2);

        // A device that takes the requested rate leaves the request unchanged.
        let rt = retarget_to_rate(req, FS);
        assert_eq!(rt.fs, FS);
        assert_eq!(frame_samples(&rt), N);
    }

    /// The runner pinned to the negotiated 48 kHz rate builds `N / 2`-sample frames at
    /// the request's fps — the scan's own `n` and `FrameCtx.fs` are the device's, not
    /// 96 kHz — and the status reports the fallback (`requestedFs` `FS`,
    /// `rateFallback` true). An update that still says 96 kHz / `N` is retargeted
    /// again.
    #[test]
    fn runner_pinned_to_a_48k_device_builds_device_rate_frames_and_reports_it() {
        let req = request(base_values(), None);
        let fps = FS / f64::from(N);
        let mut runner = RackRunner::prepare_at(req.clone(), 0, None, None, None, Some(48_000.0))
            .expect("the pinned run prepares");
        assert_eq!(runner.fs, 48_000.0);
        assert_eq!(runner.n, N / 2);
        assert_eq!(runner.requested_fs, FS);
        assert!((runner.fps() - fps).abs() < 1e-9);
        assert!(runner.rate_fallback());

        let frame = runner.next_frame().expect("frame 0 renders");
        assert_eq!(frame.n, N / 2, "the scan built the device-rate budget");
        let status = runner_status(
            &runner,
            true,
            false,
            Some("dev".into()),
            SinkTelemetry::default(),
            None,
        );
        assert_eq!(status.fs, 48_000.0);
        assert_eq!(status.n, N / 2);
        assert_eq!(status.requested_fs, FS);
        assert!(status.rate_fallback);
        assert!((status.fps - fps).abs() < 1e-9);

        // An update still carrying 96 kHz / `N` stays at the device rate.
        let mut edited = req;
        edited.values.insert("xform.tx".into(), 0.25);
        runner.update(edited).expect("the update is adopted");
        assert_eq!(runner.fs, 48_000.0);
        assert_eq!(runner.n, N / 2);
        let frame = runner.next_frame().expect("frame 1 renders");
        assert_eq!(frame.n, N / 2);

        // A run at the requested rate is not a fallback.
        let at_rate =
            RackRunner::prepare_at(request(base_values(), None), 0, None, None, None, Some(FS))
                .expect("the 96 kHz run prepares");
        assert!(!at_rate.rate_fallback());
        let status = runner_status(&at_rate, true, false, None, SinkTelemetry::default(), None);
        assert_eq!(status.requested_fs, FS);
        assert!(!status.rate_fallback);
        assert_eq!(status.n, N);
    }

    /// The dry thread end to end: start from a frame, update mid-run, mute/un-mute, stop
    /// cleanly, restart; a refused start leaves nothing running.
    #[test]
    fn dry_thread_starts_updates_mutes_and_stops_cleanly() {
        let handle = RackPlayHandle::new();
        let values = base_values();
        let req = request(values.clone(), None);
        let options = RackPlayOptions {
            dry: true,
            from_frame: Some(10),
            ..RackPlayOptions::default()
        };
        let startup = handle.start(req.clone(), options).expect("dry start");
        assert!(startup.running);
        assert!(startup.dry);
        assert!(!startup.muted);
        assert_eq!(
            startup.frame, 10,
            "the start frame is the run's first frame"
        );
        assert_eq!(startup.frames, 0);
        assert_eq!(startup.fs, FS);
        assert_eq!(startup.n, N);
        assert!((startup.fps - FS / f64::from(N)).abs() < 1e-9);
        assert_eq!(startup.device, None, "dry mode has no device");
        assert_eq!(startup.mix.source, "none");
        assert_eq!(startup.mix.law, "smooth");

        // Wait for a few frames (the dry loop is paced at the frame rate).
        let mut status = handle.status();
        for _ in 0..400 {
            if status.frames >= 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
            status = handle.status();
        }
        assert!(
            status.frames >= 3,
            "the dry thread produced {} frames",
            status.frames
        );
        assert!(status.running);
        assert_eq!(status.frame, 10 + status.frames - 1);
        assert!(status.error.is_none());

        // Update mid-run: swap the snapshot for the next frame boundary.
        let mut hi = values.clone();
        hi.insert("mix.xfade".into(), 1.0);
        let updated = handle.update(request(hi, None));
        assert!(updated.running, "update does not stop the run");

        // Mute: the flag reports immediately and the loop keeps running.
        let muted = handle.set_muted(true);
        assert!(muted.muted);
        let frames_before = handle.status().frames;
        let mut status = handle.status();
        for _ in 0..400 {
            if status.frames >= frames_before + 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
            status = handle.status();
        }
        assert!(status.running, "mute does not stop the loop");
        assert!(status.muted, "the status stays muted");
        assert!(
            status.frames > frames_before,
            "the frame counter keeps rising"
        );
        assert!(status.error.is_none());

        let final_status = handle.stop();
        assert!(!final_status.running);
        assert!(final_status.error.is_none(), "a stop is clean");
        assert!(final_status.frames > frames_before);
        assert!(
            !handle.status().running,
            "rack_play_status agrees the run ended"
        );

        // A muted request seeds the flag; a second run starts from its own frame.
        let muted_req = request(
            values.clone(),
            Some(owb_project::rack::RackMix {
                source: MixSource::None,
                path: None,
                device: None,
                mute: true,
            }),
        );
        let again = handle
            .start(
                muted_req,
                RackPlayOptions {
                    dry: true,
                    ..RackPlayOptions::default()
                },
            )
            .expect("a stopped player can start again");
        assert!(again.running);
        assert!(again.muted, "mix.mute on the request starts the run muted");
        assert_eq!(again.frame, 0);
        assert_eq!(again.frames, 0);
        assert!(handle.set_muted(false).muted == false);
        handle.stop();

        // A refused start (bad bed) leaves no run behind and returns the error.
        let bad_req = request(
            values.clone(),
            Some(file_mix("/nonexistent/owb-rack-play-nope.wav", false)),
        );
        let err = handle
            .start(
                bad_req,
                RackPlayOptions {
                    dry: true,
                    ..RackPlayOptions::default()
                },
            )
            .expect_err("a missing bed refuses the start");
        assert!(err.contains("owb-rack-play-nope.wav"), "{err}");
        assert!(!handle.status().running, "a refused start leaves no run");

        // A refused device: named in the error, nothing started.
        let err = handle
            .start(
                req,
                RackPlayOptions {
                    device: Some("owb-no-such-output-device".to_string()),
                    ..RackPlayOptions::default()
                },
            )
            .expect_err("an unknown device refuses the start");
        assert!(
            err.contains("owb-no-such-output-device"),
            "the refusal names the device: {err}"
        );
        assert!(err.contains("rack:"), "the Rack error style: {err}");
        assert!(!handle.status().running);
    }

    /// The live state (mixer gains, law, bed path and the live mute flag) survives the
    /// `.osc` document round-trip through `osc_save` / `osc_open`.
    #[test]
    fn osc_save_open_round_trips_the_play_state() {
        use owb_project::osc::{MixLaw, OscMix, Oscillation};

        let bed_file = TempWav::new("osc-roundtrip");
        write_bed(bed_file.path(), 96_000, 4_000);
        let mut values = base_values();
        values.insert("mix.gain_a".into(), 0.0);
        values.insert("mix.gain_b".into(), -1.9);
        values.insert("mix.xfade".into(), 0.25);
        values.insert("mix.law".into(), 1.0);
        let req = request(values, Some(file_mix(&bed_file.text(), true)));
        let runner = RackRunner::prepare(req.clone(), 0).expect("prepare");
        let status = runner_status(&runner, true, true, None, SinkTelemetry::default(), None);
        assert!(status.muted);
        let echo = status.mix.clone();
        let law = match echo.law.as_str() {
            "linear" => MixLaw::Linear,
            "equal_power" => MixLaw::EqualPower,
            _ => MixLaw::Smooth,
        };
        assert_eq!(
            law,
            MixLaw::EqualPower,
            "the play state's law reaches the file"
        );

        let mut osc = Oscillation::new("intro", rack_graph(&req).expect("graph"));
        osc.mix = Some(OscMix {
            source: MixSource::File,
            path: echo.file.clone(),
            device: echo.device.clone(),
            law,
            gain_a: echo.gain_a,
            gain_b: echo.gain_b,
            xfade: echo.xfade,
            mute: status.muted,
        });

        let dir =
            std::env::temp_dir().join(format!("owb-gui-rack-play-osc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("intro.osc");
        let path = path.to_str().expect("utf-8 path").to_string();
        crate::osc_save(path.clone(), osc.clone()).expect("osc_save writes");
        let opened = crate::osc_open(path).expect("osc_open reads");
        let mix = opened.mix.expect("the mix block round-trips");
        assert_eq!(mix.source, MixSource::File);
        assert_eq!(mix.path, echo.file);
        assert_eq!(mix.law, MixLaw::EqualPower);
        assert!((mix.gain_b + 1.9).abs() < 1e-9);
        assert!((mix.xfade - 0.25).abs() < 1e-9);
        assert!(mix.mute, "the live mute flag round-trips");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `RackMix` with `source = stream` and an optional device id.
    fn stream_mix(device: Option<&str>, mute: bool) -> owb_project::rack::RackMix {
        owb_project::rack::RackMix {
            source: MixSource::Stream,
            path: None,
            device: device.map(str::to_string),
            mute,
        }
    }

    /// The scripted capture at 96 kHz stereo for a stream-source run.
    fn scripted_capture() -> (
        owb_audio::capture::CaptureSource,
        owb_audio::capture::CaptureProducer,
    ) {
        owb_audio::capture::CaptureSource::scripted(96_000, 2, FS).expect("scripted capture")
    }

    /// Channel B from a capture stream: with the fader at B only (`xfade = 1`, linear law,
    /// 0 dB) the frame is the captured stereo slice sample for sample (the generator is
    /// gained to zero by `a = 0`); at `xfade = 0` the capture is silent and the frame is
    /// the generator alone. The post-mix frame also reaches the live-frame slot the
    /// preview thread reads.
    #[test]
    fn stream_capture_mixes_channel_b_and_publishes_the_live_frame() {
        let mut values = base_values();
        values.insert("mix.gain_a".into(), 0.0);
        values.insert("mix.gain_b".into(), 0.0);
        values.insert("mix.xfade".into(), 1.0);
        values.insert("mix.law".into(), 0.0); // linear: a = 1 - x, b = x
        let request_stream = request(values.clone(), Some(stream_mix(None, false)));

        let (capture, mut prod) = scripted_capture();
        let live = FrameBus::new();
        let mut runner = RackRunner::prepare_with_capture(
            request_stream.clone(),
            0,
            Some(capture),
            Some(live.clone()),
        )
        .expect("the scripted stream run prepares");

        // Frame 0: push exactly one frame (N stereo pairs) of captured audio.
        let block: Vec<f32> = (0..N as usize)
            .flat_map(|i| {
                let v = (i as f32) / 1000.0 - 0.2;
                [v, -v]
            })
            .collect();
        assert_eq!(
            prod.push_block(&block),
            0,
            "the ring has room for one frame"
        );
        let f0 = runner.next_frame().expect("frame 0 renders");
        assert_eq!(
            f0.xy, block,
            "xfade = 1 (channel B only): the frame is the captured stereo slice"
        );

        // The frame bus carries the mixed frame the sink gets: same samples, the gains
        // echo the ramp settled on (B only: shape 0, music 1) and the frame's beat.
        let published = live.latest().expect("the runner publishes the mixed frame");
        assert_eq!(published.frame, 0);
        assert_eq!(published.n, N);
        assert_eq!(published.seq, 1);
        assert_eq!(published.xy, f0.xy);
        assert_eq!(published.gains, [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(published.beat, 0.0);

        // Frame 1 with nothing pushed: the capture is dry → the mixer output is silence
        // (B only) and the runner reports the underrun in its capture status.
        let f1 = runner.next_frame().expect("frame 1 renders");
        assert!(
            f1.xy.iter().all(|v| *v == 0.0),
            "a starved stream with B only is silence"
        );
        let status = runner_status(&runner, true, true, None, SinkTelemetry::default(), None);
        assert_eq!(status.mix.source, "stream");
        assert_eq!(status.mix.device_rate, Some(96_000));
        assert_eq!(status.mix.device_channels, Some(2));
        assert!(
            status.mix.underruns >= u64::from(N),
            "the dry frame is counted as underrun: {}",
            status.mix.underruns
        );

        // xfade = 0: the fader sends channel A only — identical to a no-mixer request on
        // the same values with the fader at zero (channel B present but unheard).
        let mut values_a = values.clone();
        values_a.insert("mix.xfade".into(), 0.0);
        let req_a = request(values_a, Some(stream_mix(None, false)));
        let (capture_a, _prod_a) = scripted_capture();
        let mut runner_a =
            RackRunner::prepare_with_capture(req_a, 0, Some(capture_a), None).expect("prepare");
        let plain_req = request(base_values(), None);
        let mut plain = RackRunner::prepare(plain_req, 0).expect("prepare the no-mixer run");
        // The gains at 0 dB / xfade 0 with a present channel B are the identity too.
        assert_eq!(
            runner_a.next_frame().expect("frame 0").xy,
            plain.next_frame().expect("frame 0").xy,
            "xfade = 0 leaves channel A untouched"
        );
    }

    /// A `source = stream` snapshot whose device is missing falls back to the default
    /// input with the D7 note; when the host has no input at all the refusal names both.
    #[test]
    fn missing_stream_device_falls_back_to_the_default_input_with_a_note() {
        match open_capture(Some("owb-no-such-input-device"), FS) {
            Ok((capture, note)) => {
                let note = note.expect("the fallback carries the D7 note");
                assert!(
                    note.contains("saved device not found"),
                    "the note explains the fallback: {note}"
                );
                assert!(
                    note.contains("using default input"),
                    "the note names the fallback: {note}"
                );
                assert_eq!(capture.requested_device(), None, "opened the default input");
            }
            Err(err) => {
                assert!(
                    err.contains("owb-no-such-input-device") && err.contains("not found"),
                    "the refusal names the saved device: {err}"
                );
                assert!(
                    err.contains("default input"),
                    "the refusal names the failed fallback: {err}"
                );
            }
        }
    }

    /// Switching a live run away from `stream` releases the capture and returns to the
    /// generator (the injected scripted capture stays attached only for the locked test
    /// source); switching back reuses it.
    #[test]
    fn update_from_stream_to_none_clears_the_capture_status() {
        let mut values = base_values();
        values.insert("mix.xfade".into(), 1.0);
        values.insert("mix.law".into(), 0.0);
        let req_stream = request(values.clone(), Some(stream_mix(None, false)));
        let (capture, _prod) = scripted_capture();
        let mut runner =
            RackRunner::prepare_with_capture(req_stream, 0, Some(capture), None).expect("prepare");
        let _ = runner.next_frame().expect("frame 0");
        assert!(runner.capture.is_some());

        let req_none = request(values, None);
        runner.update(req_none).expect("the update is adopted");
        assert_eq!(runner.source, MixSource::None);
        let status = runner_status(&runner, true, true, None, SinkTelemetry::default(), None);
        assert_eq!(status.mix.source, "none");
        assert_eq!(status.mix.underruns, 0, "no capture is open any more");
        assert!(status.mix.device_rate.is_none());
    }

    /// A bound CC drives the played frame: `xform.tx` at CC 127 renders the same frame
    /// as the offline path with the parameter at its maximum, and a CC bound to
    /// `mix.gain_a` moves the mixer gain target through the existing ramp.
    #[test]
    fn cc_bindings_drive_the_played_frame_and_the_mixer_ramp() {
        use owb_control::midi::MidiMsg;
        use owb_project::CcBinding;

        let cc = crate::CcRuntime::new();
        cc.set_bindings(vec![CcBinding::new(74, "xform.tx")])
            .expect("bindings validate");
        cc.tap().absorb(&MidiMsg::ControlChange {
            channel: 0,
            cc: 74,
            value: 127,
        });

        let values = base_values();
        let req = request(values.clone(), None);
        let mut runner =
            RackRunner::prepare_with_cc(req.clone(), 0, Some(cc.clone())).expect("the run prepares");
        let frame = runner.next_frame().expect("frame 0 renders");

        let spec = owb_params::table::registry()
            .get("xform.tx")
            .expect("the xform.tx spec");
        let mut overridden = values.clone();
        overridden.insert("xform.tx".to_string(), owb_params::resolve(spec, spec.max));
        let want_req = request(overridden, None);
        let graph = rack_graph(&want_req).expect("the reference graph builds");
        let n = frame_samples(&want_req);
        let mut plan = graph
            .compile(&Registry::builtin())
            .expect("the reference graph compiles");
        let mut want = plan
            .eval_frame(&FrameCtx::new(0, n, want_req.fs))
            .expect("the reference frame evaluates");
        mix_into(&mut want.xy, &[], mix_gains(&want_req.values, false));
        assert_eq!(
            frame.xy, want.xy,
            "the CC-bound value must reach the played samples"
        );

        // A CC bound to a mixer id moves the gain target (the 5 ms ramp retargets).
        let cc = crate::CcRuntime::new();
        cc.set_bindings(vec![CcBinding::new(75, "mix.gain_a")])
            .expect("bindings validate");
        let mut runner =
            RackRunner::prepare_with_cc(req.clone(), 0, Some(cc.clone())).expect("prepares");
        let before = runner.target_gains();
        cc.tap().absorb(&MidiMsg::ControlChange {
            channel: 0,
            cc: 75,
            value: 127,
        });
        runner.next_frame().expect("the frame renders");
        let after = runner.target_gains();
        assert!(
            after.shape[0] > before.shape[0] + 0.5,
            "CC 127 on mix.gain_a must raise the shape gain: {} -> {}",
            before.shape[0],
            after.shape[0]
        );
        assert!(
            runner.gains.target() != before,
            "the gain target change goes through the ramp (not a second smoother)"
        );
    }

    /// The Rack's audio-tap modulators (`RackRequest::tap_modulators`) read channel B,
    /// pre-mix: one tap frame per video frame latches `Layer::Track` values over the
    /// registry values before the graph is built, and the rendered frame is the graph built
    /// with the latched value.
    #[test]
    fn tap_modulators_drive_the_played_frame_from_the_bed() {
        let bed_file = TempWav::new("tapmod");
        write_bed(bed_file.path(), FS as u32, 4_000);
        let path = bed_file.text();
        let bed = MusicBed::load(Path::new(&path), FS).expect("the bed loads");

        let mut req = request(base_values(), Some(file_mix(&path, false)));
        req.tap_modulators = vec![TapModulator {
            target: "xform.tx".into(),
            feature: owb_project::TapFeature::Level,
            amount: 1.0,
            offset: 0.0,
        }];
        let mut runner = RackRunner::prepare(req.clone(), 0).expect("the run prepares");
        let frame = runner.next_frame().expect("frame 0 renders");

        // Frame 0's bed slice was tapped and latched before the graph was built, so the
        // played frame uses the level-mapped `xform.tx`, not the document's default.
        let latched = *runner
            .tap_values
            .get("xform.tx")
            .expect("the tap latched xform.tx");
        let spec = owb_params::table::registry()
            .get("xform.tx")
            .expect("the xform.tx spec");
        assert!(
            latched > spec.min && latched < spec.max,
            "the bed's level maps inside the spec range: {latched}"
        );
        assert_ne!(latched, base_values()["xform.tx"]);

        let mut want_req = req.clone();
        want_req.values.insert("xform.tx".to_string(), latched);
        let want = offline_frame(&want_req, &bed, false);
        assert_eq!(
            frame.xy, want.xy,
            "the latched tap value must reach the played samples"
        );

        // Without the modulators the same snapshot plays the unmodulated document frame.
        let mut plain = req.clone();
        plain.tap_modulators.clear();
        let mut plain_runner = RackRunner::prepare(plain, 0).expect("the plain run prepares");
        let base = plain_runner.next_frame().expect("frame 0 renders");
        assert_ne!(base.xy, frame.xy, "the tap modulator changed the picture");

        // The CC automation layer still sits above the latch: a CC bound to the same id
        // wins on the next frame.
        let cc = crate::CcRuntime::new();
        cc.set_bindings(vec![owb_project::CcBinding::new(74, "xform.tx")])
            .expect("the binding validates");
        cc.tap().absorb(&owb_control::midi::MidiMsg::ControlChange {
            channel: 0,
            cc: 74,
            value: 127,
        });
        let mut runner =
            RackRunner::prepare_with_cc(req.clone(), 0, Some(cc)).expect("the run prepares");
        runner.next_frame().expect("frame 0 renders");
        assert_eq!(
            runner.values_eff.get("xform.tx").copied(),
            Some(owb_params::resolve(spec, spec.max)),
            "CC (Automation) wins over the Track latch"
        );
    }

    /// The bus the play thread publishes on: the newest block is what the preview
    /// reads, each frame carries its own seq, and clearing on stop leaves nothing to draw
    /// while the next run continues the seq (issue #36).
    #[test]
    fn frame_bus_keeps_the_newest_block_and_clear_ends_the_run() {
        let bus = FrameBus::new();
        assert!(bus.latest().is_none());
        bus.publish(FrameBlock::new(
            0,
            2,
            96_000.0,
            vec![0.1, 0.2, 0.3, 0.4],
            [1.0, 1.0, 0.0, 0.0],
            0.0,
        ));
        bus.publish(FrameBlock::new(
            1,
            2,
            96_000.0,
            vec![0.5, 0.6, 0.7, 0.8],
            [1.0, 1.0, 0.0, 0.0],
            0.25,
        ));
        let latest = bus.latest().expect("a published frame");
        assert_eq!(latest.frame, 1);
        assert_eq!(latest.seq, 2);
        assert_eq!(latest.n, 2);
        assert_eq!(latest.xy, vec![0.5, 0.6, 0.7, 0.8]);
        let first = bus
            .next_after(0)
            .expect("the first block is still in the window");
        assert_eq!(first.frame, 0);
        bus.clear();
        assert!(bus.latest().is_none());
        let again = bus.publish(FrameBlock::new(
            0,
            2,
            96_000.0,
            vec![0.0; 4],
            [1.0, 1.0, 0.0, 0.0],
            0.0,
        ));
        assert_eq!(again.seq, 3, "the seq is not recycled across runs");
    }

    /// The live ring is sized from the frame, not the 682.7 ms library default: 4
    /// frames of capacity (floored at 4096 frames for a 2048-frame device period),
    /// so a frame always fits twice over and the capacity can never be the latency.
    #[test]
    fn rack_ring_ms_fits_a_frame_and_the_fill() {
        for fs in [44_100.0, 48_000.0, 96_000.0] {
            for n in [512u32, 1024, 1600, 4096] {
                let ms = rack_ring_ms(n, fs);
                let frames = ms / 1000.0 * fs;
                let want = (4.0 * f64::from(n)).max(4096.0);
                assert!(
                    (frames - want).abs() < 1e-6,
                    "n {n} fs {fs}: {frames} frames, want {want}"
                );
                // two whole frames of the run always fit (write is all-or-nothing)
                assert!(frames >= 2.0 * f64::from(n), "n {n} fs {fs}: {frames} frames");
                // and the ring is a few frames at most, never the 682.7 ms default
                assert!(ms < 400.0, "n {n} fs {fs}: {ms} ms");
            }
        }
        // the 60 fps / 96 kHz case: 1600 samples -> 66.7 ms of ring, not 682.7;
        // a small frame hits the 4096-frame floor (42.7 ms at 96 kHz).
        assert!((rack_ring_ms(1600, 96_000.0) - 66.67).abs() < 0.01);
        assert!((rack_ring_ms(512, 96_000.0) - 42.67).abs() < 0.01);
    }

    /// The fill target is 2 frames of the run, raised to one device callback block
    /// when the block is larger, and never below the frame itself (the wait must
    /// terminate: a target under `need` is unreachable). Both arguments are ring
    /// slots: `need = slots_for(n)`, `block_slots = block_frames() * 2`.
    #[test]
    fn fill_target_is_two_frames_or_one_block() {
        // need = slots_for(n) = 2n without a rate fallback
        assert_eq!(fill_target_slots(3200, 0), 6400); // 2 frames of 1600 samples
        assert_eq!(fill_target_slots(3200, 1024), 6400); // a 512-frame block -> 1024 slots
        assert_eq!(fill_target_slots(3200, 4096), 6400); // a 2048-frame block -> 4096 slots
        assert_eq!(fill_target_slots(1024, 4096), 4096); // a 2048-frame block beats 2 frames
        assert_eq!(fill_target_slots(1024, 0), 2048); // 2 frames of 256 samples
        assert_eq!(fill_target_slots(50, 10), 100);
        assert!(fill_target_slots(1, 0) >= 1);
    }

    /// The dry sink has no device term and no fill: both figures read 0.
    #[test]
    fn dry_sink_reports_zero_latency() {
        let mut sink = RackSink::Dry(NullSink::default());
        if let RackSink::Dry(s) = &mut sink {
            s.open(96_000.0, 2).expect("null sink opens");
        }
        assert_eq!(sink.buffered_ms(), 0.0);
        assert_eq!(sink.latency_ms(), 0.0);
    }
}
