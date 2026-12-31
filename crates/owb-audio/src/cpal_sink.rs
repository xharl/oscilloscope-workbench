//! cpal / ALSA device binding for [`AudioSink`].
//!
//! The real output path: a cpal output stream (ALSA on Linux) is opened at the
//! requested sample rate in stereo (`left = X`, `right = Y`; a sound card has no
//! Z channel, so `Frame::z` is ignored). Frames written through [`AudioSink`]
//! are queued into a wait-free SPSC ring ([`rtrb`]) and drained by the audio
//! callback; the callback never allocates and never blocks. When the ring runs
//! dry the callback emits silence, counted by cause ([`UnderrunCounts`]: startup
//! before the first write, drain after [`CpalSink::begin_drain`], and xrun for a
//! primed producer that fell behind), so a late producer is audible as a gap
//! rather than a stall or panic.
//!
//! This is the T-601 device binding: it fills the seam left by `audio-core`
//! (`NullSink` remains the headless default). [`NullSink`] is still what
//! [`default_sink`] returns so headless tests and containers without ALSA do not
//! touch hardware; [`CpalSink`] / [`cpal_sink`] is the device-backed sink.
//!
//! # Rate negotiation, buffer and latency
//!
//! A device is asked for the exact rate the caller passed to `open`. When the
//! device offers no 2-channel configuration at that rate, the sink picks the
//! device default rate if 2-channel ranges cover it, else the nearest range
//! endpoint, and converts the stream on the **producer** side with a
//! stereo-linked [`StereoResampler`] (one kernel/phase for both channels: the
//! L/R sample relation is never touched). `with_strict_rate(true)` restores a
//! hard error instead; `resampled()` / `requested_rate()` / `sample_rate()`
//! report what happened. `with_buffer_frames` requests a fixed device buffer
//! (`BufferSize::Fixed`, validated against the device's reported range) and
//! `with_ring_ms` sizes the SPSC ring; the audio callback is unchanged (pop or
//! silence, no allocation, no filtering).
//!
//! [`CpalSink::negotiate_rate`] is that same decision **without opening a stream**:
//! a frame builder calls it first and builds its frames at the device's real rate
//! (`N = fs_device / fps`, filters at the real rate) instead of building at the
//! requested rate and letting the converter above resample a frame whose budget was
//! computed for another rate (issue #39). The resampler stays for the pathological
//! case — a caller whose frames cannot be rebuilt, like a fixed-rate WAV — and for a
//! caller that never negotiated.
//!
//! # Latency telemetry
//!
//! The ring capacity is not the latency: it only caps how far a producer may run
//! ahead. The fill is set by whatever paces the producer, and the device adds its
//! own buffer. The callback records the two things a caller needs to report that
//! honestly — [`CpalSink::block_frames`] (one device period, the callback block)
//! and [`CpalSink::device_latency_ms`] (`playback − callback` from
//! [`cpal::OutputCallbackInfo`], the device delay the backend reports; 0 when the
//! backend reports none). Neither is observable before the first callback.
//!
//! # Realtime priority
//!
//! cpal's `realtime` feature is enabled, so the backend promotes its audio thread
//! before the callback loop where the host implements it (MMCSS/`avrt` on Windows).
//! Linux has no such step without cpal's `realtime-dbus` feature — that path pulls
//! the C `libdbus` build dependency, so the sink does it itself: the first callback
//! calls `pthread_setschedparam(SCHED_FIFO, 10)` on the device thread, which the
//! kernel grants where the process has `CAP_SYS_NICE` or an `RLIMIT_RTPRIO`
//! allowance (`@audio - rtprio` limits.conf) and refuses otherwise. RTKit is not
//! used. A refusal arrives as [`cpal::ErrorKind::RealtimeDenied`] on the hosts
//! cpal promotes, or as the failed `SCHED_FIFO` call on Linux; either way it is
//! recorded ([`CpalSink::realtime_denied`]) and never counted as a stream error —
//! the stream still plays at normal priority. No refusal is not proof of promotion
//! (a platform that manages its own audio threads, like CoreAudio's HAL thread,
//! reports nothing).

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, Device, DeviceId, FromSample, Host, SampleFormat, SizedSample, StreamConfig,
    SupportedBufferSize,
};
use owb_core::frame::Frame;
use owb_dsp::resample::StereoResampler;

use crate::device::AudioSink;

/// Description of one output device, as listed by [`output_devices`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Stable cpal device id (`alsa:hw:0,0` style); pass to [`CpalSink::with_device`].
    pub id: String,
    /// Human-readable device name.
    pub name: String,
    /// True for the host's default output device.
    pub is_default: bool,
    /// Default sample rate of the device, in Hz.
    pub default_sample_rate: u32,
    /// Default channel count of the device.
    pub default_channels: u16,
    /// Default sample format of the device.
    pub default_sample_format: String,
}

/// What a requested sample rate resolves to on an output device: the rate the stream
/// will open at and whether that is the rate which was asked for.
///
/// [`CpalSink::negotiate_rate`] returns one of these *without* opening a stream, so a
/// frame builder can match its frame length and filters to the device's real rate
/// (`N = fs_device / fps`) instead of building at the requested rate and letting the
/// sink resample the frame afterwards (issue #39). `open(choice.device as f64, 2)`
/// then takes the exact, no-converter path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateChoice {
    /// The rate the caller asked for, Hz.
    pub requested: u32,
    /// The rate the device will run the stream at, Hz: `requested` when a 2-channel
    /// configuration covers it, else the fallback rate `open` picks (the device
    /// default when covered, else the nearest range endpoint).
    pub device: u32,
    /// `true` when the device runs at the requested rate; `false` when `device` is a
    /// fallback rate and `open(requested)` would convert on the producer side.
    pub exact: bool,
}

/// Counters shared with the audio callback.
#[derive(Default)]
struct StreamStats {
    callbacks: AtomicU64,
    samples_played: AtomicU64,
    /// Silence before the producer queued its first sample (device startup).
    startup_silence: AtomicU64,
    /// Silence after [`CpalSink::begin_drain`] (a finished stream's tail).
    drain_silence: AtomicU64,
    /// Silence while a primed, non-draining producer was late: a real xrun.
    xrun_silence: AtomicU64,
    stream_errors: AtomicU64,
    rejected_full: AtomicU64,
    /// Largest callback block seen, in frames (one device period).
    block_frames: AtomicU64,
    /// Device lead of the latest callback, nanoseconds (`playback − callback`).
    device_lead_ns: AtomicU64,
    /// The producer has queued at least one sample since `open`: silence after
    /// this is not startup.
    primed: AtomicBool,
    /// The producer finished the stream ([`CpalSink::begin_drain`]): silence
    /// after this is the drain tail, not an xrun.
    draining: AtomicBool,
    /// The backend refused the real-time priority promotion (`RealtimeDenied`).
    rt_denied: AtomicBool,
    /// The one-shot real-time promotion has been attempted on the device thread.
    rt_attempted: AtomicBool,
}

/// Where one underrun's silence came from, decided from the producer's state
/// when the callback found the ring empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SilenceCause {
    /// Before the first sample was ever queued: the device started and the
    /// producer had not written yet.
    Startup,
    /// After [`CpalSink::begin_drain`]: the tail of a finished stream.
    Drain,
    /// A primed, non-draining producer fell behind the device: a real xrun.
    Xrun,
}

/// True when a cpal stream error is a refused real-time promotion rather than a
/// stream failure: the device still plays, just at normal priority (issue #49).
fn is_realtime_denial(err: &cpal::Error) -> bool {
    err.kind() == cpal::ErrorKind::RealtimeDenied
}

/// `SCHED_FIFO` priority the sink asks for on Linux (1..=99, matching the RTKit
/// default priority; a priority inside any sane `rtprio` allowance).
const LINUX_RT_PRIORITY: i32 = 10;

/// Clamp a requested priority into the `SCHED_FIFO` range `1..=99`.
fn clamp_rt_priority(priority: i32) -> i32 {
    priority.clamp(1, 99)
}

/// Promote the calling thread to `SCHED_FIFO` at `priority` on Linux. Returns
/// `true` when the thread is real-time afterwards (promoted here, or already
/// `SCHED_FIFO` / `SCHED_RR`), `false` when the kernel refused it (no
/// `CAP_SYS_NICE` and no `RLIMIT_RTPRIO` allowance) — the caller records the
/// refusal and the stream plays on at normal priority.
#[cfg(target_os = "linux")]
fn promote_current_thread_to_fifo(priority: i32) -> bool {
    // SAFETY: `pthread_self()` is always valid, and the `sched_param` structs are
    // zero-initialised before use; `pthread_setschedparam` reads only them.
    unsafe {
        let mut policy = 0;
        let mut param: libc::sched_param = std::mem::zeroed();
        if libc::pthread_getschedparam(libc::pthread_self(), &mut policy, &mut param) == 0
            && (policy == libc::SCHED_FIFO || policy == libc::SCHED_RR)
        {
            return true;
        }
        let mut want: libc::sched_param = std::mem::zeroed();
        want.sched_priority = clamp_rt_priority(priority);
        libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &want) == 0
    }
}

