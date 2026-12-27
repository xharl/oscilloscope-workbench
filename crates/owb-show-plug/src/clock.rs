//! Host transport → Show clock.
//!
//! The show plugin follows the DAW transport: playing/stopped, tempo and beat position.
//! This module is the pure-logic half — [`ShowClock`] is one sample-accurate view of the
//! clock for a block and [`TransportView`] is a plain copy of the host transport fields the
//! plugin reads. Neither touches `nih_plug` types, so all the rules below are testable
//! host-free.
//!
//! # Rules
//!
//! - **Beat source order**: the host's `pos_beats` (when present and finite) is the beat at
//! the first sample of the block, and it snaps the running beat to it (a seek in the DAW
//! must move the show). Without a host position the clock free-runs from the plugin's
//! running beat ([`ShowClock::from_transport_continuing`]), advanced by [`ShowClock::advance`]
//! each block.
//! - **Tempo**: the host tempo when it is `Some`, finite and in `1..=1000` bpm, else the show
//! BPM (fallback [`ShowClock::FALLBACK_BPM`], 120). Tempo changes apply at the next block:
//! the beat *is* sample-accurate ([`ShowClock::beat_at`]), the tempo is constant inside a
//! block — there are no sample-accurate tempo ramps inside a block.
//! - **Playing**: the host's `playing`; while stopped the beat holds and the plugin stops
//! pushing to the ring (the visual side freezes, matching the show's transport-stop
//! semantics).
//! - **Sample rate**: the host's `sample_rate` when finite and positive, else the plugin's
//! stored rate ([`ShowClock::FALLBACK_SAMPLE_RATE`], 48 kHz).
//! - **Bar length**: the time-signature numerator, else 4.
//!
//! [`SharedClock`] is the lock-free hand-off from the audio thread to the visual side: the
//! beat and tempo are `AtomicU64` bit-casts of `f64` (so a value round-trips bit for bit),
//! plus an `AtomicBool` for `playing`. Publishing takes no lock, allocates nothing and logs
//! nothing — safe inside `process`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Smallest accepted host tempo in beats per minute (inclusive).
pub const MIN_BPM: f64 = 1.0;

/// Largest accepted host tempo in beats per minute (inclusive).
pub const MAX_BPM: f64 = 1000.0;

/// Fallback bar length when the host reports no usable time signature.
pub const DEFAULT_BAR_BEATS: f64 = 4.0;

/// One sample-accurate view of the show clock for a block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShowClock {
    /// Whether the transport is running. While false the beat holds and the ring push
    /// stops.
    pub playing: bool,
    /// Host tempo in beats per minute, else the show's fallback BPM.
    pub tempo_bpm: f64,
    /// Beat position at the FIRST sample of the block.
    pub beat: f64,
    /// Sample rate in Hertz (always finite and positive).
    pub sample_rate: f64,
    /// Time-signature numerator, i.e. beats per bar (4 if unknown).
    pub bar_beats: f64,
}

impl ShowClock {
    /// Default show tempo in beats per minute when the host reports none.
    pub const FALLBACK_BPM: f64 = 120.0;

    /// Sample rate used when neither the host nor the plugin stored a usable rate.
    pub const FALLBACK_SAMPLE_RATE: f64 = 48_000.0;

    /// Builds the clock for a block from the host transport (`t`) and the show's BPM.
    ///
    /// When the host reports no `pos_beats` the block starts at beat 0; the plugin uses
    /// [`ShowClock::from_transport_continuing`] with its running beat instead.
    pub fn from_transport(t: TransportView, fallback_bpm: f64) -> Self {
        Self::from_transport_continuing(t, fallback_bpm, 0.0)
    }

    /// Like [`ShowClock::from_transport`], but when the host reports no usable `pos_beats`
    /// the clock free-runs from `running_beat` (the plugin's own beat, carried from the end
    /// of the previous block). When the host does report a position it snaps to it.
    pub fn from_transport_continuing(
        t: TransportView,
        fallback_bpm: f64,
        running_beat: f64,
    ) -> Self {
        let tempo_bpm = resolve_bpm(t.tempo, fallback_bpm);
        let beat = match t.pos_beats {
            Some(beat) if beat.is_finite() => beat,
            _ if running_beat.is_finite() => running_beat,
            _ => 0.0,
        };
        let sample_rate = resolve_sample_rate(t.sample_rate as f64);
        let bar_beats = match t.time_sig_num {
            Some(num) if num > 0 => num as f64,
            _ => DEFAULT_BAR_BEATS,
        };
        Self {
            playing: t.playing,
            tempo_bpm,
            beat,
            sample_rate,
            bar_beats,
        }
    }

