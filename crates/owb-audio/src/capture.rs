//! Audio **input** capture: the mixer's channel-B stream source (`docs/rack-mixer.md`
//! §2.3, slice 3 — issue #11).
//!
//! [`CaptureSource::open`] opens a cpal input device (a sound card's capture endpoint, or
//! a loopback device: on Windows any WASAPI *output* endpoint opened as input captures
//! itself; on macOS cpal builds a loopback aggregate; on Linux/PipeWire the DAW's output
//! monitor is an ordinary capture device). The device callback converts its native
//! format to stereo f32 frames (`1` channel duplicated to L/R, `2` channels straight,
//! more than two → the first two; integer formats normalised by cpal's `FromSample`,
//! non-finite samples → 0) and pushes them into an SPSC ring ([`rtrb`], the
//! [`crate::cpal_sink::CpalSink`] ring pattern) sized to ~40 ms. The callback never
//! blocks and never allocates; when the ring is full the incoming frames are dropped and
//! counted (`overrun`).
//!
//! The stream stays stopped until the read side actually wants audio: `open` builds the
//! device stream and the first [`CaptureSource::read`] (or an explicit
//! [`CaptureSource::start`]) starts it (issue #68). Starting at `open` let the ring fill
//! and overflow during the rest of run set-up (the output device can take ~100 ms to
//! open), so thousands of frames were dropped before the first read and the converted
//! backlog left behind sat as permanent latency.
//!
//! The read side ([`CaptureSource::read`], once per mixer frame) drains the ring at the
//! stream rate: a device that does not run at the requested rate is converted through
//! the stereo-linked [`StereoResampler`] (one kernel for both channels — the
//! [`crate::music::MusicBed`] rule), so every mixer surface sees the stream rate. The
//! converter is primed with its kernel half-width of silence so the first real block
//! produces its full output count (the lookahead is converter latency, not a dropout).
//! A live stream also primes its buffer at start-up: reads until one frame plus one
//! callback block's worth of audio is buffered play start-up silence that is not
//! counted as an underrun, so the read cadence and the device's callback blocks cannot
//! starve the stream. After that a shortage zero-fills and is counted (`underrun`). The
//! status readout ([`CaptureSource::status`]) carries the device identity, its native
//! rate/channels, the ring fill in milliseconds and the running dropout counters.
//!
//! This is a monitor-grade path: the capture runs on its own device clock with a ~40 ms
//! buffer, so drift shows up as the occasional counted dropout, not as a glitch.
//! Sample-locked DAW integration is out of scope; the capture is monitor-grade by
//! design.
//!
//! This module has no hardware in its unit tests: [`CaptureSource::scripted`] hands back
//! a [`CaptureProducer`] that pushes device-rate blocks through the very same conversion
//! path the cpal callback runs, so the channel mapping, the resampler, the ring
//! accounting and the read API are all exercised on a device-less host.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, Device, FromSample, Host, SampleFormat, SizedSample, StreamConfig,
    SupportedStreamConfig,
};
use owb_dsp::resample::StereoResampler;

/// Default ring capacity, milliseconds of stereo audio at the device rate (~40 ms:
/// long enough to ride out a render hiccup, short enough that a stall is audible as a
/// counted dropout rather than a growing latency).
pub const DEFAULT_RING_MS: f64 = 40.0;

/// Longest a live stream stays in start-up priming: if the device delivers nothing usable
/// within this window, reads fall back to normal underrun counting instead of hiding a
/// stalled device behind start-up silence.
const PRIME_TIMEOUT: Duration = Duration::from_secs(1);

/// What kind of endpoint a device id names: a real capture device, or an output
/// endpoint captured through the host's loopback path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    /// A capture endpoint (`kind: "input"`).
    Input,
    /// An output endpoint captured in loopback mode (`kind: "loopback"`): Windows
    /// WASAPI output endpoints, macOS output devices (cpal builds a loopback aggregate).
    Loopback,
}

impl InputKind {
    /// The wire name (`"input"` | `"loopback"`).
    pub fn as_str(self) -> &'static str {
        match self {
            InputKind::Input => "input",
            InputKind::Loopback => "loopback",
        }
    }
}

impl fmt::Display for InputKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Description of one capture device, as listed by [`input_devices`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputDevice {
    /// Host-local cpal device id (`alsa:hw:1,0` style); pass to [`CaptureSource::open`].
    pub id: String,
    /// Human-readable device name.
    pub name: String,
    /// A capture endpoint or a loopback endpoint.
    pub kind: InputKind,
    /// True for the host's default device of that kind (default input for `Input`,
    /// default output for `Loopback`).
    pub is_default: bool,
}

/// What one [`CaptureSource::read`] did: how many stereo frames were filled, how many
/// had to be zero-filled (ring dry), and how many frames the producer dropped since
/// the previous read (ring full). Counts are in stereo frames at the stream rate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureRead {
    /// Stereo frames written into the output slice (`0..=out.len() / 2`).
    pub filled: u32,
    /// Stereo frames zero-filled because the ring (and converter buffer) ran dry.
    pub underrun: u32,
    /// Stereo frames dropped by a full ring since the previous read (delta).
    pub overrun: u32,
}

/// The capture stream's status, as [`CaptureSource::status`] reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureStatus {
    /// Opened device name.
    pub device: String,
    /// Opened device id.
    pub device_id: String,
    /// The device's native sample rate, Hz.
    pub device_rate: u32,
    /// The device's native channel count.
    pub channels: u16,
    /// The stream rate the read side delivers, Hz.
    pub fs: f64,
    /// True when the device rate differs from `fs` and the stereo-linked resampler is
    /// in the path.
    pub resampled: bool,
    /// Ring capacity in samples (interleaved stereo at the device rate).
    pub ring_capacity_samples: usize,
    /// Buffered audio in milliseconds (ring fill + converted backlog, at `fs`).
    pub buffered_ms: f64,
    /// Stereo frames zero-filled by `read` since the capture opened.
    pub underruns: u64,
    /// Stereo frames the producer dropped because the ring was full, since it opened.
    pub overruns: u64,
    /// Device callbacks seen (0 for a scripted source).
    pub callbacks: u64,
    /// Last stream error reported by the host, if any.
    pub error: Option<String>,
}