/// One-shot real-time promotion of the device thread from inside the callback
/// (the thread cpal spawned *is* the audio thread). Linux does the `SCHED_FIFO`
/// call here; on the hosts whose backend already promoted the thread before the
/// loop (Windows via cpal's `realtime` feature) this is a no-op that reports
/// success.
fn promote_device_thread() -> bool {
    #[cfg(target_os = "linux")]
    {
        promote_current_thread_to_fifo(LINUX_RT_PRIORITY)
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// Classify a callback's silence from the producer state: startup until the
/// first write, drain once the producer finished, else a real xrun.
fn classify_silence(primed: bool, draining: bool) -> SilenceCause {
    if !primed {
        SilenceCause::Startup
    } else if draining {
        SilenceCause::Drain
    } else {
        SilenceCause::Xrun
    }
}

/// Silence samples the device filled because the ring was empty, split by cause
/// (issue #49). Their sum is [`CpalSink::underrun_samples`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnderrunCounts {
    /// Device startup: the callback ran before the producer's first write.
    pub startup: u64,
    /// Drain tail: the callback emptied a stream after [`CpalSink::begin_drain`].
    pub drain: u64,
    /// Real xruns: a primed, not-draining producer fell behind the device.
    pub xrun: u64,
}

impl UnderrunCounts {
    /// All three causes summed.
    pub fn total(&self) -> u64 {
        self.startup
            .saturating_add(self.drain)
            .saturating_add(self.xrun)
    }
}

impl StreamStats {
    /// Add `samples` of callback silence to the counter for `cause`.
    fn record_silence(&self, cause: SilenceCause, samples: u64) {
        let slot = match cause {
            SilenceCause::Startup => &self.startup_silence,
            SilenceCause::Drain => &self.drain_silence,
            SilenceCause::Xrun => &self.xrun_silence,
        };
        slot.fetch_add(samples, Ordering::Relaxed);
    }
}

/// cpal-backed [`AudioSink`] (ALSA on Linux, WASAPI/CoreAudio elsewhere via cpal).
pub struct CpalSink {
    /// Device id to prefer; `None` = the host's default output device.
    device_id: Option<String>,
    /// Requested ring capacity in samples; `0` = the default
    /// ([`default_ring_slots`]: 682.7 ms of stereo at 48 or 96 kHz).
    ring_samples: usize,
    /// The open stream; `None` while closed.
    stream: Option<cpal::Stream>,
    /// Producer side of the SPSC sample ring that feeds the callback.
    producer: Option<rtrb::Producer<f32>>,
    /// Open flag (also exposed as a public field, like [`NullSink`]).
    pub open: bool,
    /// Frames accepted by [`AudioSink::write`] since this sink was created.
    pub written: u64,
    /// Selected output device once open.
    device_name: String,
    device_id_active: String,
    sample_rate: u32,
    channels: u16,
    sample_format: SampleFormat,
    ring_capacity_samples: usize,
    /// Rate passed to `open`; `sample_rate` is the rate the stream runs at
    /// (the two differ after a rate fallback).
    requested_rate: u32,
    /// Producer-side converter when the device took a fallback rate.
    resampler: Option<StereoResampler>,
    /// Scratch: one resampled frame, interleaved stereo.
    scratch: Vec<f32>,
    /// Scratch: one frame's sanitised input for the converter.
    in_scratch: Vec<f32>,
    /// Requested `BufferSize::Fixed` in frames, `None` = the device default.
    buffer_frames: Option<u32>,
    /// Refuse a rate the device does not offer instead of resampling.
    strict_rate: bool,
    /// Ring capacity request in milliseconds (used when `ring_samples` is 0).
    ring_ms: Option<f64>,
    stats: Arc<StreamStats>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl fmt::Debug for CpalSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CpalSink")
            .field("device", &self.device_name)
            .field("device_id", &self.device_id_active)
            .field("open", &self.open)
            .field("sample_rate", &self.sample_rate)
            .field("channels", &self.channels)
            .field("sample_format", &self.sample_format)
            .field("written", &self.written)
            .field("ring_capacity_samples", &self.ring_capacity_samples)
            .field("requested_rate", &self.requested_rate)
            .field("resampled", &self.resampler.is_some())
            .field("buffer_frames", &self.buffer_frames)
            .finish()
    }
}

impl Default for CpalSink {
    fn default() -> Self {
        Self::new()
    }
}

/// The default SPSC ring capacity in samples for a `device_rate`: the rate
/// rounded up to a power of two — 65 536 slots at 48 kHz and 131 072 at 96 kHz,
/// i.e. **682.7 ms** of stereo (743.0 ms at 44.1 / 88.2 kHz), not the "half a
/// second" this used to claim. It is a safety cap for a ring-paced producer
/// (`owb play` keeps it full on purpose), not a latency: a low-latency caller
/// must size the ring with [`with_ring_ms`](CpalSink::with_ring_ms) and pace its
/// producer to a fill target.
pub fn default_ring_slots(device_rate: u32) -> usize {
    (device_rate as usize).max(1024).next_power_of_two()
}

/// The ring capacity in samples [`AudioSink::open`] uses, without opening a
/// device: explicit `ring_samples`, else `ring_ms` at the device rate
/// (`slots = round(ms / 1000 * rate * 2)`, floored at 2 slots so one push
/// fits), else [`default_ring_slots`].
pub fn ring_slots(
    device_rate: u32,
    ring_samples: usize,
    ring_ms: Option<f64>,
) -> Result<usize, String> {
    if ring_samples > 0 {
        return Ok(ring_samples);
    }
    if let Some(ms) = ring_ms {
        if !ms.is_finite() || ms <= 0.0 {
            return Err(format!(
                "CpalSink: ring_ms must be finite and positive, got {ms}"
            ));
        }
        let slots = (f64::from(device_rate) * ms / 1000.0 * 2.0).round();
        return Ok((slots as usize).max(2));
    }
    Ok(default_ring_slots(device_rate))
}

impl CpalSink {
    /// A closed sink that will open the host's default output device.
    pub fn new() -> Self {
        Self {
            device_id: None,
            ring_samples: 0,
            stream: None,
            producer: None,
            open: false,
            written: 0,
            device_name: String::new(),
            device_id_active: String::new(),
            sample_rate: 0,
            channels: 0,
            sample_format: SampleFormat::F32,
            ring_capacity_samples: 0,
            requested_rate: 0,
            resampler: None,
            scratch: Vec::new(),
            in_scratch: Vec::new(),
            buffer_frames: None,
            strict_rate: false,
            ring_ms: None,
            stats: Arc::new(StreamStats::default()),
            last_error: Arc::new(Mutex::new(None)),
        }
    }

    /// Prefer a specific output device (a cpal id from [`output_devices`], or a
    /// device name). Takes effect on the next [`AudioSink::open`].
    pub fn with_device(mut self, id: impl Into<String>) -> Self {
        self.device_id = Some(id.into());
        self
    }

    /// Override the SPSC ring capacity in samples (stereo, so one frame sample
    /// is two ring slots). `0` restores the default
    /// ([`default_ring_slots`]: ≈ 682.7 ms at 48 or 96 kHz) — a safety cap, not
    /// a latency: pass a duration from the frame for a low-latency producer.
    pub fn with_ring_samples(mut self, samples: usize) -> Self {
        self.ring_samples = samples;
        self
    }

    /// Size the SPSC ring from a duration in milliseconds at the device rate
    /// (`slots = round(ms / 1000 * rate * 2)`). Ignored when
    /// [`with_ring_samples`](Self::with_ring_samples) set an explicit count;
    /// a non-finite or non-positive value is an `open` error.
    pub fn with_ring_ms(mut self, ms: f64) -> Self {
        self.ring_ms = Some(ms);
        self
    }

    /// Request a fixed device buffer of `frames` frames (`BufferSize::Fixed`).
    /// Checked at `open` against the range the device reports for the chosen
    /// configuration; a request outside it is an error naming the range.
    pub fn with_buffer_frames(mut self, frames: u32) -> Self {
        self.buffer_frames = Some(frames);
        self
    }

    /// Refuse to open when the device offers no 2-channel configuration at the
    /// requested rate. Default `false`: the sink picks the device's rate and
    /// resamples, stereo-linked, on the producer side.
    pub fn with_strict_rate(mut self, strict: bool) -> Self {
        self.strict_rate = strict;
        self
    }

    /// Negotiate the sample rate the selected output device will accept for `fs`,
    /// **without opening a stream** — ask this before building frames (issue #39).
    ///
    /// Returns the rate the device will run at: `fs` itself when a 2-channel
    /// configuration covers it (`exact`), else the fallback rate
    /// [`AudioSink::open`] would pick (the device default when covered, else the
    /// nearest endpoint — `exact = false`). A builder that can rebuild its frame stream
    /// should then build it at `choice.device` (`N = fs_device / fps`, filters at the
    /// real rate) and call `open(choice.device as f64, 2)`, which takes the exact
    /// no-converter path; `open(choice.requested as f64, 2)` keeps the producer-side
    /// resampler for a caller whose frames cannot be rebuilt (a fixed-rate WAV).
    ///
    /// Same device selection, validation and choice rule as `open`: a non-positive or
    /// non-whole rate, a missing device, `strict_rate` with no exact match, or a device
    /// with no 2-channel configuration at any rate is this call's `Err`.
    pub fn negotiate_rate(&self, fs: f64) -> Result<RateChoice, String> {
        let rate = whole_rate(fs)?;
        let host = cpal::default_host();
        let device = self.pick_device(&host)?;
        let name = device.to_string();
        let (choice, _) = self.choose_open_rate(&device, &name, rate)?;
        Ok(choice)
    }

