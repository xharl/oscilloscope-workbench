//! Visual-thread consumer of the show plugin's audio ring.
//!
//! The audio callback only copies samples into the lock-free SPSC [`Ring`] (see
//! [`crate::process_block`]); this module is the other end, owned by the visual thread:
//!
//! ```text
//! Ring (interleaved stereo f32) ──pop_into──▶ TapConsumer::drain ──▶ owb_react::Tap
//! │ Vec<TapFrame>
//! TapConsumer::events ▼
//! owb_react::AudioBridge ──▶ Vec<AudioEvent>
//! ```
//!
//! It is the same `owb_react::Tap` and `owb_react::AudioBridge` the CLI's
//! `owb show --dry --tap <wav>` replay drives through [`owb_react::replay_wav`], so the
//! live ring path and the offline replay path produce the same [`owb_react::TapFrame`]s for
//! the same samples. Nothing here is called from the audio thread: `drain` and `events` may
//! allocate inside `Tap`, `out_frames` / `out` and the bridge's per-frame event vector, but
//! `process` / `process_block` never touch [`TapConsumer`] or `owb_react`.
//!
//! # Chunking and the lone-sample rule
//!
//! [`TapConsumer::drain`] pops the ring in fixed chunks of `samples_per_frame * 2` samples
//! (one analysis frame of stereo pairs; at 48 kHz / 60 fps that is 1600 samples) into a
//! pre-sized `scratch` buffer and feeds each pop to [`owb_react::Tap::push_samples`] with
//! `channels = 2`. The tap is streaming and chunk-agnostic at whole interleaved groups
//! (`s6-02`), so the pop size and ring push chunking never change a frame: the frame grid,
//! filter state and histories carry across calls, and only the trailing partial frame waits
//! for the next drain.
//!
//! The channels argument is always 2 (the layout [`Ring::push_interleaved`] and
//! [`crate::process_block`] push). A lone sample at the end of a pop — an odd pop count,
//! possible only if a producer pushed a mono buffer with [`Ring::push_slice`] — is
//! **cleared** (dropped), not held for the next drain: `push_samples` receives the even
//! prefix `n & !1` and the odd tail is discarded. Holding it would pair it with the next
//! chunk's left channel and swap the interleaved L/R stream, corrupting the stereo layout;
//! `push_interleaved` never produces an odd count. The lone sample is lost, like the
//! newest samples a full ring drops.
//!
//! # Drops
//!
//! When the visual thread falls behind, the ring fills and the producer drops the newest
//! whole stereo pairs, counting them in [`Ring::drops`]. Those samples are simply missing
//! from the stream the tap sees — the tap produces finite, clamped frames for what it did
//! receive (its features are clamped to `0..1`, flux to `0..3`, phase to `0..1`), and the
//! missing audio shifts the frame boundaries after the gap. `drain` never panics on a
//! dropped/partial stream.

use owb_project::AudioEvent;
use owb_react::{AudioBridge, BridgeSettings, Tap, TapFrame, TapSettings};

use crate::ring::Ring;

/// Channels of the ring layout: stereo interleaved `[L0, R0, L1, R1, …]`, as pushed by
/// [`crate::process_block`] / `crate::tap`. Both [`TapConsumer::drain`] and the scratch
/// chunk size use this constant.
const CHANNELS: usize = 2;

/// Events the bridge emits per frame (onset, full-band level, low, mid, high).
const EVENTS_PER_FRAME: usize = 5;

/// Visual-side tap consumer: drains the plugin's interleaved stereo ring into
/// `owb_react::Tap` (the same tap the CLI `--tap` replay uses) and bridges frames to
/// `AudioEvent`s. Never called from the audio thread.
#[derive(Debug)]
pub struct TapConsumer {
    /// The streaming tap (`owb_react::Tap`), shared with the CLI replay path.
    tap: Tap,
    /// `TapFrame` → `AudioEvent`s (five per frame, default bridge settings: no hysteresis).
    bridge: AudioBridge,
    /// Fixed-size pop buffer, sized `samples_per_frame * CHANNELS` in [`TapConsumer::new`]
    /// and reused by every `drain`; never resized on the audio path (this is visual-side).
    scratch: Vec<f32>,
}

impl TapConsumer {
    /// Creates a consumer analysing at `sample_rate` Hz with `settings` (2 channels).
    ///
    /// `settings.sample_rate`, when positive, overrides the argument, exactly as
    /// [`owb_react::Tap::new`] does. The scratch buffer is sized to one analysis frame of
    /// stereo samples (`samples_per_frame() * 2`), and the bridge is
    /// `AudioBridge::new(BridgeSettings::default())` (hysteresis `0.0`), matching the CLI's
    /// one-bridge-per-replay setup.
    pub fn new(sample_rate: f64, settings: TapSettings) -> Self {
        let tap = Tap::new(sample_rate, settings);
        let chunk = tap
            .samples_per_frame()
            .saturating_mul(CHANNELS)
            .max(CHANNELS);
        let mut scratch = Vec::new();
        scratch.reserve(chunk);
        scratch.resize(chunk, 0.0);
        Self {
            tap,
            bridge: AudioBridge::new(BridgeSettings::default()),
            scratch,
        }
    }

    /// Drains every sample currently queued in `ring` through the tap, appending the
    /// completed [`TapFrame`]s to `out_frames`; returns how many frames were appended.
    ///
    /// Each `pop_into` call asks for `scratch.len()` samples (a whole number of analysis
    /// frames) and pushes the even prefix as 2-channel interleaved samples. A short read (the
    /// ring held fewer samples than a full chunk) is still pushed — the tap is streaming and
    /// chunk-agnostic, so those samples accumulate in the open frame and complete once the
    /// rest arrives — and a lone odd tail sample is cleared, not carried (see the module
    /// docs). An empty ring pushes nothing and returns 0 without touching `out_frames`.
    ///
    /// Visual side only: allocates inside `Tap` / `out_frames`; never call from the audio
    /// callback.
    pub fn drain(&mut self, ring: &Ring, out_frames: &mut Vec<TapFrame>) -> usize {
        let mut total = 0usize;
        loop {
            let n = ring.pop_into(&mut self.scratch);
            if n == 0 {
                break;
            }
            // Channels are always 2: keep the even prefix, clear a lone odd tail sample.
            let even = n - (n % CHANNELS);
            if even > 0 {
                let frames = self.tap.push_samples(&self.scratch[..even], CHANNELS);
                total += frames.len();
                out_frames.extend(frames);
            }
        }
        total
    }

    /// Runs each frame through the bridge and appends its five [`AudioEvent`]s to `out`, in
    /// frame order.
    ///
    /// This is the direct `AudioBridge::events` loop the CLI replay performs; the caller
    /// hands the events to the show runtime (`ShowRuntime::on_audio`) on the visual thread.
    pub fn events(&mut self, frames: &[TapFrame], out: &mut Vec<AudioEvent>) {
        out.reserve(frames.len().saturating_mul(EVENTS_PER_FRAME));
        for frame in frames {
            out.extend(self.bridge.events(frame));
        }
    }

    /// The tap inside this consumer (effective sample rate, samples per frame, settings).
    pub fn tap(&self) -> &Tap {
        &self.tap
    }
}