/// Counters shared between the device callback and the read side.
#[derive(Default)]
struct CaptureStats {
    callbacks: AtomicU64,
    pushed_frames: AtomicU64,
    /// Stereo frames dropped because the ring was full (overflow).
    overrun_frames: AtomicU64,
    stream_errors: AtomicU64,
}

/// cpal-backed capture stream feeding a stereo ring at the device rate.
///
/// Created by [`CaptureSource::open`] (a real device) or [`CaptureSource::scripted`]
/// (no hardware: the read side plus a [`CaptureProducer`] the test drives).
pub struct CaptureSource {
    /// The live input stream; `None` for a scripted source or after `close`.
    stream: Option<cpal::Stream>,
    /// Consumer side of the ring (interleaved stereo at the device rate).
    consumer: Option<rtrb::Consumer<f32>>,
    stats: Arc<CaptureStats>,
    last_error: Arc<Mutex<Option<String>>>,
    device_name: String,
    device_id_active: String,
    device_rate: u32,
    channels: u16,
    /// The stream rate the read side delivers.
    fs: f64,
    /// The device id the caller asked for (trimmed; `None` = default input).
    requested_device: Option<String>,
    ring_capacity_samples: usize,
    /// Producer-side-of-the-read converter when the device rate differs from `fs`.
    resampler: Option<StereoResampler>,
    /// Staging: device-rate stereo frames drained from the ring, awaiting conversion.
    raw: Vec<f32>,
    /// Converted stereo frames at `fs` not yet handed to a `read` caller.
    conv: Vec<f32>,
    /// Stereo frames zero-filled by `read` since open.
    underruns: u64,
    /// Producer drop count (frames) last observed by `read`.
    overrun_seen: u64,
    /// True once the cpal stream has been started (`start` / first `read`); scripted
    /// sources start already running.
    started: bool,
    /// True while a live stream is still building its start-up cushion. Reads during
    /// priming play silence and do not consume buffered audio, and their shortfall is
    /// not counted as an underrun.
    priming: bool,
    /// When priming began (bounds it to [`PRIME_TIMEOUT`]).
    priming_since: Option<Instant>,
    open: bool,
}

impl fmt::Debug for CaptureSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaptureSource")
            .field("device", &self.device_name)
            .field("device_id", &self.device_id_active)
            .field("device_rate", &self.device_rate)
            .field("channels", &self.channels)
            .field("fs", &self.fs)
            .field("resampled", &self.resampler.is_some())
            .field("open", &self.open)
            .finish()
    }
}

/// The producer side of a scripted capture: tests push device-rate blocks through the
/// exact conversion path the cpal callback runs (channel mapping, format conversion,
/// atomic stereo frames into the ring).
pub struct CaptureProducer {
    producer: rtrb::Producer<f32>,
    stats: Arc<CaptureStats>,
    channels: u16,
}

impl CaptureProducer {
    /// The channel count the producer maps to stereo (1 duplicated, 2 straight, >2: the
    /// first two).
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Push one callback block of interleaved device-rate samples in format `T` —
    /// the same conversion the device callback applies: 1 channel duplicates to L/R,
    /// 2 map straight, more than 2 take the first two; integer samples are normalised
    /// through cpal's `FromSample`, non-finite samples read as 0. A frame that does not
    /// fit in the ring is dropped whole and counted (never half a stereo frame).
    /// Returns the number of frames dropped.
    pub fn push_block<T>(&mut self, data: &[T]) -> usize
    where
        T: SizedSample,
        f32: FromSample<T>,
    {
        push_callback_block(data, self.channels, &mut self.producer, &self.stats)
    }
}

/// Convert one interleaved callback block to stereo f32 and push it into the ring.
///
/// Frames are pushed atomically (a frame needs two free slots; `rtrb::Producer::slots`
/// is checked first) so the ring never holds half a stereo pair. A frame that does not
/// fit is dropped and counted in `overrun_frames`. Returns the number of frames dropped.
fn push_callback_block<T>(
    data: &[T],
    channels: u16,
    producer: &mut rtrb::Producer<f32>,
    stats: &CaptureStats,
) -> usize
where
    T: SizedSample,
    f32: FromSample<T>,
{
    stats.callbacks.fetch_add(1, Ordering::Relaxed);
    let ch = channels.max(1) as usize;
    let frames = data.len() / ch;
    let mut pushed = 0u64;
    let mut dropped = 0usize;
    for frame in data.chunks_exact(ch).take(frames) {
        let l: f32 = frame[0].to_sample();
        let l = finite_f32(l);
        let r = if ch == 1 {
            l
        } else {
            finite_f32(frame[1].to_sample::<f32>())
        };
        if producer.slots() >= 2 {
            // Both pushes succeed: two slots were free a moment ago and this is the
            // only producer. (The consumer freeing more only adds room.)
            let _ = producer.push(l);
            let _ = producer.push(r);
            pushed += 1;
        } else {
            dropped += 1;
        }
    }
    if pushed > 0 {
        stats.pushed_frames.fetch_add(pushed, Ordering::Relaxed);
    }
    if dropped > 0 {
        stats
            .overrun_frames
            .fetch_add(dropped as u64, Ordering::Relaxed);
    }
    dropped
}