    /// Resolve `rate` against the device's 2-channel configurations: the rate the
    /// stream will open at and the configurations covering it. The one rate decision
    /// [`CpalSink::open`] and [`CpalSink::negotiate_rate`] share, so the rate a caller
    /// negotiates before building is exactly the rate `open` will use.
    fn choose_open_rate(
        &self,
        device: &Device,
        name: &str,
        rate: u32,
    ) -> Result<(RateChoice, Vec<cpal::SupportedStreamConfigRange>), String> {
        // Every 2-channel range the device reports. The requested rate is used
        // exactly when a range covers it; otherwise a fallback rate is chosen
        // and the stream is converted on the producer side (unless strict).
        let all: Vec<cpal::SupportedStreamConfigRange> = device
            .supported_output_configs()
            .map_err(|e| format!("CpalSink: cannot query supported configs of {name:?}: {e}"))?
            .filter(|r| r.channels() == 2)
            .collect();
        let covers = |r: &cpal::SupportedStreamConfigRange, hz: u32| {
            r.min_sample_rate() <= hz && hz <= r.max_sample_rate()
        };
        let exact: Vec<_> = all.iter().filter(|r| covers(r, rate)).cloned().collect();
        if !exact.is_empty() {
            return Ok((
                RateChoice {
                    requested: rate,
                    device: rate,
                    exact: true,
                },
                exact,
            ));
        }
        let avail: String = all
            .iter()
            .take(8)
            .map(|r| {
                format!(
                    "{}ch {}..{}Hz {:?}",
                    r.channels(),
                    r.min_sample_rate(),
                    r.max_sample_rate(),
                    r.sample_format()
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        if self.strict_rate {
            return Err(format!(
                "CpalSink: device {name:?} has no 2-channel configuration at {rate} Hz; supported: [{avail}]"
            ));
        }
        let default_rate = device
            .default_output_config()
            .ok()
            .filter(|c| c.channels() == 2)
            .map(|c| c.sample_rate());
        let bounds: Vec<(u32, u32)> = all
            .iter()
            .map(|r| (r.min_sample_rate(), r.max_sample_rate()))
            .collect();
        match pick_device_rate(rate, default_rate, &bounds) {
            Some(fallback) => {
                let ranges: Vec<_> = all.iter().filter(|r| covers(r, fallback)).cloned().collect();
                if ranges.is_empty() {
                    return Err(format!(
                        "CpalSink: device {name:?} has no 2-channel configuration at {rate} Hz and the fallback {fallback} Hz is not covered; supported: [{avail}]"
                    ));
                }
                Ok((
                    RateChoice {
                        requested: rate,
                        device: fallback,
                        exact: fallback == rate,
                    },
                    ranges,
                ))
            }
            None => Err(format!(
                "CpalSink: device {name:?} has no 2-channel configuration at {rate} Hz, and no fallback rate exists; supported: [{avail}]"
            )),
        }
    }

    /// Open output device name; empty while closed.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Open output device id; empty while closed.
    pub fn device_id(&self) -> &str {
        &self.device_id_active
    }

    /// Sample rate the open stream is running at; `0` while closed.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Channel count of the open stream (always 2); `0` while closed.
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Sample format negotiated with the device.
    pub fn sample_format(&self) -> SampleFormat {
        self.sample_format
    }

    /// Ring capacity in samples for the open stream.
    pub fn ring_capacity_samples(&self) -> usize {
        self.ring_capacity_samples
    }

    /// Samples currently queued for the callback (ring fill level).
    pub fn queued_samples(&self) -> usize {
        match &self.producer {
            Some(p) => self.ring_capacity_samples.saturating_sub(p.slots()),
            None => 0,
        }
    }

    /// Number of data callbacks the audio thread has run since `open`.
    pub fn callbacks(&self) -> u64 {
        self.stats.callbacks.load(Ordering::Relaxed)
    }

    /// Samples actually sourced from the ring (not counting silence).
    pub fn samples_played(&self) -> u64 {
        self.stats.samples_played.load(Ordering::Relaxed)
    }

    /// Samples the callback filled with silence because the ring was empty, as
    /// a total. The sum of [`underruns`](Self::underruns); kept for callers
    /// that only want one number.
    pub fn underrun_samples(&self) -> u64 {
        self.underruns().total()
    }

    /// Silence samples the callback filled because the ring was empty, split by
    /// cause (issue #49): device **startup** before the first write, **drain**
    /// after [`begin_drain`](Self::begin_drain), and **xrun** while a primed
    /// producer was late. A live run that never drains has `drain = 0`.
    pub fn underruns(&self) -> UnderrunCounts {
        UnderrunCounts {
            startup: self.stats.startup_silence.load(Ordering::Relaxed),
            drain: self.stats.drain_silence.load(Ordering::Relaxed),
            xrun: self.stats.xrun_silence.load(Ordering::Relaxed),
        }
    }

    /// Stream error callbacks observed.
    pub fn stream_errors(&self) -> u64 {
        self.stats.stream_errors.load(Ordering::Relaxed)
    }

    /// Frames refused by `write` because the ring had too little room.
    pub fn rejected_full(&self) -> u64 {
        self.stats.rejected_full.load(Ordering::Relaxed)
    }

    /// Largest callback block seen, in frames — one device period. `0` before the
    /// first callback. A producer's fill target must be at least one block, or the
    /// ring drains to zero mid-block and the device underruns every cycle.
    pub fn block_frames(&self) -> u64 {
        self.stats.block_frames.load(Ordering::Relaxed)
    }

    /// Device lead of the latest callback in milliseconds (`playback − callback`
    /// from [`cpal::OutputCallbackInfo`]; on ALSA the device buffer delay). `0`
    /// when the backend reports no timestamp or before the first callback — read
    /// 0 as unknown, not as zero latency.
    pub fn device_latency_ms(&self) -> f64 {
        self.stats.device_lead_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0
    }

    /// `true` when the backend refused the real-time priority promotion
    /// (`cpal::ErrorKind::RealtimeDenied`): the stream plays at normal priority.
    /// `false` does not prove the thread is real-time — a backend that did not
    /// attempt promotion (or the `owb-gui` dry sink) reports nothing.
    pub fn realtime_denied(&self) -> bool {
        self.stats.rt_denied.load(Ordering::Relaxed)
    }

    /// Mark the stream as finished: silence from now on is the drain tail, not
    /// an xrun. Call it after the last [`write`](AudioSink::write) / [`flush`]
    /// and before waiting for the ring to empty (`owb play`, `owb project play`);
    /// a continuous live run never calls it and keeps classifying late silence
    /// as xruns.
    pub fn begin_drain(&mut self) {
        self.stats.draining.store(true, Ordering::Release);
    }

    /// Most recent stream error text, if any.
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|g| g.clone())
    }

    /// The rate `open` was asked for (Hz); `0` before the first open. Compare
    /// with [`sample_rate`](Self::sample_rate): they differ after a rate
    /// fallback.
    pub fn requested_rate(&self) -> u32 {
        self.requested_rate
    }

    /// True when the open stream runs at a fallback rate and the sink is
    /// resampling the producer's frames to it.
    pub fn resampled(&self) -> bool {
        self.resampler.is_some()
    }

    /// Kernel taps of the active converter, `None` when not resampling.
    pub fn resampler_taps(&self) -> Option<usize> {
        self.resampler.as_ref().map(StereoResampler::taps)
    }

    /// The `BufferSize::Fixed` request of this sink, `None` = device default.
    pub fn buffer_frames(&self) -> Option<u32> {
        self.buffer_frames
    }

    /// Ring slots (interleaved samples) a `write` of `n_samples` frame sample
    /// pairs needs. Equals `2 * n_samples` unless a rate fallback is active,
    /// where it is an upper bound over the converted frame: the caller waits
    /// for this much room instead of a frame's worth.
    pub fn slots_for(&self, n_samples: usize) -> usize {
        match &self.resampler {
            Some(rs) => 2 * rs.max_out_len(n_samples),
            None => 2 * n_samples,
        }
    }

    /// Ring slots [`flush`](Self::flush) may still push (0 without a fallback).
    pub fn flush_slots(&self) -> usize {
        match &self.resampler {
            Some(rs) => 2 * (rs.half() + 1),
            None => 0,
        }
    }

    /// Device samples (interleaved) a stream of `input_pairs` input sample
    /// pairs becomes after the converter — the expected `samples_played`
    /// when the whole stream is written and flushed.
    pub fn device_samples(&self, input_pairs: u64) -> u64 {
        match &self.resampler {
            Some(rs) => 2 * rs.out_len(input_pairs),
            None => 2 * input_pairs,
        }
    }

    /// Emit the converter's remaining output tail at the end of a stream
    /// (`owb play` calls it after the last `write`). A no-op without a rate
    /// fallback.
    ///
    /// All-or-nothing: when the ring lacks room for the tail the call returns
    /// `"ring full"` and keeps the tail pending for the next call — the
    /// caller waits for [`flush_slots`](Self::flush_slots) of room and retries.
    pub fn flush(&mut self) -> Result<(), String> {
        let Some(rs) = self.resampler.as_mut() else {
            return Ok(());
        };
        if !self.open {
            return Err("CpalSink: flush before open".to_string());
        }
        if self.scratch.is_empty() {
            rs.flush(&mut self.scratch);
        }
        let need = self.scratch.len();
        let Some(producer) = self.producer.as_mut() else {
            return Err("CpalSink: flush before open".to_string());
        };
        if producer.slots() < need {
            self.stats.rejected_full.fetch_add(1, Ordering::Relaxed);
            return Err(format!(
                "CpalSink: device ring full: need {need} samples, {} free of {}",
                producer.slots(),
                self.ring_capacity_samples
            ));
        }
        for &v in &self.scratch {
            if producer.push(v).is_err() {
                return Err("CpalSink: ring push failed unexpectedly".to_string());
            }
        }
        self.scratch.clear();
        self.stats.primed.store(true, Ordering::Release);
        Ok(())
    }

    /// Pick the device: the one named by `device_id`, else the host default.
    fn pick_device(&self, host: &Host) -> Result<Device, String> {
        if let Some(want) = &self.device_id {
            if let Ok(id) = want.parse::<DeviceId>() {
                if let Some(dev) = host.device_by_id(&id) {
                    return Ok(dev);
                }
            }
            let devices: Vec<Device> = host
                .devices()
                .map_err(|e| format!("CpalSink: cannot list devices: {e}"))?
                .filter(DeviceTrait::supports_output)
                .collect();
            for dev in &devices {
                let id_match = dev.id().map(|d| d.to_string() == *want).unwrap_or(false);
                if id_match || dev.to_string() == *want {
                    return Ok(dev.clone());
                }
            }
            let ids: Vec<String> = devices
                .iter()
                .map(|d| {
                    format!(
                        "{} ({})",
                        d.to_string(),
                        d.id().map(|i| i.to_string()).unwrap_or_default()
                    )
                })
                .collect();
            return Err(format!(
                "CpalSink: no output device matches {want:?}; available: {}",
                ids.join(", ")
            ));
        }
        host.default_output_device()
            .ok_or_else(|| "CpalSink: no default output device (host reports none)".to_string())
    }

    /// Choose a supported 2-channel configuration at `fs`, preferring f32 →
    /// i16 → i32 → f64 → u16 → u8 → i8, and build the stream.
    fn build_for_format<T>(
        &self,
        device: &Device,
        config: StreamConfig,
        consumer: rtrb::Consumer<f32>,
    ) -> Result<cpal::Stream, String>
    where
        T: SizedSample + FromSample<f32> + 'static,
    {
        let stats = self.stats.clone();
        let err_stats = self.stats.clone();
        let last_error = self.last_error.clone();
        let mut consumer = consumer;
        device
            .build_output_stream(
                config,
                move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
                    stats.callbacks.fetch_add(1, Ordering::Relaxed);
                    // Issue #49: put the device thread in real-time class once, where
                    // the platform allows it. Windows was promoted by cpal before the
                    // loop; on Linux this is the SCHED_FIFO call. A refusal is recorded
                    // (the status carries `realtimeDenied`) and the stream plays on.
                    if !stats.rt_attempted.swap(true, Ordering::AcqRel) && !promote_device_thread()
                    {
                        stats.rt_denied.store(true, Ordering::Relaxed);
                    }
                    // Latency telemetry: the block is one device period (channels are
                    // always 2 here), and the backend's `playback − callback` is the
                    // device delay (ALSA: queued buffer + hardware). The lead is stored
                    // as the current value, not a max: it is the delay right now.
                    let block = (data.len() / 2) as u64;
                    if block > 0 {
                        stats.block_frames.fetch_max(block, Ordering::Relaxed);
                    }
                    let ts = info.timestamp();
                    let lead = ts
                        .playback
                        .saturating_duration_since(ts.callback)
                        .as_nanos();
                    if lead > 0 {
                        let lead = u64::try_from(lead).unwrap_or(u64::MAX);
                        stats.device_lead_ns.store(lead, Ordering::Relaxed);
                    }
                    // Where any silence in this block belongs (issue #49): read
                    // the producer's state once per block — startup before the
                    // first write, drain after `begin_drain`, else a real xrun.
                    let cause = classify_silence(
                        stats.primed.load(Ordering::Acquire),
                        stats.draining.load(Ordering::Acquire),
                    );
                    let mut under: u64 = 0;
                    let mut played: u64 = 0;
                    for sample in data.iter_mut() {
                        match consumer.pop() {
                            Ok(v) => {
                                // FromSample<f32> is infallible for the host
                                // formats we accept; clamp to finite f32 first.
                                let v = if v.is_finite() { v } else { 0.0 };
                                *sample = T::from_sample(v);
                                played += 1;
                            }
                            Err(_) => {
                                *sample = T::from_sample(0.0f32);
                                under += 1;
                            }
                        }
                    }
                    if played > 0 {
                        stats.samples_played.fetch_add(played, Ordering::Relaxed);
                    }
                    if under > 0 {
                        stats.record_silence(cause, under);
                    }
                },
                move |err: cpal::Error| {
                    // A refused real-time promotion is not a stream failure: the
                    // device still plays, just at normal priority. Record it so a
                    // status can say so instead of flagging the stream as broken.
                    if is_realtime_denial(&err) {
                        err_stats.rt_denied.store(true, Ordering::Relaxed);
                        return;
                    }
                    err_stats.stream_errors.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut slot) = last_error.lock() {
                        *slot = Some(format!("{err}"));
                    }
                },
                None,
            )
            .map_err(|e| format!("CpalSink: cannot build output stream: {e}"))
    }
}

