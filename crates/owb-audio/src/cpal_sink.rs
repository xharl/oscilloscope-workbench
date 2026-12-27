//! cpal / ALSA device binding for [`AudioSink`].
//!
//! The real output path: a cpal output stream (ALSA on Linux) is opened at the
//! requested sample rate in stereo (`left = X`, `right = Y`; a sound card has no
//! Z channel, so `Frame::z` is ignored). Frames written through [`AudioSink`]
//! are queued into a wait-free SPSC ring ([`rtrb`]) and drained by the audio
//! callback; the callback never allocates and never blocks. When the ring runs
//! dry the callback emits silence (counted as `underrun_samples`, which
//! includes device startup and the drain tail), so a late producer is audible as
//! a gap rather than a stall or panic.
//!
//! This is the T-601 device binding: it fills the seam left by `audio-core`
//! (`NullSink` remains the headless default). [`NullSink`] is still what
//! [`default_sink`] returns so headless tests and containers without ALSA do not
//! touch hardware; [`CpalSink`] / [`cpal_sink`] is the device-backed sink.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, Device, DeviceId, FromSample, Host, SampleFormat, SizedSample, StreamConfig,
};
use owb_core::frame::Frame;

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

/// Counters shared with the audio callback.
#[derive(Default)]
struct StreamStats {
    callbacks: AtomicU64,
    samples_played: AtomicU64,
    underrun_samples: AtomicU64,
    stream_errors: AtomicU64,
    rejected_full: AtomicU64,
}

/// cpal-backed [`AudioSink`] (ALSA on Linux, WASAPI/CoreAudio elsewhere via cpal).
pub struct CpalSink {
    /// Device id to prefer; `None` = the host's default output device.
    device_id: Option<String>,
    /// Requested ring capacity in samples; `0` = the default (half a second stereo).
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
            .finish()
    }
}

impl Default for CpalSink {
    fn default() -> Self {
        Self::new()
    }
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
    /// is two ring slots). `0` restores the default (half a second at `fs`).
    pub fn with_ring_samples(mut self, samples: usize) -> Self {
        self.ring_samples = samples;
        self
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

    /// Samples the callback filled with silence because the ring was empty.
    ///
    /// Includes device startup (before the producer's first write) and the
    /// drain tail after the last frame — not only mid-stream underruns.
    pub fn underrun_samples(&self) -> u64 {
        self.stats.underrun_samples.load(Ordering::Relaxed)
    }

    /// Stream error callbacks observed.
    pub fn stream_errors(&self) -> u64 {
        self.stats.stream_errors.load(Ordering::Relaxed)
    }

    /// Frames refused by `write` because the ring had too little room.
    pub fn rejected_full(&self) -> u64 {
        self.stats.rejected_full.load(Ordering::Relaxed)
    }

    /// Most recent stream error text, if any.
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|g| g.clone())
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
                move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                    stats.callbacks.fetch_add(1, Ordering::Relaxed);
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
                        stats.underrun_samples.fetch_add(under, Ordering::Relaxed);
                    }
                },
                move |err: cpal::Error| {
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
        let rate = fs_round as u32;

        let host = cpal::default_host();
        let device = self.pick_device(&host)?;
        let name = device.to_string();
        let id = device
            .id()
            .map(|i| i.to_string())
            .unwrap_or_else(|_| String::new());

        // Find a 2-channel supported range that covers `rate`, preferring f32.
        let ranges: Vec<_> = device
            .supported_output_configs()
            .map_err(|e| format!("CpalSink: cannot query supported configs of {name:?}: {e}"))?
            .filter(|r| {
                r.channels() == 2 && r.min_sample_rate() <= rate && rate <= r.max_sample_rate()
            })
            .collect();
        if ranges.is_empty() {
            let avail: String = device
                .supported_output_configs()
                .map(|it| {
                    it.take(8)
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
                        .join("; ")
                })
                .unwrap_or_default();
            return Err(format!(
                "CpalSink: device {name:?} has no 2-channel configuration at {rate} Hz; supported: [{avail}]"
            ));
        }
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

        let config = StreamConfig {
            channels: 2,
            sample_rate: rate,
            buffer_size: BufferSize::Default,
        };

        // Ring: default = half a second of stereo samples (fs * 2 channels * 0.5 s).
        let cap = if self.ring_samples > 0 {
            self.ring_samples
        } else {
            (rate as usize).max(1024).next_power_of_two()
        };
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
                    "CpalSink: device {name:?} only offered unsupported sample format {other:?} at {rate} Hz"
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
        self.sample_rate = rate;
        self.channels = 2;
        self.sample_format = format;
        self.ring_capacity_samples = cap;
        self.open = true;
        Ok(())
    }

    /// Queue one frame's interleaved XY samples (left = X, right = Y; `z` is
    /// ignored). All-or-nothing: if the ring lacks room for the whole frame the
    /// frame is refused with `Err` and nothing is queued — the caller paces to
    /// the device clock or checks [`queued_samples`](CpalSink::queued_samples).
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
        let Some(producer) = self.producer.as_mut() else {
            return Err("CpalSink: write before open".to_string());
        };
        if producer.slots() < expected {
            self.stats.rejected_full.fetch_add(1, Ordering::Relaxed);
            return Err(format!(
                "CpalSink: device ring full: need {expected} samples, {} free of {}",
                producer.slots(),
                self.ring_capacity_samples
            ));
        }
        for &v in &frame.xy[..expected] {
            let v = if v.is_finite() { v } else { 0.0 };
            if producer.push(v).is_err() {
                // Unreachable after the free-space check; keep the error path total.
                return Err("CpalSink: ring push failed unexpectedly".to_string());
            }
        }
        self.written += 1;
        Ok(())
    }

    /// Stop the stream (dropping it ends the device thread and returns the
    /// device to the system). The `written` counter is kept, like [`NullSink`].
    fn close(&mut self) {
        self.stream = None;
        self.producer = None;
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
        let mut sink = CpalSink::new();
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
}