#[inline]
fn finite_f32(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

/// Stereo-linked converter `device_rate` → `dst_rate`, primed with `half` frames of
/// silence so the kernel's look-ahead is already in its history. Without the priming the
/// first read of a rate-matched stream came up `2 * half` output frames short (the
/// converter withholds outputs whose future taps do not exist yet) and the read side
/// counted that converter latency as an underrun (issue #68).
fn primed_resampler(device_rate: u32, dst_rate: u32) -> Option<StereoResampler> {
    let mut rs = StereoResampler::new(device_rate, dst_rate)?;
    let zeros = vec![0.0f32; 2 * rs.half()];
    let mut discard = Vec::new();
    rs.process(&zeros, &mut discard);
    Some(rs)
}

/// Extra output frames the live start-up priming holds back so a read that catches only
/// one device callback block cannot run the buffer dry: one block's worth, and at least
/// the part of a frame a single-block read interval is short of (issue #68).
fn startup_cushion(frames: usize, block_out: usize) -> usize {
    if block_out == 0 {
        frames
    } else {
        block_out.max(frames.saturating_sub(block_out))
    }
}

/// `rate` as a whole number of Hz, or an error naming the value.
fn whole_rate(rate: f64, what: &str) -> Result<u32, String> {
    let rounded = rate.round();
    if !rate.is_finite() || rate <= 0.0 {
        return Err(format!(
            "rack: {what} must be finite and positive, got {rate}"
        ));
    }
    if (rounded - rate).abs() > 1.0e-6 || rounded > u32::MAX as f64 {
        return Err(format!(
            "rack: {what} must be a whole number of Hz, got {rate}"
        ));
    }
    Ok(rounded as u32)
}

/// Pick the device for `want`: `None` → the host's default input; `Some(id)` → the
/// device matching that id (or name). A device that only plays back is accepted as a
/// loopback source on the hosts cpal supports it on (Windows WASAPI, macOS).
fn pick_input_device(host: &Host, want: Option<&str>) -> Result<(Device, InputKind), String> {
    let loopback_supported = cfg!(any(windows, target_os = "macos"));
    if let Some(want) = want {
        let mut available: Vec<String> = Vec::new();
        if let Ok(devices) = host.devices() {
            for dev in devices {
                let id = dev.id().map(|i| i.to_string()).unwrap_or_default();
                let is_input = dev.supports_input();
                let is_loopback = !is_input && loopback_supported && dev.supports_output();
                if !is_input && !is_loopback {
                    continue;
                }
                if id == want || dev.to_string() == want {
                    let kind = if is_input {
                        InputKind::Input
                    } else {
                        InputKind::Loopback
                    };
                    return Ok((dev, kind));
                }
                available.push(if id.is_empty() {
                    dev.to_string()
                } else {
                    format!("{id} ({})", dev)
                });
            }
        }
        let listed = if available.is_empty() {
            "the host reports no input devices".to_string()
        } else {
            format!("available: {}", available.join(", "))
        };
        return Err(format!("rack: input device {want} not found; {listed}"));
    }
    let dev = host
        .default_input_device()
        .ok_or_else(|| "rack: no default input device (the host reports none)".to_string())?;
    Ok((dev, InputKind::Input))
}

/// List the host's capture devices: real inputs plus, on the hosts that support it
/// (Windows WASAPI output endpoints, macOS output devices), loopback endpoints.
///
/// A host that reports no devices yields an empty list (not an error) — the Rack's
/// `STREAM` row stays hidden until a device exists. `Err` only when the host cannot
/// enumerate devices at all.
pub fn input_devices() -> Result<Vec<InputDevice>, String> {
    let host = cpal::default_host();
    let default_in = host
        .default_input_device()
        .and_then(|d| d.id().ok())
        .map(|i| i.to_string());
    let default_out = host
        .default_output_device()
        .and_then(|d| d.id().ok())
        .map(|i| i.to_string());
    let loopback_supported = cfg!(any(windows, target_os = "macos"));
    let mut out = Vec::new();
    let devices = host
        .devices()
        .map_err(|e| format!("cannot list input devices: {e}"))?;
    for dev in devices {
        let Ok(id) = dev.id() else { continue };
        let id = id.to_string();
        let is_input = dev.supports_input();
        let is_loopback = !is_input && loopback_supported && dev.supports_output();
        if !is_input && !is_loopback {
            continue;
        }
        let (kind, is_default) = if is_input {
            (InputKind::Input, default_in.as_deref() == Some(id.as_str()))
        } else {
            (
                InputKind::Loopback,
                default_out.as_deref() == Some(id.as_str()),
            )
        };
        out.push(InputDevice {
            name: dev.to_string(),
            kind,
            is_default,
            id,
        });
    }
    Ok(out)
}

impl CaptureSource {
    /// Open a capture device at stream rate `fs`.
    ///
    /// `device = None` opens the host's default input; `Some(id)` opens the device with
    /// that cpal id (or name). An unknown id is an error naming the id and listing what
    /// exists. The device is opened at its own default input configuration; the read
    /// side converts channels (1 → L/R, 2 straight, >2 first two), sample format
    /// (integers normalised, non-finite → 0) and rate (stereo-linked resampler when the
    /// device does not run at `fs`).
    pub fn open(device: Option<&str>, fs: f64) -> Result<Self, String> {
        let dst_rate = whole_rate(fs, "stream sample rate")?;
        let want = device.map(str::trim).filter(|d| !d.is_empty());
        let host = cpal::default_host();
        let (dev, kind) = pick_input_device(&host, want)?;
        let name = dev.to_string();
        let id = dev.id().map(|i| i.to_string()).unwrap_or_default();
        let cfg: SupportedStreamConfig = match kind {
            InputKind::Input => dev
                .default_input_config()
                .map_err(|e| format!("rack: cannot query input config of {name:?}: {e}"))?,
            InputKind::Loopback => dev
                .default_output_config()
                .map_err(|e| format!("rack: cannot query loopback config of {name:?}: {e}"))?,
        };
        let rate = cfg.sample_rate();
        let channels = cfg.channels();
        let format = cfg.sample_format();
        let config = StreamConfig {
            channels,
            sample_rate: rate,
            buffer_size: BufferSize::Default,
        };

        // ~40 ms of stereo audio at the device rate, in interleaved samples. At least
        // two frames' worth of slots even on a tiny rate.
        let cap = ((f64::from(rate) * DEFAULT_RING_MS / 1000.0 * 2.0).round() as usize).max(16);
        let (producer, consumer) = rtrb::RingBuffer::<f32>::new(cap);
        let stats = Arc::new(CaptureStats::default());
        let last_error = Arc::new(Mutex::new(None));
        let stream = build_input_stream(
            &dev,
            config,
            format,
            channels,
            producer,
            stats.clone(),
            last_error.clone(),
        )?;
        // The stream is built but NOT started here (issue #68): the rest of run set-up
        // (compiling the first frame, opening the output device) can take ~100 ms, and a
        // running capture would fill and overflow the 40 ms ring before the first read.
        // `start` (called lazily by the first `read`) plays it when the reader wants audio.

        Ok(Self {
            stream: Some(stream),
            consumer: Some(consumer),
            stats,
            last_error,
            device_name: name,
            device_id_active: id,
            device_rate: rate,
            channels,
            fs,
            requested_device: want.map(str::to_string),
            ring_capacity_samples: cap,
            resampler: primed_resampler(rate, dst_rate),
            raw: Vec::new(),
            conv: Vec::new(),
            underruns: 0,
            overrun_seen: 0,
            started: false,
            priming: false,
            priming_since: None,
            open: true,
        })
    }

    /// A host-free capture source at `device_rate` Hz with `channels` device channels
    /// feeding the read side at `fs`, plus the [`CaptureProducer`] a test pushes
    /// device-rate blocks into. The conversion, ring and resampling code is the very
    /// code a real device drives.
    pub fn scripted(
        device_rate: u32,
        channels: u16,
        fs: f64,
    ) -> Result<(Self, CaptureProducer), String> {
        let dst_rate = whole_rate(fs, "stream sample rate")?;
        if device_rate == 0 || channels == 0 {
            return Err(format!(
                "rack: scripted capture needs a positive rate and channel count, got {device_rate} Hz / {channels} ch"
            ));
        }
        let cap =
            ((f64::from(device_rate) * DEFAULT_RING_MS / 1000.0 * 2.0).round() as usize).max(16);
        let (producer, consumer) = rtrb::RingBuffer::<f32>::new(cap);
        let stats = Arc::new(CaptureStats::default());
        let source = Self {
            stream: None,
            consumer: Some(consumer),
            stats: stats.clone(),
            last_error: Arc::new(Mutex::new(None)),
            device_name: "scripted input".to_string(),
            device_id_active: "scripted:0".to_string(),
            device_rate,
            channels,
            fs,
            requested_device: None,
            ring_capacity_samples: cap,
            resampler: primed_resampler(device_rate, dst_rate),
            raw: Vec::new(),
            conv: Vec::new(),
            underruns: 0,
            overrun_seen: 0,
            started: true,
            priming: false,
            priming_since: None,
            open: true,
        };
        let producer = CaptureProducer {
            producer,
            stats,
            channels,
        };
        Ok((source, producer))
    }

    /// True when this source was opened for `device` (trimmed; `None` = default input)
    /// at sample rate `fs` — the read side matches what a new request asks for, so the
    /// play thread can keep the open device across snapshot updates.
    pub fn matches(&self, device: Option<&str>, fs: f64) -> bool {
        let want = device.map(str::trim).filter(|d| !d.is_empty());
        self.requested_device.as_deref() == want && (self.fs - fs).abs() <= 1.0e-9
    }

    /// The device the caller asked for (`None` = default input).
    pub fn requested_device(&self) -> Option<&str> {
        self.requested_device.as_deref()
    }

    /// The stream rate the read side delivers, Hz.
    pub fn fs(&self) -> f64 {
        self.fs
    }

    /// The opened device's name.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// The opened device's id.
    pub fn device_id(&self) -> &str {
        &self.device_id_active
    }

    /// The device's native sample rate, Hz.
    pub fn device_rate(&self) -> u32 {
        self.device_rate
    }

    /// The device's native channel count.
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// True while the stream is open.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Start the capture stream if it is not running yet (idempotent; a scripted source
    /// is always running). [`CaptureSource::open`] builds the cpal stream but leaves it
    /// stopped so the device does not capture into a filling ring during run set-up; the
    /// first [`CaptureSource::read`] calls this. A live stream then primes its buffer
    /// (see [`CaptureSource::read`]).
    pub fn start(&mut self) -> Result<(), String> {
        if self.started || !self.open {
            return Ok(());
        }
        if let Some(stream) = self.stream.as_ref() {
            stream.play().map_err(|e| {
                format!(
                    "rack: cannot start input stream on {:?}: {e}",
                    self.device_name
                )
            })?;
            self.priming = true;
            self.priming_since = Some(Instant::now());
        }
        self.started = true;
        Ok(())
    }

    /// True while a live stream's start-up priming is still in progress; ends it after
    /// [`PRIME_TIMEOUT`] so a stalled device cannot hide behind start-up silence.
    fn priming_active(&mut self) -> bool {
        if !self.priming {
            return false;
        }
        if self
            .priming_since
            .is_some_and(|t| t.elapsed() >= PRIME_TIMEOUT)
        {
            self.priming = false;
            return false;
        }
        true
    }

    /// Output frames a priming read waits for: this frame plus the start-up cushion,
    /// sized from the device's average callback block (converted to the stream rate).
    /// Capped at the ring capacity on the same-rate path, where the ring is the buffer.
    fn priming_target(&self, frames: usize) -> usize {
        let callbacks = self.stats.callbacks.load(Ordering::Relaxed);
        let pushed = self.stats.pushed_frames.load(Ordering::Relaxed);
        let block_out = if callbacks > 0 && self.device_rate > 0 {
            let block_in = (pushed / callbacks) as f64;
            (block_in * self.fs / f64::from(self.device_rate)).ceil() as usize
        } else {
            0
        };
        let target = frames + startup_cushion(frames, block_out);
        if self.resampler.is_none() {
            let ring_frames = (self.ring_capacity_samples / 2).max(frames);
            target.min(ring_frames)
        } else {
            target
        }
    }

    /// Last stream error the host reported, if any.
    pub fn last_error(&self) -> Option<String> {
        match self.last_error.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Stereo frames in the ring, converted buffer and staging (`buffered_ms` backing).
    fn buffered_frames_at_fs(&self) -> f64 {
        let ring_pairs = self
            .consumer
            .as_ref()
            .map(|c| (c.slots() / 2) as f64)
            .unwrap_or(0.0);
        let raw_pairs = (self.raw.len() / 2) as f64;
        let conv_pairs = (self.conv.len() / 2) as f64;
        let rate = f64::from(self.device_rate);
        let from_device = if rate > 0.0 { ring_pairs / rate } else { 0.0 };
        let from_staged = if self.fs > 0.0 {
            (raw_pairs + conv_pairs) / self.fs
        } else {
            0.0
        };
        (from_device + from_staged) * 1000.0
    }

    /// Drain the ring into `raw` (device-rate stereo pairs).
    fn drain_ring(&mut self) {
        let Some(consumer) = self.consumer.as_mut() else {
            return;
        };
        loop {
            match consumer.pop() {
                Ok(l) => match consumer.pop() {
                    Ok(r) => {
                        self.raw.push(finite_f32(l));
                        self.raw.push(finite_f32(r));
                    }
                    // A single stray sample (never produced by our atomic frame push):
                    // drop it rather than let it skew the L/R pairing.
                    Err(_) => break,
                },
                Err(_) => break,
            }
        }
    }

    /// Read one mixer frame: fills up to `out.len() / 2` stereo frames at `fs` (the
    /// slice is zeroed first so a shortfall is silence) and reports the fill, the
    /// zero-filled frames (`underrun`) and the frames the producer dropped since the
    /// last read (`overrun`).
    ///
    /// The first read on a live stream starts it. Until one frame plus one device
    /// callback block is buffered, a live stream's reads play start-up silence that is
    /// **not** counted as an underrun (priming; issue #68); after that, or after
    /// [`PRIME_TIMEOUT`], shortages are counted underruns as usual. A scripted source
    /// never primes: its test producer pushes blocks explicitly, so a read with nothing
    /// pushed is a counted underrun.
    pub fn read(&mut self, out: &mut [f32]) -> CaptureRead {
        let frames = (out.len() / 2) as u32;
        for v in out.iter_mut() {
            *v = 0.0;
        }
        if out.len() % 2 == 1 {
            if let Some(last) = out.last_mut() {
                *last = 0.0;
            }
        }
        // Lazy start: the input stream stays stopped until the read side wants audio.
        if self.open && !self.started {
            if let Err(err) = self.start() {
                if let Ok(mut slot) = self.last_error.lock() {
                    *slot = Some(err);
                }
                self.open = false;
            }
        }
        let total_over = self.stats.overrun_frames.load(Ordering::Relaxed);
        let overrun = total_over.saturating_sub(self.overrun_seen);
        self.overrun_seen = total_over;

        let mut filled = 0u32;
        if !self.open {
            // A closed source reads silence (counted as underrun).
        } else if self.resampler.is_none() {
            // Same rate: pop stereo pairs straight into `out`, once the start-up cushion
            // is in (or priming has timed out).
            if self.priming_active() {
                let avail = self.consumer.as_ref().map(|c| c.slots() / 2).unwrap_or(0);
                if avail >= self.priming_target(frames as usize) {
                    self.priming = false;
                }
            }
            let mut got = 0usize;
            if !self.priming {
                if let Some(consumer) = self.consumer.as_mut() {
                    while got < frames as usize {
                        match consumer.pop() {
                            Ok(l) => match consumer.pop() {
                                Ok(r) => {
                                    out[2 * got] = finite_f32(l);
                                    out[2 * got + 1] = finite_f32(r);
                                    got += 1;
                                }
                                Err(_) => break,
                            },
                            Err(_) => break,
                        }
                    }
                }
            }
            filled = got as u32;
        } else {
            // Different rate: drain the ring, convert everything staged, then take
            // what this frame needs from the converted buffer.
            self.drain_ring();
            if !self.raw.is_empty() {
                let mut rs = self.resampler.take().expect("resampler checked above");
                rs.process(&self.raw, &mut self.conv);
                self.resampler = Some(rs);
                self.raw.clear();
            }
            let avail = self.conv.len() / 2;
            if self.priming_active() && avail >= self.priming_target(frames as usize) {
                self.priming = false;
            }
            let take = if self.priming {
                0
            } else {
                (frames as usize).min(avail)
            };
            out[..2 * take].copy_from_slice(&self.conv[..2 * take]);
            self.conv.drain(..2 * take);
            filled = take as u32;
        }

        let missing = frames.saturating_sub(filled);
        // A shortage while a live stream is still priming is start-up silence (the
        // device is delivering its first blocks), not a dropout.
        let counted = if self.priming { 0 } else { missing };
        self.underruns += u64::from(counted);
        CaptureRead {
            filled,
            underrun: counted,
            overrun: overrun.min(u64::from(u32::MAX)) as u32,
        }
    }

    /// The capture stream's status: device identity, native rate/channels, ring fill in
    /// milliseconds and the running dropout counters.
    pub fn status(&self) -> CaptureStatus {
        CaptureStatus {
            device: self.device_name.clone(),
            device_id: self.device_id_active.clone(),
            device_rate: self.device_rate,
            channels: self.channels,
            fs: self.fs,
            resampled: self.resampler.is_some(),
            ring_capacity_samples: self.ring_capacity_samples,
            buffered_ms: self.buffered_frames_at_fs(),
            underruns: self.underruns,
            overruns: self.stats.overrun_frames.load(Ordering::Relaxed),
            callbacks: self.stats.callbacks.load(Ordering::Relaxed),
            error: self.last_error(),
        }
    }

    /// Stop the capture stream (dropping the cpal stream). The read side is closed:
    /// further `read` calls return silence counted as underrun.
    pub fn close(&mut self) {
        self.stream = None;
        self.open = false;
    }
}

/// Build and start-able cpal input stream for `device` in `format` with `channels`
/// channels: the callback converts every block into the ring through
/// [`push_callback_block`].
fn build_input_stream(
    device: &Device,
    config: StreamConfig,
    format: SampleFormat,
    channels: u16,
    producer: rtrb::Producer<f32>,
    stats: Arc<CaptureStats>,
    last_error: Arc<Mutex<Option<String>>>,
) -> Result<cpal::Stream, String> {
    match format {
        SampleFormat::F32 => {
            build_for::<f32>(device, config, channels, producer, stats, last_error)
        }
        SampleFormat::F64 => {
            build_for::<f64>(device, config, channels, producer, stats, last_error)
        }
        SampleFormat::I16 => {
            build_for::<i16>(device, config, channels, producer, stats, last_error)
        }
        SampleFormat::I32 => {
            build_for::<i32>(device, config, channels, producer, stats, last_error)
        }
        SampleFormat::I8 => build_for::<i8>(device, config, channels, producer, stats, last_error),
        SampleFormat::U16 => {
            build_for::<u16>(device, config, channels, producer, stats, last_error)
        }
        SampleFormat::U8 => build_for::<u8>(device, config, channels, producer, stats, last_error),
        SampleFormat::I64 => {
            build_for::<i64>(device, config, channels, producer, stats, last_error)
        }
        SampleFormat::U32 => {
            build_for::<u32>(device, config, channels, producer, stats, last_error)
        }
        SampleFormat::U64 => {
            build_for::<u64>(device, config, channels, producer, stats, last_error)
        }
        other => Err(format!("rack: unsupported input sample format {other:?}")),
    }
}

fn build_for<T>(
    device: &Device,
    config: StreamConfig,
    channels: u16,
    mut producer: rtrb::Producer<f32>,
    stats: Arc<CaptureStats>,
    last_error: Arc<Mutex<Option<String>>>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + 'static,
    f32: FromSample<T>,
{
    let err_stats = stats.clone();
    device
        .build_input_stream(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                // The callback never allocates and never blocks: convert and push; a
                // full ring drops the incoming frame and bumps the overrun counter.
                let _ = push_callback_block(data, channels, &mut producer, &stats);
            },
            move |err| {
                err_stats.stream_errors.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut slot) = last_error.lock() {
                    *slot = Some(format!("{err}"));
                }
            },
            None,
        )
        .map_err(|e| {
            format!(
                "rack: cannot build input stream on {:?}: {e}",
                device.to_string()
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 96_000.0;

    fn source(rate: u32, channels: u16, fs: f64) -> (CaptureSource, CaptureProducer) {
        CaptureSource::scripted(rate, channels, fs).expect("scripted source builds")
    }

    /// Device list shape: a host with no devices is an empty list (never a panic), and
    /// any entry that does exist carries a non-empty id/name and a valid kind.
    #[test]
    fn input_devices_lists_without_panicking_on_a_device_less_host() {
        let listed = input_devices();
        match listed {
            Ok(devices) => {
                for dev in &devices {
                    assert!(
                        !dev.id.is_empty(),
                        "a listed device must carry an id: {dev:?}"
                    );
                    assert!(
                        !dev.name.is_empty(),
                        "a listed device must carry a name: {dev:?}"
                    );
                    assert!(matches!(dev.kind, InputKind::Input | InputKind::Loopback));
                    assert!(
                        !dev.is_default
                            || matches!(dev.kind, InputKind::Input | InputKind::Loopback)
                    );
                }
                // No device has a duplicate id.
                let mut ids: Vec<&str> = devices.iter().map(|d| d.id.as_str()).collect();
                ids.sort_unstable();
                ids.dedup();
                assert_eq!(ids.len(), devices.len(), "device ids are unique");
                if devices.is_empty() {
                    eprintln!("input_devices: host reports no capture devices (ok)");
                }
            }
            Err(err) => {
                // A host that cannot enumerate at all is tolerated here (the container
                // and the CI runner have no ALSA device); the shape check is the point.
                eprintln!("input_devices: host cannot list devices ({err})");
            }
        }
    }

    /// An unknown device id errors in the Rack style, names the id and lists what
    /// exists (or says the host reports none).
    #[test]
    fn open_unknown_device_names_it_and_lists_the_available_ids() {
        let err = CaptureSource::open(Some("owb-no-such-input-device"), FS)
            .err()
            .expect("an unknown input device must be refused");
        assert!(
            err.contains("owb-no-such-input-device"),
            "the error names the device: {err}"
        );
        assert!(err.contains("not found"), "the error says not found: {err}");
        assert!(err.starts_with("rack:"), "the Rack error style: {err}");
        assert!(
            err.contains("available:") || err.contains("reports no input devices"),
            "the error lists what exists: {err}"
        );
    }

    /// A non-positive or fractional stream rate is refused before any device is touched.
    #[test]
    fn open_rejects_bad_stream_rates() {
        for (bad, what) in [
            (0.0, "positive"),
            (-96_000.0, "positive"),
            (f64::NAN, "positive"),
            (96_000.5, "whole number"),
        ] {
            let err = CaptureSource::open(None, bad)
                .err()
                .expect("a bad stream rate must be refused");
            assert!(err.starts_with("rack:"), "{err}");
            assert!(err.contains(what), "the error explains the problem: {err}");
        }
        let err = CaptureSource::scripted(48_000, 2, 0.0)
            .err()
            .map(|e| e)
            .expect("a scripted source refuses a bad stream rate");
        assert!(err.contains("positive"), "{err}");
    }

    /// The read side fills from the ring, zero-fills a shortage and counts it as
    /// underrun; a full read reports no underrun and exact samples.
    #[test]
    fn read_fills_zero_fills_and_counts_underruns() {
        let (mut src, mut prod) = source(96_000, 2, FS);

        // Nothing pushed: a 4-frame read is silence, all four frames underrun.
        let mut out = vec![9.0f32; 8];
        let r = src.read(&mut out);
        assert_eq!(r.filled, 0);
        assert_eq!(r.underrun, 4);
        assert_eq!(r.overrun, 0);
        assert!(out.iter().all(|v| *v == 0.0), "shortfall is zero-filled");

        // Push 3 stereo frames: the read takes them in order and zero-fills the 4th.
        let block = [0.25f32, -0.25, 0.5, -0.5, 0.75, -0.75];
        assert_eq!(prod.push_block(&block), 0, "ring has room");
        let r = src.read(&mut out);
        assert_eq!(r.filled, 3);
        assert_eq!(r.underrun, 1);
        assert_eq!(&out[..6], &block);
        assert_eq!(&out[6..], &[0.0, 0.0]);

        // A full read reports filled == frames and no underrun.
        let block2 = [0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8];
        assert_eq!(prod.push_block(&block2), 0);
        let r = src.read(&mut out);
        assert_eq!(r.filled, 4);
        assert_eq!(r.underrun, 0);
        assert_eq!(&out[..8], &block2);
        assert_eq!(src.status().underruns, 5, "the underruns accumulate");
    }

    /// A producer that overfills the ring drops whole frames, never half a stereo pair,
    /// and the drop is reported as `overrun` on the next read (delta, once).
    #[test]
    fn ring_overflow_drops_whole_frames_and_counts_overrun() {
        let (mut src, mut prod) = source(96_000, 2, FS);
        let cap_frames = src.ring_capacity_samples / 2;

        // Fill the ring exactly, then push 7 more frames: those 7 are dropped whole.
        let mut full = Vec::with_capacity(2 * cap_frames);
        for i in 0..cap_frames {
            full.push((i as f32) / 1000.0);
            full.push(-(i as f32) / 1000.0);
        }
        assert_eq!(
            prod.push_block(&full),
            0,
            "the ring holds exactly its capacity"
        );
        let extra: Vec<f32> = (0..7).flat_map(|i| [1.0 + i as f32, -1.0]).collect();
        assert_eq!(
            prod.push_block(&extra),
            7,
            "overflow frames are dropped whole"
        );

        let mut out = vec![0.0f32; 8];
        let r = src.read(&mut out);
        assert_eq!(r.overrun, 7, "the read reports the dropped frames");
        assert_eq!(r.filled, 4, "the buffered audio is still delivered");
        assert_eq!(&out[..2], &[0.0, -0.0], "the oldest frames come out first");

        // The drop is a delta: the next read reports no new overrun.
        let r = src.read(&mut out);
        assert_eq!(r.overrun, 0);
        assert_eq!(src.status().overruns, 7);
    }

    /// Channel mapping and format conversion in the shared callback path: 1 channel
    /// duplicates to L/R, 2 map straight, more than 2 keeps the first two; integers are
    /// normalised and non-finite samples read as 0.
    #[test]
    fn callback_block_maps_channels_and_formats_to_stereo() {
        // Mono i16: one channel duplicated to both sides.
        let (mut src, mut prod) = source(96_000, 1, FS);
        assert_eq!(prod.channels(), 1);
        assert_eq!(prod.push_block(&[i16::MAX, i16::MIN, 0i16]), 0);
        let mut out = [0.0f32; 6];
        let r = src.read(&mut out);
        assert_eq!(r.filled, 3);
        assert!((out[0] - 1.0).abs() < 1.0e-4, "i16::MAX ≈ +1: {}", out[0]);
        assert_eq!(out[0], out[1], "mono duplicates to L/R");
        assert!((out[2] + 1.0).abs() < 1.0e-4, "i16::MIN ≈ -1: {}", out[2]);
        assert_eq!(out[2], out[3]);
        assert_eq!(&out[4..], &[0.0, 0.0]);

        // 4 channels: the first two are L/R, the rest ignored.
        let (mut src, mut prod) = source(96_000, 4, FS);
        assert_eq!(prod.push_block(&[0.1f32, 0.2, 0.9, 0.9]), 0);
        let mut out = [0.0f32; 2];
        let r = src.read(&mut out);
        assert_eq!(r.filled, 1);
        assert_eq!(out, [0.1, 0.2]);

        // Non-finite input reads as silence (the repo DSP rule).
        let (mut src, mut prod) = source(96_000, 2, FS);
        assert_eq!(prod.push_block(&[f32::NAN, f32::INFINITY, 0.5, -0.5]), 0);
        let mut out = [0.0f32; 4];
        let r = src.read(&mut out);
        assert_eq!(r.filled, 2);
        assert_eq!(&out[..2], &[0.0, 0.0], "NaN/Inf become 0");
        assert_eq!(&out[2..], &[0.5, -0.5]);
    }

    /// A device that does not run at the stream rate is converted stereo-linked: a
    /// 48 kHz source read at 96 kHz delivers twice the sample count and a constant
    /// survives at the same value (the resampler's exact DC gain), L == R.
    #[test]
    fn resampled_source_converts_to_the_stream_rate() {
        let (mut src, mut prod) = source(48_000, 2, FS);
        assert!(src.status().resampled, "48k → 96k engages the converter");
        assert_eq!(src.device_rate(), 48_000);
        assert_eq!(src.channels(), 2);

        // 100 input frames (stereo 0.25) per loop; read 100 output frames at 96k.
        // The converter needs `half` input pairs of warm-up before it emits.
        let block: Vec<f32> = (0..100).flat_map(|_| [0.25f32, 0.25]).collect();
        let mut out = vec![0.0f32; 200];
        let mut filled_total = 0u64;
        let mut last = Vec::new();
        for _ in 0..24 {
            assert_eq!(prod.push_block(&block), 0);
            let r = src.read(&mut out);
            filled_total += u64::from(r.filled);
            last = out.clone();
        }
        // Steady state: the read is fully filled and a constant passes unchanged and
        // stereo-linked (L == R bit for bit).
        let r = src.read(&mut out);
        assert_eq!(r.underrun, 0, "steady-state read must be fully filled");
        assert_eq!(r.filled, 100);
        assert!(
            last.iter().all(|v| (v - 0.25).abs() < 1.0e-3),
            "constant signal must survive the conversion: {:?}",
            &last[..8]
        );
        assert!(
            last.chunks_exact(2)
                .all(|p| p[0].to_bits() == p[1].to_bits()),
            "the converter is stereo-linked: L and R stay identical"
        );
        // 2400 input frames at 48k → ~4800 output frames at 96k (minus the warm-up):
        // drain the converted backlog the 24 reads did not consume.
        let mut total = filled_total;
        for _ in 0..64 {
            let r = src.read(&mut out);
            if r.filled == 0 {
                break;
            }
            total += u64::from(r.filled);
        }
        assert!(
            total > 4_600,
            "the 48k source yields ~2x the frames at 96k: {total}"
        );
    }

    /// 96 kHz stereo in, 96 kHz stereo out: the read path is bit-exact (no resampling),
    /// and the status carries the device shape and the ring fill.
    #[test]
    fn same_rate_read_is_bit_exact_and_status_reports_the_fill() {
        let (mut src, mut prod) = source(96_000, 2, FS);
        assert!(!src.status().resampled, "equal rates bypass the converter");
        assert!(src.is_open());
        assert!(
            src.matches(None, FS),
            "scripted source matches the default request"
        );
        assert!(!src.matches(Some("hw:1"), FS));
        assert!(!src.matches(None, 48_000.0));

        let block: Vec<f32> = (0..96)
            .flat_map(|i| [i as f32 / 96.0, -(i as f32) / 96.0])
            .collect();
        assert_eq!(prod.push_block(&block), 0);
        let st = src.status();
        assert_eq!(st.device_rate, 96_000);
        assert_eq!(st.channels, 2);
        assert_eq!(st.fs, FS);
        assert!((st.device_rate as f64 - st.fs).abs() < 1.0, "same rate");
        assert!(
            (st.buffered_ms - 1.0).abs() < 1.0e-6,
            "96 frames at 96k = 1.0 ms buffered, got {}",
            st.buffered_ms
        );
        assert_eq!(st.overruns, 0);
        assert_eq!(st.underruns, 0);
        assert_eq!(st.callbacks, 1, "one pushed block is one callback");

        let mut out = vec![0.0f32; 2 * 96];
        let r = src.read(&mut out);
        assert_eq!(r.filled, 96);
        assert_eq!(r.underrun, 0);
        assert_eq!(out, block, "same-rate read is bit-exact");
        assert!(src.status().buffered_ms < 1.0e-9, "the ring is drained");
    }

    /// Issue #68: a 48 kHz stereo producer read at the 96 kHz stream rate fills every
    /// 60 fps frame with no counted under- or overrun — the converter's look-ahead
    /// warm-up is primed into its history instead of showing up as a first-read
    /// shortfall (the old path was 32 frames short on the first read).
    #[test]
    fn rate_matched_48k_stream_at_96k_has_no_dropouts() {
        let (mut src, mut prod) = source(48_000, 2, FS);
        let block: Vec<f32> = (0..800).flat_map(|_| [0.25f32, 0.25]).collect();
        let mut out = vec![0.0f32; 2 * 1600];
        let mut under = 0u64;
        let mut over = 0u64;
        for frame in 0..120 {
            assert_eq!(prod.push_block(&block), 0, "frame {frame}: ring has room");
            let r = src.read(&mut out);
            assert_eq!(r.filled, 1600, "frame {frame}: fully filled");
            assert_eq!(r.underrun, 0, "frame {frame}: no underrun");
            assert_eq!(r.overrun, 0, "frame {frame}: no overrun");
            under += u64::from(r.underrun);
            over += u64::from(r.overrun);
        }
        assert_eq!(under, 0, "no underrun over the run");
        assert_eq!(over, 0, "no overrun over the run");
        // Steady state: the constant survives the conversion (stereo-linked, exact DC).
        assert!(
            out.iter().all(|v| (v - 0.25).abs() < 1.0e-3),
            "steady-state frame is the constant: {:?}",
            &out[..8]
        );
        assert_eq!(src.status().overruns, 0);
        assert_eq!(src.status().underruns, 0);
    }

    /// Issue #68: a live-like start — empty ring, device callback blocks (7 ms, 10 ms and
    /// 20 ms), one 60 fps read per frame with the first two reads back-to-back, as the
    /// play loop does — primes with start-up silence (not counted), then rides the
    /// callback-block beat with its cushion: zero under/overrun over two seconds.
    #[test]
    fn startup_priming_absorbs_the_callback_block_beat() {
        for block_ms in [7usize, 10, 20] {
            for phase in [0.0f64, 0.5] {
                let (mut src, mut prod) = source(48_000, 2, FS);
                src.started = false;
                src.start().expect("scripted start is a no-op");
                assert!(
                    !src.priming,
                    "a scripted source never primes (existing unit tests rely on it)"
                );
                // Live streams start priming in `start` (the stream is the device); set
                // the same state by hand for the host-free producer.
                src.priming = true;
                src.priming_since = Some(Instant::now());

                let block_in = 48 * block_ms;
                let block: Vec<f32> = (0..block_in).flat_map(|_| [0.25f32, 0.25]).collect();
                let mut out = vec![0.0f32; 2 * 1600];
                let dt_ms = 1000.0 / 60.0;
                let phase_ms = phase * block_ms as f64;
                let mut pushed_blocks = 0usize;
                let mut under = 0u64;
                let mut over = 0u64;
                let mut served = 0usize;
                let mut max_buf = 0.0f64;
                for frame in 0..120 {
                    // Frames 0 and 1 are rendered back-to-back at run start; after that
                    // one frame per 1/60 s.
                    let t_ms = if frame < 2 {
                        0.0
                    } else {
                        (frame - 1) as f64 * dt_ms
                    };
                    while pushed_blocks < 1000
                        && phase_ms + pushed_blocks as f64 * block_ms as f64 <= t_ms + 1.0e-9
                    {
                        assert_eq!(prod.push_block(&block), 0, "block {pushed_blocks}: no drop");
                        pushed_blocks += 1;
                    }
                    let r = src.read(&mut out);
                    under += u64::from(r.underrun);
                    over += u64::from(r.overrun);
                    if r.filled > 0 {
                        served += 1;
                        assert_eq!(r.filled, 1600, "frame {frame}: served frames are complete");
                    }
                    max_buf = max_buf.max(src.status().buffered_ms);
                }
                assert_eq!(
                    under, 0,
                    "{block_ms} ms blocks (phase {phase}): no underrun (start-up silence is not counted)"
                );
                assert_eq!(over, 0, "{block_ms} ms blocks (phase {phase}): no overrun");
                assert!(
                    served >= 110,
                    "{block_ms} ms blocks (phase {phase}): start-up priming costs only a few frames of silence: served {served}/120"
                );
                assert!(
                    max_buf <= 80.0,
                    "{block_ms} ms blocks (phase {phase}): the buffer stays near the designed ~40 ms (max {max_buf:.2} ms)"
                );
                assert_eq!(
                    src.status().overruns,
                    0,
                    "{block_ms} ms blocks (phase {phase})"
                );
                assert_eq!(
                    src.status().underruns,
                    0,
                    "{block_ms} ms blocks (phase {phase})"
                );
            }
        }
    }

    /// Priming is bounded: once `PRIME_TIMEOUT` has elapsed a still-empty stream counts
    /// its shortage as an underrun instead of hiding a stalled device.
    #[test]
    fn priming_times_out_to_counted_underruns() {
        let (mut src, _prod) = source(48_000, 2, FS);
        src.priming = true;
        src.priming_since = Some(Instant::now() - PRIME_TIMEOUT - Duration::from_millis(1));
        let mut out = vec![0.0f32; 2 * 1600];
        let r = src.read(&mut out);
        assert_eq!(r.filled, 0);
        assert_eq!(
            r.underrun, 1600,
            "a timed-out priming read counts its shortage"
        );
        assert!(!src.priming);
    }

    /// Closing the source stops reads: every frame is silence counted as underrun.
    #[test]
    fn closed_source_reads_silence_as_underrun() {
        let (mut src, mut prod) = source(96_000, 2, FS);
        assert_eq!(prod.push_block(&[0.5f32, -0.5]), 0);
        src.close();
        assert!(!src.is_open());
        let mut out = [0.0f32; 4];
        let r = src.read(&mut out);
        assert_eq!(r.filled, 0);
        assert_eq!(r.underrun, 2);
        assert!(out.iter().all(|v| *v == 0.0));
    }
}