impl AudioSink for CpalSink {
    /// Open the selected output device in stereo at `fs` (Hz). `channels` must
    /// be 2 (X left, Y right). An already-open sink is closed first.
    fn open(&mut self, fs: f64, channels: u16) -> Result<(), String> {
        if self.open {
            self.close();
        }
        if channels != 2 {
            return Err(format!(
                "CpalSink: only stereo (2-channel: X left, Y right) is supported, got {channels}"
            ));
        }
        let rate = whole_rate(fs)?;

        let host = cpal::default_host();
        let device = self.pick_device(&host)?;
        let name = device.to_string();
        let id = device
            .id()
            .map(|i| i.to_string())
            .unwrap_or_else(|_| String::new());

        let (choice, ranges) = self.choose_open_rate(&device, &name, rate)?;
        let device_rate = choice.device;
        let preference = [
            SampleFormat::F32,
            SampleFormat::I16,
            SampleFormat::I32,
            SampleFormat::F64,
            SampleFormat::U16,
            SampleFormat::U8,
            SampleFormat::I8,
            SampleFormat::I64,
            SampleFormat::U32,
            SampleFormat::U64,
        ];
        let format = preference
            .iter()
            .find(|want| ranges.iter().any(|r| r.sample_format() == **want))
            .copied()
            .unwrap_or_else(|| ranges[0].sample_format());

        let mut buffer_size = BufferSize::Default;
        if let Some(frames) = self.buffer_frames {
            check_buffer_frames(frames, &ranges, format, device_rate)?;
            buffer_size = BufferSize::Fixed(frames);
        }
        let config = StreamConfig {
            channels: 2,
            sample_rate: device_rate,
            buffer_size,
        };

        // Ring: explicit samples > milliseconds at the device rate > the default
        // (682.7 ms of stereo at 48 or 96 kHz — a safety cap, not a latency).
        let cap = ring_slots(device_rate, self.ring_samples, self.ring_ms)?;
        let (producer, consumer) = rtrb::RingBuffer::<f32>::new(cap);

        self.stats = Arc::new(StreamStats::default());
        self.last_error = Arc::new(Mutex::new(None));
        let stream = match format {
            SampleFormat::F32 => self.build_for_format::<f32>(&device, config, consumer),
            SampleFormat::F64 => self.build_for_format::<f64>(&device, config, consumer),
            SampleFormat::I16 => self.build_for_format::<i16>(&device, config, consumer),
            SampleFormat::I32 => self.build_for_format::<i32>(&device, config, consumer),
            SampleFormat::I8 => self.build_for_format::<i8>(&device, config, consumer),
            SampleFormat::U16 => self.build_for_format::<u16>(&device, config, consumer),
            SampleFormat::U8 => self.build_for_format::<u8>(&device, config, consumer),
            SampleFormat::I64 => self.build_for_format::<i64>(&device, config, consumer),
            SampleFormat::U32 => self.build_for_format::<u32>(&device, config, consumer),
            SampleFormat::U64 => self.build_for_format::<u64>(&device, config, consumer),
            other => {
                return Err(format!(
                    "CpalSink: device {name:?} only offered unsupported sample format {other:?} at {device_rate} Hz"
                ))
            }
        }?;
        stream
            .play()
            .map_err(|e| format!("CpalSink: cannot start stream on {name:?}: {e}"))?;

        self.stream = Some(stream);
        self.producer = Some(producer);
        self.device_name = name;
        self.device_id_active = id;
        self.sample_rate = device_rate;
        self.channels = 2;
        self.sample_format = format;
        self.ring_capacity_samples = cap;
        self.requested_rate = rate;
        // Same rate -> None -> the bit-exact bypass path (no conversion).
        self.resampler = StereoResampler::new(rate, device_rate);
        self.scratch.clear();
        self.in_scratch.clear();
        self.open = true;
        Ok(())
    }