    /// Free-running fallback when the host gives no transport: `playing = true`, beats
    /// advance from `self.beat` (0) at `bpm`.
    pub fn free_run(bpm: f64, sample_rate: f64) -> Self {
        let tempo_bpm = resolve_bpm(Some(bpm), Self::FALLBACK_BPM);
        let sample_rate = resolve_sample_rate(sample_rate);
        Self {
            playing: true,
            tempo_bpm,
            beat: 0.0,
            sample_rate,
            bar_beats: DEFAULT_BAR_BEATS,
        }
    }

    /// Beat at sample `i` of a block of `len` samples:
    /// `beat + i * tempo_bpm / 60 / sample_rate`.
    pub fn beat_at(&self, i: u32) -> f64 {
        self.beat + i as f64 * self.tempo_bpm / 60.0 / self.sample_rate
    }

    /// Beat after a block of `len` samples. While stopped (`playing == false`) the beat
    /// holds.
    pub fn advance(&mut self, len: u32) {
        if self.playing {
            self.beat += len as f64 * self.tempo_bpm / 60.0 / self.sample_rate;
        }
    }
}

/// The transport fields the plugin reads (plain values — the adapter in `lib.rs` fills it
/// from nih_plug's `Transport`, so this module stays host-free).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransportView {
    /// Host transport running.
    pub playing: bool,
    /// Host project tempo in beats per minute, if reported.
    pub tempo: Option<f64>,
    /// Host position in quarter notes at the first sample of the block, if reported.
    pub pos_beats: Option<f64>,
    /// Time-signature numerator, if reported.
    pub time_sig_num: Option<i32>,
    /// Host sample rate in Hertz.
    pub sample_rate: f32,
}

/// Lock-free publication of the current show clock for the visual side.
///
/// One writer (the audio thread's `process`) stores the block's starting beat, tempo and
/// playing flag; any reader loads them without locking. Every field is an atomic: the stores
/// use `Release` and the loads `Acquire`, so a reader that sees a new value also sees every
/// store ordered before it in the writer. The default is "stopped at beat 0, 120 bpm".
#[derive(Debug)]
pub struct SharedClock {
    /// Beat at the block start, stored as `f64::to_bits`.
    beat_bits: AtomicU64,
    /// Tempo in beats per minute, stored as `f64::to_bits`.
    bpm_bits: AtomicU64,
    /// Whether the transport was playing for the last published block.
    playing: AtomicBool,
}

impl Default for SharedClock {
    fn default() -> Self {
        Self {
            beat_bits: AtomicU64::new(0.0f64.to_bits()),
            bpm_bits: AtomicU64::new(ShowClock::FALLBACK_BPM.to_bits()),
            playing: AtomicBool::new(false),
        }
    }
}

impl SharedClock {
    /// A stopped clock at beat 0 and [`ShowClock::FALLBACK_BPM`]. Allocates nothing beyond
    /// the struct itself.
    pub fn new() -> Self {
        Self::default()
    }

    /// Publishes the block-start values of `clock`. Lock-free, allocation-free: each field
    /// is a `Release` store (the reader loads with `Acquire`).
    pub fn publish(&self, clock: &ShowClock) {
        self.beat_bits
            .store(clock.beat.to_bits(), Ordering::Release);
        self.bpm_bits
            .store(clock.tempo_bpm.to_bits(), Ordering::Release);
        self.playing.store(clock.playing, Ordering::Release);
    }

    /// Beat at the last published block's first sample.
    pub fn beat(&self) -> f64 {
        f64::from_bits(self.beat_bits.load(Ordering::Acquire))
    }

    /// Last published tempo in beats per minute.
    pub fn tempo_bpm(&self) -> f64 {
        f64::from_bits(self.bpm_bits.load(Ordering::Acquire))
    }

    /// Whether the last published block had the transport playing.
    pub fn playing(&self) -> bool {
        self.playing.load(Ordering::Acquire)
    }
}

/// Tempo resolution: host `tempo` if finite and in `1..=1000`, else the show `fallback_bpm`
/// if it is itself usable, else [`ShowClock::FALLBACK_BPM`].
fn resolve_bpm(host: Option<f64>, fallback_bpm: f64) -> f64 {
    let fallback = if is_valid_bpm(fallback_bpm) {
        fallback_bpm
    } else {
        ShowClock::FALLBACK_BPM
    };
    match host {
        Some(bpm) if is_valid_bpm(bpm) => bpm,
        _ => fallback,
    }
}

/// True for a finite tempo in `MIN_BPM..=MAX_BPM`.
fn is_valid_bpm(bpm: f64) -> bool {
    bpm.is_finite() && bpm >= MIN_BPM && bpm <= MAX_BPM
}

/// Sample-rate resolution: `rate` when finite and positive, else
/// [`ShowClock::FALLBACK_SAMPLE_RATE`].
fn resolve_sample_rate(rate: f64) -> f64 {
    if rate.is_finite() && rate > 0.0 {
        rate
    } else {
        ShowClock::FALLBACK_SAMPLE_RATE
    }
}