    /// Queue one frame's interleaved XY samples (left = X, right = Y; `z` is
    /// ignored). All-or-nothing: if the ring lacks room for the whole frame the
    /// frame is refused with `Err` and nothing is queued — the caller paces to
    /// the device clock or checks [`queued_samples`](CpalSink::queued_samples).
    ///
    /// With a rate fallback active the frame is converted first (producer
    /// side, stereo-linked) and the room check uses [`slots_for`], the
    /// converted frame's upper bound.
    fn write(&mut self, frame: &Frame) -> Result<(), String> {
        if !self.open {
            return Err("CpalSink: write before open".to_string());
        }
        let expected = frame.n as usize * 2;
        if frame.xy.len() < expected {
            return Err(format!(
                "CpalSink: frame has {} xy samples, need {expected} (2 x n = 2 x {})",
                frame.xy.len(),
                frame.n
            ));
        }
        if expected == 0 {
            self.written += 1;
            return Ok(());
        }
        let need = self.slots_for(frame.n as usize);
        let free = self.producer.as_ref().map(|p| p.slots()).unwrap_or(0);
        if free < need {
            self.stats.rejected_full.fetch_add(1, Ordering::Relaxed);
            return Err(format!(
                "CpalSink: device ring full: need {need} samples, {free} free of {}",
                self.ring_capacity_samples
            ));
        }
        if let Some(rs) = self.resampler.as_mut() {
            // Sanitise before the converter: one NaN would poison its history.
            self.in_scratch.clear();
            self.in_scratch.extend(frame.xy[..expected].iter().map(|v| {
                if v.is_finite() {
                    *v
                } else {
                    0.0
                }
            }));
            self.scratch.clear();
            rs.process(&self.in_scratch, &mut self.scratch);
            let Some(producer) = self.producer.as_mut() else {
                return Err("CpalSink: write before open".to_string());
            };
            for &v in &self.scratch {
                if producer.push(v).is_err() {
                    // Unreachable after the `slots_for` check; keep the path total.
                    return Err("CpalSink: ring push failed unexpectedly".to_string());
                }
            }
            // The chunk has been queued: drop it from the scratch, or `flush` would see it
            // as a pending tail and push the last chunk again instead of the converter's.
            self.scratch.clear();
            // The producer is primed: silence from here is an xrun, not startup.
            self.stats.primed.store(true, Ordering::Release);
            self.written += 1;
            return Ok(());
        }
        let Some(producer) = self.producer.as_mut() else {
            return Err("CpalSink: write before open".to_string());
        };
        for &v in &frame.xy[..expected] {
            let v = if v.is_finite() { v } else { 0.0 };
            if producer.push(v).is_err() {
                // Unreachable after the free-space check; keep the error path total.
                return Err("CpalSink: ring push failed unexpectedly".to_string());
            }
        }
        // The producer is primed: silence from here is an xrun, not startup.
        self.stats.primed.store(true, Ordering::Release);
        self.written += 1;
        Ok(())
    }

    /// Stop the stream (dropping it ends the device thread and returns the
    /// device to the system). The `written` counter is kept, like [`NullSink`].
    fn close(&mut self) {
        self.stream = None;
        self.producer = None;
        self.resampler = None;
        self.scratch.clear();
        self.in_scratch.clear();
        self.open = false;
    }
}

/// Box a fresh [`CpalSink`] as a trait object (the device-backed counterpart of
/// [`crate::device::default_sink`]).
pub fn cpal_sink() -> Box<dyn AudioSink> {
    Box::new(CpalSink::new())
}

/// List the host's output devices with their default configuration.
///
/// Errors when the host cannot enumerate devices; a device that vanishes while
/// listing is skipped rather than aborting the whole list.
pub fn output_devices() -> Result<Vec<DeviceInfo>, String> {
    let host = cpal::default_host();
    let default_id = host
        .default_output_device()
        .and_then(|d| d.id().ok())
        .map(|i| i.to_string());
    let mut out = Vec::new();
    let devices = host
        .devices()
        .map_err(|e| format!("cannot list output devices: {e}"))?;
    for dev in devices {
        if !dev.supports_output() {
            continue;
        }
        let Ok(id) = dev.id() else { continue };
        let id = id.to_string();
        let Ok(cfg) = dev.default_output_config() else {
            continue;
        };
        out.push(DeviceInfo {
            is_default: default_id.as_deref() == Some(id.as_str()),
            id,
            name: dev.to_string(),
            default_sample_rate: cfg.sample_rate(),
            default_channels: cfg.channels(),
            default_sample_format: format!("{:?}", cfg.sample_format()),
        });
    }
    Ok(out)
}

/// A requested sample rate as a whole number of Hz: the validation
/// [`AudioSink::open`] and [`CpalSink::negotiate_rate`] share.
fn whole_rate(fs: f64) -> Result<u32, String> {
    if !fs.is_finite() || fs <= 0.0 {
        return Err(format!(
            "CpalSink: sample rate must be finite and positive, got {fs}"
        ));
    }
    let fs_round = fs.round();
    if (fs - fs_round).abs() > 1e-6 || fs_round > u32::MAX as f64 {
        return Err(format!(
            "CpalSink: device sample rate must be a whole number of Hz, got {fs}"
        ));
    }
    Ok(fs_round as u32)
}

/// Resolve `requested` against a device's 2-channel sample-rate `ranges` into a
/// [`RateChoice`] — the rule [`AudioSink::open`] and [`CpalSink::negotiate_rate`]
/// apply, host-free so the negotiation a builder relies on can be pinned without a
/// sound card (issue #39). A rate a range covers is exact; otherwise
/// [`pick_device_rate`]'s fallback (the device default when covered, else the nearest
/// endpoint) is chosen with `exact = false`. `None` when there is no range at all.
pub fn resolve_rate(
    requested: u32,
    default_rate: Option<u32>,
    ranges: &[(u32, u32)],
) -> Option<RateChoice> {
    let device = pick_device_rate(requested, default_rate, ranges)?;
    Some(RateChoice {
        requested,
        device,
        exact: device == requested,
    })
}

/// Pick the device rate for a `requested` rate the device does not offer:
/// the device default rate when any 2-channel range covers it, else the
/// nearest 2-channel range endpoint (log distance, ties to the lower rate).
/// `ranges` are the `(min, max)` sample-rate bounds of the 2-channel
/// configurations the device reports. `None` when there are no ranges.
fn pick_device_rate(
    requested: u32,
    default_rate: Option<u32>,
    ranges: &[(u32, u32)],
) -> Option<u32> {
    if ranges
        .iter()
        .any(|&(lo, hi)| lo <= requested && requested <= hi)
    {
        return Some(requested);
    }
    if let Some(d) = default_rate {
        if ranges.iter().any(|&(lo, hi)| lo <= d && d <= hi) {
            return Some(d);
        }
    }
    let mut best: Option<(f64, u32)> = None;
    for &(lo, hi) in ranges {
        for cand in [lo, hi] {
            if cand == 0 {
                continue;
            }
            let dist = (f64::from(cand) / f64::from(requested))
                .max(f64::from(requested) / f64::from(cand));
            let better = match best {
                None => true,
                Some((bd, br)) => dist < bd || (dist == bd && cand < br),
            };
            if better {
                best = Some((dist, cand));
            }
        }
    }
    best.map(|(_, r)| r)
}

/// Validate a `BufferSize::Fixed(frames)` request against the buffer-size
/// ranges the device reports for the 2-channel configs at the chosen format.
/// `Unknown` (the platform cannot say) accepts the request; a range that does
/// not contain `frames` is an error naming what the device accepts.
fn check_buffer_frames(
    frames: u32,
    ranges: &[cpal::SupportedStreamConfigRange],
    format: SampleFormat,
    device_rate: u32,
) -> Result<(), String> {
    if frames == 0 {
        return Err("CpalSink: buffer frames must be at least 1".to_string());
    }
    let sizes: Vec<SupportedBufferSize> = ranges
        .iter()
        .filter(|r| r.sample_format() == format)
        .map(|r| *r.buffer_size())
        .collect();
    if sizes.is_empty()
        || sizes
            .iter()
            .any(|s| matches!(s, SupportedBufferSize::Unknown))
    {
        return Ok(());
    }
    if sizes.iter().any(|s| {
        matches!(s, SupportedBufferSize::Range { min, max } if *min <= frames && frames <= *max)
    }) {
        return Ok(());
    }
    let desc = sizes
        .iter()
        .map(|s| match s {
            SupportedBufferSize::Range { min, max } => format!("{min}..{max}"),
            SupportedBufferSize::Unknown => "unknown".to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "CpalSink: buffer {frames} frames is outside the device's supported range ({desc} frames) at {device_rate} Hz"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Hardware tests share the machine's one default ALSA device; the audio
    /// host does not like several streams opening/excluding each other at once
    /// (the parallel test harness can deadlock inside ALSA). Serialise them.
    static DEVICE_LOCK: Mutex<()> = Mutex::new(());

    fn device_guard() -> std::sync::MutexGuard<'static, ()> {
        DEVICE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// True when this host can open a real output stream. Tests skip otherwise
    /// (containers/CI without a sound card still pass `cargo test`).
    fn device_available() -> bool {
        let host = cpal::default_host();
        let Some(dev) = host.default_output_device() else {
            return false;
        };
        dev.supported_output_configs()
            .map(|mut it| {
                it.any(|r| {
                    r.channels() == 2
                        && r.min_sample_rate() <= 48_000
                        && 48_000 <= r.max_sample_rate()
                })
            })
            .unwrap_or(false)
    }

    fn frame(index: u64, n: u32, value: f32) -> Frame {
        let mut xy = Vec::with_capacity(2 * n as usize);
        for _ in 0..n {
            xy.push(value);
            xy.push(-value);
        }
        Frame::from_xy(index, n, xy)
    }

    #[test]
    fn cpal_write_before_open_is_err() {
        let mut sink = CpalSink::new();
        assert!(!sink.open);
        assert!(sink.write(&frame(0, 8, 0.1)).is_err());
        assert_eq!(sink.written, 0);
    }

    #[test]
    fn cpal_rejects_bad_open_parameters() {
        let mut sink = CpalSink::new();
        let e = sink.open(48_000.0, 1).unwrap_err();
        assert!(e.contains("stereo"), "{e}");
        assert!(sink
            .open(0.0, 2)
            .unwrap_err()
            .contains("finite and positive"));
        assert!(sink.open(f64::NAN, 2).is_err());
        assert!(sink.open(48_000.5, 2).unwrap_err().contains("whole number"));
        assert!(!sink.open);
    }

    #[test]
    fn cpal_unknown_device_is_err_not_panic() {
        let mut sink = CpalSink::new().with_device("no-such-device-xyz");
        let e = sink.open(48_000.0, 2).unwrap_err();
        assert!(e.contains("no output device matches"), "{e}");
        assert!(!sink.open);
    }

    /// The default ring is 682.7 ms of stereo at 48/96 kHz (743.0 ms at 44.1/88.2) —
    /// a safety cap, not the "half a second" the comment used to claim. Pinned so the
    /// number in the docs and the issue cannot drift from the expression.
    #[test]
    fn default_ring_slots_is_the_documented_size() {
        assert_eq!(default_ring_slots(44_100), 65_536);
        assert_eq!(default_ring_slots(48_000), 65_536);
        assert_eq!(default_ring_slots(88_200), 131_072);
        assert_eq!(default_ring_slots(96_000), 131_072);
        let ms = |rate: u32| default_ring_slots(rate) as f64 / (2.0 * f64::from(rate)) * 1000.0;
        assert!((ms(96_000) - 682.67).abs() < 0.01, "96k: {} ms", ms(96_000));
        assert!((ms(48_000) - 682.67).abs() < 0.01, "48k: {} ms", ms(48_000));
        assert!(
            (ms(44_100) - 743.04).abs() < 0.01,
            "44.1k: {} ms",
            ms(44_100)
        );
        for rate in [44_100u32, 48_000, 88_200, 96_000] {
            assert!(
                ms(rate) > 600.0,
                "{rate} Hz: {} ms is not half a second",
                ms(rate)
            );
        }
    }

    /// `ring_slots` is the `open` policy without a device: explicit samples, else
    /// milliseconds at the device rate, else the default; a bad ms is an error.
    #[test]
    fn ring_slots_prefers_samples_then_ms_then_default() {
        assert_eq!(ring_slots(96_000, 8192, Some(1.0)).unwrap(), 8192);
        assert_eq!(ring_slots(96_000, 0, Some(66.7)).unwrap(), 12_806);
        assert_eq!(ring_slots(48_000, 0, Some(66.7)).unwrap(), 6_403);
        assert_eq!(ring_slots(48_000, 0, None).unwrap(), 65_536);
        assert!(ring_slots(48_000, 0, Some(0.0)).is_err());
        assert!(ring_slots(48_000, 0, Some(-1.0)).is_err());
        assert!(ring_slots(48_000, 0, Some(f64::NAN)).is_err());
        // a sub-millisecond request still leaves room for one push
        assert_eq!(ring_slots(96_000, 0, Some(0.001)).unwrap(), 2);
    }

    /// The callback telemetry reads as unknown (0) until a device has run.
    #[test]
    fn callback_telemetry_is_zero_before_open() {
        let sink = CpalSink::new();
        assert_eq!(sink.block_frames(), 0);
        assert_eq!(sink.device_latency_ms(), 0.0);
        assert_eq!(sink.underruns(), UnderrunCounts::default());
        assert_eq!(sink.underrun_samples(), 0);
        assert!(!sink.realtime_denied());
    }

    /// Silence is classified from the producer's state, not lumped (issue #49):
    /// startup before the first write, drain once `begin_drain` was called, a
    /// real xrun for a primed producer that fell behind.
    #[test]
    fn silence_is_classified_startup_drain_or_xrun() {
        assert_eq!(classify_silence(false, false), SilenceCause::Startup);
        assert_eq!(classify_silence(false, true), SilenceCause::Startup);
        assert_eq!(classify_silence(true, false), SilenceCause::Xrun);
        assert_eq!(classify_silence(true, true), SilenceCause::Drain);
        let c = UnderrunCounts {
            startup: 8,
            drain: 32,
            xrun: 4,
        };
        assert_eq!(c.total(), 44);
        assert_eq!(UnderrunCounts::default().total(), 0);
    }

    /// The sink's counters are fed through the same entry points the callback
    /// uses: each cause lands in its own bucket, `underrun_samples()` is their
    /// sum (the pre-#49 single counter), and `begin_drain` moves the stream from
    /// xrun to drain. Host-free — the device-gated test below proves the
    /// callback itself reaches these counters.
    #[test]
    fn underrun_counters_split_by_cause_and_sum() {
        let mut sink = CpalSink::new();
        assert_eq!(sink.underruns(), UnderrunCounts::default());
        assert_eq!(sink.underrun_samples(), 0);
        let cause = |sink: &CpalSink| {
            classify_silence(
                sink.stats.primed.load(Ordering::Acquire),
                sink.stats.draining.load(Ordering::Acquire),
            )
        };
        // Nothing written yet: silence is startup.
        let c = cause(&sink);
        sink.stats.record_silence(c, 64);
        // Primed, not draining: silence is an xrun.
        sink.stats.primed.store(true, Ordering::Release);
        let c = cause(&sink);
        sink.stats.record_silence(c, 100);
        // The producer finished: silence is the drain tail.
        sink.begin_drain();
        let c = cause(&sink);
        sink.stats.record_silence(c, 32);

        assert_eq!(
            sink.underruns(),
            UnderrunCounts {
                startup: 64,
                drain: 32,
                xrun: 100,
            }
        );
        assert_eq!(sink.underrun_samples(), 196);
    }

    /// A refused real-time promotion is recognised by kind so the stream keeps
    /// playing at normal priority instead of being flagged as failed; any other
    /// cpal error stays a stream error.
    #[test]
    fn realtime_denied_error_is_not_a_stream_failure() {
        let denial = cpal::Error::new(cpal::ErrorKind::RealtimeDenied);
        assert!(is_realtime_denial(&denial));
        assert!(!is_realtime_denial(&cpal::Error::new(
            cpal::ErrorKind::Xrun
        )));
        assert!(!is_realtime_denial(&cpal::Error::new(
            cpal::ErrorKind::DeviceNotAvailable
        )));
    }

    /// The Linux promotion asks for a priority inside the `SCHED_FIFO` range and
    /// clamps a bad value instead of failing the call; the promotion helper itself
    /// returns a verdict without panicking on whatever privileges the test runner
    /// has (granted → real-time, refused → false, never a crash).
    #[test]
    fn realtime_priority_is_clamped_and_reported_not_panicking() {
        assert_eq!(clamp_rt_priority(LINUX_RT_PRIORITY), LINUX_RT_PRIORITY);
        assert_eq!(clamp_rt_priority(0), 1);
        assert_eq!(clamp_rt_priority(-5), 1);
        assert_eq!(clamp_rt_priority(200), 99);
        // Whatever the environment grants, the call answers a bool.
        let _verdict: bool = promote_device_thread();
    }

    /// On a real device (issue #49): callbacks before the first write are
    /// startup silence; silence after `begin_drain` is the drain tail; a run
    /// that wrote and played never reports a real xrun. Skips without a device.
    #[test]
    fn cpal_device_underruns_split_startup_and_drain() {
        let _device_guard = device_guard();
        if !device_available() {
            eprintln!("skipping cpal_device_underruns_split_startup_and_drain: no device");
            return;
        }
        let mut sink = CpalSink::new().with_ring_ms(100.0);
        sink.open(48_000.0, 2).expect("open");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while sink.callbacks() < 3 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(sink.callbacks() >= 3, "callbacks must run before any write");
        let startup = sink.underruns();
        assert!(
            startup.startup > 0,
            "silence before the first write is startup: {startup:?}"
        );
        assert_eq!(
            startup.xrun, 0,
            "no producer yet is not an xrun: {startup:?}"
        );
        assert_eq!(startup.drain, 0, "not draining yet: {startup:?}");

        let before = sink.callbacks();
        sink.write(&frame(0, 1_600, 0.1)).expect("write frame");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while sink.samples_played() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(sink.samples_played() > 0, "the frame must reach the device");
        sink.begin_drain();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while sink.callbacks() < before + 12 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let after = sink.underruns();
        assert!(
            after.drain > 0,
            "silence after begin_drain is drain: {after:?}"
        );
        assert_eq!(after.xrun, 0, "the written frame must not xrun: {after:?}");
        assert!(after.startup >= startup.startup, "{after:?}");
        eprintln!(
            "underruns: startup {} drain {} xrun {} · realtime_denied {}",
            after.startup,
            after.drain,
            after.xrun,
            sink.realtime_denied()
        );
        sink.close();
    }

    #[test]
    fn cpal_open_write_close_against_default_device() {
        let _device_guard = device_guard();
        if !device_available() {
            eprintln!(
                "skipping cpal_open_write_close_against_default_device: no ALSA output device"
            );
            return;
        }
        let mut sink = CpalSink::new().with_ring_samples(8192);
        sink.open(48_000.0, 2)
            .expect("open default device at 48k stereo");
        assert!(sink.open);
        assert_eq!(sink.sample_rate(), 48_000);
        assert_eq!(sink.channels(), 2);
        assert!(!sink.device_name().is_empty());
        assert_eq!(sink.ring_capacity_samples(), 8192);

        // Two 8-sample frames = 32 stereo samples fit easily in 8192.
        sink.write(&frame(0, 8, 0.25)).expect("write frame 0");
        sink.write(&frame(1, 8, -0.25)).expect("write frame 1");
        assert_eq!(sink.written, 2);
        assert_eq!(sink.queued_samples(), 32);

        // A freshly opened stream can take a moment to spin up, especially the first
        // one in a process (WASAPI on Windows: measured 173 ms from `open` to the
        // first callback cold, 35-42 ms warm). A fixed 100 ms sleep fails that cold
        // first run, so poll for the callback with a deadline.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while sink.callbacks() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            sink.callbacks() > 0,
            "callback must run while the stream plays (no callback within 3 s)"
        );
        assert_eq!(
            sink.stream_errors(),
            0,
            "last error: {:?}",
            sink.last_error()
        );

        sink.close();
        assert!(!sink.open);
        assert_eq!(sink.written, 2);
        assert!(
            sink.write(&frame(2, 8, 0.1)).is_err(),
            "closed sink rejects writes"
        );
    }

    #[test]
    fn cpal_ring_full_is_reported_without_partial_writes() {
        let _device_guard = device_guard();
        if !device_available() {
            eprintln!("skipping cpal_ring_full_is_reported_without_partial_writes: no device");
            return;
        }
        // 512-sample ring; a 200-sample frame needs 400 slots, so the second
        // frame must be refused whole even if the callback drains a little.
        let mut sink = CpalSink::new().with_ring_samples(512);
        sink.open(48_000.0, 2).expect("open");
        let f = frame(0, 200, 0.1);
        sink.write(&f).expect("first frame fits");
        let before = sink.queued_samples();
        // Second write may fit if the callback drained enough; write until a
        // full rejection is observed, checking no partial queue growth.
        let mut saw_full = false;
        for i in 0..200 {
            match sink.write(&f) {
                Ok(()) => {}
                Err(e) => {
                    assert!(e.contains("ring full"), "{e}");
                    saw_full = true;
                    let after = sink.queued_samples();
                    assert!(after <= 512, "queue never exceeds capacity");
                    assert_eq!(before % 2, 0);
                    break;
                }
            }
            if i == 199 {
                eprintln!("note: callback drained faster than the loop filled the ring");
            }
        }
        assert!(
            saw_full,
            "a 512-sample ring must reject a burst of 200-sample frames"
        );
        assert!(sink.rejected_full() >= 1);
        assert_eq!(sink.stream_errors(), 0);
        sink.close();
    }

    /// The callback records its block size (one device period) and the backend's
    /// device lead (`playback − callback`) — the two terms a status report adds to
    /// the ring fill. A backend that reports no timestamp leaves the lead at 0
    /// (unknown), which is allowed here; the laptop row reads the real number.
    #[test]
    fn cpal_callback_records_block_frames_and_device_lead() {
        let _device_guard = device_guard();
        if !device_available() {
            eprintln!("skipping cpal_callback_records_block_frames_and_device_lead: no device");
            return;
        }
        let mut sink = CpalSink::new().with_ring_ms(200.0);
        sink.open(48_000.0, 2)
            .expect("open default device at 48k stereo");
        assert_eq!(sink.ring_capacity_samples(), 19_200);
        let f = frame(0, 1_600, 0.1);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while sink.callbacks() < 4 && std::time::Instant::now() < deadline {
            let _ = sink.write(&f);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            sink.callbacks() >= 4,
            "callbacks must run while the stream plays"
        );
        let block = sink.block_frames();
        assert!((64..=8_192).contains(&block), "block {block} frames");
        let lead = sink.device_latency_ms();
        assert!((0.0..200.0).contains(&lead), "device lead {lead} ms");
        eprintln!("device block {block} frames, device lead {lead:.1} ms");
        sink.close();
    }

    #[test]
    fn cpal_unsupported_rate_lists_supported_and_errors() {
        let _device_guard = device_guard();
        if !device_available() {
            eprintln!("skipping cpal_unsupported_rate_lists_supported_and_errors: no device");
            return;
        }
        // 1 Hz is below ALSA's practical range for this card only if the device
        // rejects it; the mock-free check is that either it opens or errors
        // cleanly (never panics). Use an absurd rate that no device supports.
        // Strict mode keeps the pre-fallback contract: an unsupported rate is
        // an error that lists what the device does offer.
        let mut sink = CpalSink::new().with_strict_rate(true);
        match sink.open(1_000_000_000.0, 2) {
            Ok(()) => {
                // A driver claiming 1 GHz is fine; just close it again.
                sink.close();
            }
            Err(e) => {
                assert!(
                    e.contains("no 2-channel configuration") || e.contains("cannot build"),
                    "{e}"
                );
                assert!(!sink.open);
            }
        }
    }

    #[test]
    fn cpal_unsupported_rate_falls_back_and_reports_it() {
        let _device_guard = device_guard();
        if !device_available() {
            eprintln!("skipping cpal_unsupported_rate_falls_back_and_reports_it: no device");
            return;
        }
        // No device offers 1 GHz: the default policy picks the device's own
        // rate and resamples, and says so through the accessors.
        let mut sink = CpalSink::new();
        match sink.open(1_000_000_000.0, 2) {
            Ok(()) => {
                assert_eq!(sink.requested_rate(), 1_000_000_000);
                assert_ne!(sink.sample_rate(), 1_000_000_000);
                assert_eq!(sink.channels(), 2);
                assert!(sink.resampled());
                assert!(sink.resampler_taps().unwrap() >= 32);
                // The reservation is an upper bound on the *converted* frame, not a fixed
                // 16 slots: at ~20 800:1 downsampling 8 input pairs convert to one pair and
                // `slots_for(8) = 2·max_out_len(8) = 6`, which covers it exactly.
                let pairs = (sink.device_samples(8) / 2) as usize;
                assert!(pairs >= 1, "8 input pairs convert to at least one pair");
                assert!(
                    sink.slots_for(8) >= 2 * pairs,
                    "slots_for(8) = {} must cover {pairs} converted pair(s)",
                    sink.slots_for(8)
                );
                // `device_samples` is `2·ceil(pairs·dst/src)` — integer division of the
                // whole product would floor 0.077 to 0.
                let want_pairs = (1600u128 * u128::from(sink.sample_rate()))
                    .div_ceil(u128::from(sink.requested_rate()))
                    as u64;
                assert_eq!(sink.device_samples(1600), 2 * want_pairs);
                sink.close();
                assert!(!sink.resampled(), "closing drops the converter");
            }
            Err(e) => panic!("a supported fallback rate exists on this device: {e}"),
        }
    }

    #[test]
    fn cpal_pick_device_rate_prefers_exact_then_default_then_nearest() {
        // Covered by a range -> the requested rate itself.
        assert_eq!(
            pick_device_rate(96_000, Some(48_000), &[(44_100, 48_000), (96_000, 96_000)]),
            Some(96_000)
        );
        // Not covered -> the device default when a range covers it.
        assert_eq!(
            pick_device_rate(96_000, Some(48_000), &[(44_100, 48_000)]),
            Some(48_000)
        );
        // No default rate -> the nearest endpoint (log distance).
        assert_eq!(
            pick_device_rate(96_000, None, &[(44_100, 48_000)]),
            Some(48_000)
        );
        assert_eq!(
            pick_device_rate(44_100, Some(48_000), &[(88_200, 96_000)]),
            Some(88_200)
        );
        // A default the device does not cover is skipped, nearest wins.
        assert_eq!(
            pick_device_rate(48_000, Some(192_000), &[(44_100, 48_000)]),
            Some(48_000)
        );
        // No 2-channel range at all -> no fallback.
        assert_eq!(pick_device_rate(96_000, Some(48_000), &[]), None);
    }

    /// The negotiation a builder runs before it builds its frame stream (issue #39):
    /// a 96 kHz request against a 48 kHz-only device resolves to the device's 48 kHz
    /// rate with `exact = false` — the signal to rebuild the frames at `N = fs_device /
    /// fps` instead of resampling a 96 kHz frame behind the sink's converter. A rate
    /// the device covers resolves to itself with `exact = true`.
    #[test]
    fn negotiate_rate_resolves_a_96k_request_on_a_48k_device() {
        // 96 kHz asked for, the device offers 44.1..48 kHz only -> 48 kHz fallback.
        assert_eq!(
            resolve_rate(96_000, Some(48_000), &[(44_100, 48_000)]),
            Some(RateChoice {
                requested: 96_000,
                device: 48_000,
                exact: false
            })
        );
        // Same fallback without a default rate: the nearest covered endpoint.
        assert_eq!(
            resolve_rate(96_000, None, &[(44_100, 48_000)]),
            Some(RateChoice {
                requested: 96_000,
                device: 48_000,
                exact: false
            })
        );
        // A device that covers 96 kHz takes the request exactly.
        assert_eq!(
            resolve_rate(96_000, Some(48_000), &[(44_100, 48_000), (96_000, 96_000)]),
            Some(RateChoice {
                requested: 96_000,
                device: 96_000,
                exact: true
            })
        );
        // 48 kHz request on a 48 kHz device is exact — no conversion either way.
        assert_eq!(
            resolve_rate(48_000, Some(48_000), &[(44_100, 48_000)]),
            Some(RateChoice {
                requested: 48_000,
                device: 48_000,
                exact: true
            })
        );
        // No 2-channel range: nothing to negotiate.
        assert_eq!(resolve_rate(96_000, Some(48_000), &[]), None);
    }

    /// `negotiate_rate` validates like `open` (bad rates, unknown device) and, on a
    /// host with an output device, reports the rate `open` then takes without a
    /// converter: `open(choice.device, 2)` leaves `resampled()` false (issue #39).
    #[test]
    fn cpal_negotiate_rate_matches_open_and_lands_on_the_exact_path() {
        // Validation before any device is touched — host-free.
        let sink = CpalSink::new();
        assert!(sink
            .negotiate_rate(0.0)
            .unwrap_err()
            .contains("finite and positive"));
        assert!(sink.negotiate_rate(f64::NAN).is_err());
        assert!(sink
            .negotiate_rate(48_000.5)
            .unwrap_err()
            .contains("whole number"));
        let unknown = CpalSink::new().with_device("no-such-device-xyz");
        assert!(unknown
            .negotiate_rate(48_000.0)
            .unwrap_err()
            .contains("no output device matches"));

        let _device_guard = device_guard();
        if !device_available() {
            eprintln!(
                "skipping cpal_negotiate_rate_matches_open_and_lands_on_the_exact_path: no ALSA output device"
            );
            return;
        }
        let mut sink = CpalSink::new();
        let choice = sink.negotiate_rate(96_000.0).expect("negotiate 96 kHz");
        assert_eq!(choice.requested, 96_000);
        assert!(choice.device >= 8_000, "device rate {}", choice.device);
        assert_eq!(choice.exact, choice.device == 96_000);
        // Opening at the negotiated rate is the exact (no-resampler) path.
        sink.open(f64::from(choice.device), 2)
            .expect("open the negotiated rate");
        assert_eq!(sink.sample_rate(), choice.device);
        assert!(
            !sink.resampled(),
            "opening at the negotiated rate must not build a converter"
        );
        sink.close();
    }

    #[test]
    fn cpal_check_buffer_frames_validates_the_device_range() {
        let range = |buf: SupportedBufferSize| {
            cpal::SupportedStreamConfigRange::new(2, 48_000, 48_000, buf, SampleFormat::F32)
        };
        let r = vec![range(SupportedBufferSize::Range {
            min: 256,
            max: 4096,
        })];
        assert!(check_buffer_frames(256, &r, SampleFormat::F32, 48_000).is_ok());
        assert!(check_buffer_frames(4096, &r, SampleFormat::F32, 48_000).is_ok());
        let e = check_buffer_frames(64, &r, SampleFormat::F32, 48_000).unwrap_err();
        assert!(e.contains("256..4096"), "{e}");
        assert!(check_buffer_frames(0, &r, SampleFormat::F32, 48_000).is_err());
        // Unknown: the platform cannot report a range -> accept the request.
        let u = vec![range(SupportedBufferSize::Unknown)];
        assert!(check_buffer_frames(64, &u, SampleFormat::F32, 48_000).is_ok());
        // No range for the chosen format -> nothing to validate against.
        assert!(check_buffer_frames(64, &r, SampleFormat::I16, 48_000).is_ok());
    }

    #[test]
    fn cpal_output_devices_lists_default() {
        let _device_guard = device_guard();
        if !device_available() {
            eprintln!("skipping cpal_output_devices_lists_default: no device");
            return;
        }
        let devices = output_devices().expect("enumerate output devices");
        assert!(
            !devices.is_empty(),
            "at least the default device must be listed"
        );
        let d = devices
            .iter()
            .find(|d| d.is_default)
            .expect("one default device");
        assert!(!d.id.is_empty());
        assert!(d.default_channels >= 1);
        assert!(d.default_sample_rate > 0);
    }

    /// `slots_for(n)` is an upper bound on what one `write` of `n` sample pairs emits
    /// through the converter — the contract the ring reservation relies on. Checked
    /// host-free for the ratios a rate fallback can produce (both directions, the
    /// 44.1 kHz family, and the absurd 1 GHz request of the fallback test).
    #[test]
    fn slots_for_is_an_upper_bound_on_the_converted_frame() {
        for (src, dst) in [
            (96_000u32, 48_000u32),
            (48_000, 192_000),
            (48_000, 44_100),
            (44_100, 48_000),
            (1_000_000_000, 48_000),
        ] {
            let mut sink = CpalSink::new();
            sink.resampler = StereoResampler::new(src, dst);
            assert!(sink.resampled(), "{src} -> {dst} builds a converter");
            for n in [1usize, 8, 64, 1024, 4096] {
                let mut rs = StereoResampler::new(src, dst).expect("the converter builds");
                let mut out = Vec::new();
                rs.process(&vec![0.0f32; 2 * n], &mut out);
                assert!(
                    sink.slots_for(n) >= out.len(),
                    "{src} -> {dst}, n {n}: slots_for {} < converted frame {}",
                    sink.slots_for(n),
                    out.len()
                );
            }
        }
        // Without a converter the reservation is exactly the frame.
        let sink = CpalSink::new();
        assert!(!sink.resampled());
        assert_eq!(sink.slots_for(8), 16);
    }

    /// A rate-fallback `write` must leave the scratch empty: `flush` only runs the
    /// converter's own tail when the scratch is empty, so a chunk left behind used to be
    /// pushed a second time in place of that tail.
    #[test]
    fn write_clears_the_scratch_and_flush_emits_the_converters_tail() {
        let mut sink = CpalSink::new();
        let (producer, mut consumer) = rtrb::RingBuffer::<f32>::new(8192);
        sink.producer = Some(producer);
        sink.ring_capacity_samples = 8192;
        sink.requested_rate = 96_000;
        sink.sample_rate = 48_000;
        sink.channels = 2;
        sink.resampler = StereoResampler::new(96_000, 48_000);
        sink.open = true;

        let f0 = frame(0, 64, 0.25);
        let f1 = frame(1, 64, -0.5);
        sink.write(&f0).expect("first frame");
        assert!(
            sink.scratch.is_empty(),
            "write must not leave a converted chunk in the scratch"
        );
        sink.write(&f1).expect("second frame");
        assert!(sink.scratch.is_empty());
        sink.flush().expect("flush");

        let mut got = Vec::new();
        while let Ok(v) = consumer.pop() {
            got.push(v);
        }

        // Reference: the same two frames through a fresh converter, then its flush tail.
        let mut rs = StereoResampler::new(96_000, 48_000).expect("the converter builds");
        let mut want: Vec<f32> = Vec::new();
        for f in [&f0, &f1] {
            rs.process(&f.xy, &mut want);
        }
        rs.flush(&mut want);
        assert_eq!(
            got.len(),
            want.len(),
            "the sink emitted {} samples, the converter's stream is {}",
            got.len(),
            want.len()
        );
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            assert_eq!(g.to_bits(), w.to_bits(), "sample {i}: {g} != {w}");
        }
        assert_eq!(
            got.len() as u64,
            sink.device_samples(128),
            "the stream is device_samples(128)"
        );

        // A second flush has nothing left to emit: the converter's tail was consumed.
        sink.flush().expect("second flush");
        assert!(
            consumer.pop().is_err(),
            "a second flush must not queue anything"
        );
    }
}
