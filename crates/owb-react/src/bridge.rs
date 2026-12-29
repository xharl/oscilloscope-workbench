//! The audio trigger bridge: one [`TapFrame`] → eight [`AudioEvent`]s.
//!
//! `owb-project`'s trigger engine already decides what fires
//! (`TriggerEngine::on_audio` matches a row's `kind` and `band` and applies its threshold,
//! level-gate state and quantise). The bridge is the one missing seam: it turns the tap's
//! per-frame features into the `AudioEvent` readings the engine accepts, in a fixed order,
//! with a dead-band for the level values.
//!
//! # Mapping
//!
//! One [`TapFrame`] becomes eight events, always in this order:
//!
//! | # | kind | band | value |
//! |---|---|---|---|
//! | 1 | `Onset` | `None` (full band) | `clamp(frame.flux, 0, 1)` |
//! | 2 | `Level` | `None` (full band) | `frame.level` |
//! | 3 | `Level` | `Some(Low)` | `frame.low` |
//! | 4 | `Level` | `Some(Mid)` | `frame.mid` |
//! | 5 | `Level` | `Some(High)` | `frame.high` |
//! | 6 | `Onset` | `Some(Low)` | `clamp(frame.low_flux, 0, 1)` |
//! | 7 | `Onset` | `Some(Mid)` | `clamp(frame.mid_flux, 0, 1)` |
//! | 8 | `Onset` | `Some(High)` | `clamp(frame.high_flux, 0, 1)` |
//!
//! The tap clamps `level` and the three band values to `0..1`, so the bridge re-emits them
//! as measured; `flux` is `0..3` in the tap (the sum of the three band-RMS increments) and
//! is clamped to `0..1` for the full-band event, while each per-band flux is a single band
//! increment (`0..1`) clamped the same way. An onset value is the **flux**, not
//! `frame.onset` (the tap's boolean flag): a row's `threshold` decides how bright an onset
//! has to be to fire, exactly as the engine's `onset` rule documents (`value >= threshold`).
//!
//! # Per-band onset contract
//!
//! The tap measures the positive band-RMS flux of each band separately (`TapFrame::low_flux`
//! / `mid_flux` / `high_flux`); `TapFrame::flux` is their sum. The bridge emits one `Onset`
//! reading per band (`band: Some(Low|Mid|High)`) in addition to the full-band `Onset`
//! reading (`band: None`), so a band-scoped onset row fires on its own band's flux and the
//! full-band row keeps firing on the sum. The engine matches `kind` and `band` by equality
//! (`band: None` is the full-band reading, not "any band"), so the four onset events are
//! the complete set of onset readings: no other onset pairing exists. Level rows are
//! unaffected: all four level events (full, low, mid, high) are emitted every frame.
//!
//! # Hysteresis
//!
//! [`BridgeSettings::hysteresis`] is a dead-band for the four **level** channels, applied
//! independently per (kind, band) slot. Each slot remembers the last value it emitted; a
//! new reading whose absolute change from that value is **below** the dead-band re-emits
//! the last value instead, otherwise the new reading is emitted and becomes the reference.
//! The band is absolute (a fall inside the dead-band is held just like a rise), and a
//! reading exactly `hysteresis` away passes. The onset event is never touched by the
//! dead-band: each onset reading is reported as measured. [`AudioBridge::reset`] clears
//! every slot (call it when the show starts a new song from the top, so nothing is held
//! from the previous one); before the first frame and after a reset there is no reference,
//! so the first reading always passes.
//!
//! The dead-band only smooths what the engine sees; it does not change a row's threshold
//! rule — a held value can still be above or below the threshold, and the engine's level
//! gate (`audio_above` in `owb-project`) still fires on the upward crossing only.
//!
//! # Latency
//!
//! The tap emits one [`TapFrame`] per `frame_len = round(fs / frame_rate)` samples, and the
//! bridge maps an emitted frame synchronously (no buffering, no look-ahead, no state beyond
//! the hysteresis slots), so a feature measured in a frame reaches the engine **one visual
//! frame** after the sample — `frame_len` samples (800 samples = 16.7 ms at 48 kHz /
//! 60 fps) — plus the tap's documented ±1-frame onset quantisation. The trigger engine adds
//! no delay of its own; when the action lands is the row's `quantise` (table default for a
//! `scene` row is the next bar).
//!
//! # Sanitisation and determinism
//!
//! [`AudioBridge::new`] sanitises the dead-band: a non-finite or non-positive value becomes
//! `0.0` (no dead-band) and a value above `1.0` is clamped to `1.0` (the largest possible
//! level step). A non-finite level reading is passed through unmodified (the trigger engine
//! ignores non-finite values itself) and does **not** move the dead-band reference, so one
//! bad frame cannot poison the held value. `clamp` passes NaN through as NaN for the same
//! reason. There are no threads, no clock, no RNG and no I/O: the same frame sequence
//! always gives the same event sequence, bit for bit, and no input can panic the bridge.

use owb_project::{AudioBand, AudioEvent, AudioKind};

use crate::tap::TapFrame;

/// Default level hysteresis dead-band: `0.0` = none.
pub const DEFAULT_HYSTERESIS: f64 = 0.0;

/// Settings for the tap → trigger bridge.
///
/// Construct with `BridgeSettings { ..BridgeSettings::default() }` to change one field.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BridgeSettings {
    /// Hysteresis dead-band for level values (0..=1, default 0.0 = none): a level whose
    /// change from the last emitted value is below this reports the last value instead
    /// (smooths flicker without changing the trigger engine's threshold rule).
    ///
    /// Sanitised by [`AudioBridge::new`]: a non-finite or non-positive value becomes `0.0`
    /// (no dead-band) and a value above `1.0` is clamped to `1.0`. The dead-band applies to
    /// the four level channels only; onset readings pass through unmodified.
    pub hysteresis: f64,
}

impl Default for BridgeSettings {
    fn default() -> Self {
        Self {
            hysteresis: DEFAULT_HYSTERESIS,
        }
    }
}

/// The tap → trigger bridge: turns each [`TapFrame`] into five [`AudioEvent`]s for
/// `TriggerOn::Audio` rows.
///
/// Created with [`AudioBridge::new`], fed one frame at a time with [`AudioBridge::events`].
/// The only state is the last emitted value of each of the four level channels (the
/// hysteresis dead-band reference, see [`BridgeSettings`]); the onset channel is stateless.
/// [`AudioBridge::reset`] clears that state.
///
/// Deterministic, total and `Send`: plain `f64` plus four `Option<f64>` slots, no threads,
/// clock, RNG or I/O, and no input can panic.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioBridge {
    /// Effective hysteresis dead-band in `0.0..=1.0` (`0.0` = none).
    hysteresis: f64,
    /// Last full-band level emitted (`kind = Level`, `band = None`).
    last_full: Option<f64>,
    /// Last low-band level emitted (`kind = Level`, `band = Some(Low)`).
    last_low: Option<f64>,
    /// Last mid-band level emitted (`kind = Level`, `band = Some(Mid)`).
    last_mid: Option<f64>,
    /// Last high-band level emitted (`kind = Level`, `band = Some(High)`).
    last_high: Option<f64>,
}

impl AudioBridge {
    /// Creates a bridge with `settings`.
    ///
    /// The hysteresis dead-band is sanitised to `0.0..=1.0`: a non-finite or non-positive
    /// value becomes `0.0` (no dead-band), a value above `1.0` clamps to `1.0`. No channel
    /// has a previous value yet, so the first frame's levels pass through unmodified.
    pub fn new(settings: BridgeSettings) -> Self {
        let hysteresis = if settings.hysteresis.is_finite() && settings.hysteresis > 0.0 {
            settings.hysteresis.min(1.0)
        } else {
            0.0
        };
        Self {
            hysteresis,
            last_full: None,
            last_low: None,
            last_mid: None,
            last_high: None,
        }
    }

    /// Effective hysteresis dead-band after sanitisation (`0.0` = none).
    pub fn hysteresis(&self) -> f64 {
        self.hysteresis
    }

    /// One [`TapFrame`] → eight [`AudioEvent`]s, in this order:
    ///
    /// ```text
    /// Onset, band None,        value = clamp(frame.flux, 0, 1)        (full-band flux)
    /// Level, band None,        value = frame.level
    /// Level, band Some(Low),   value = frame.low
    /// Level, band Some(Mid),   value = frame.mid
    /// Level, band Some(High),  value = frame.high
    /// Onset, band Some(Low),   value = clamp(frame.low_flux, 0, 1)
    /// Onset, band Some(Mid),   value = clamp(frame.mid_flux, 0, 1)
    /// Onset, band Some(High),  value = clamp(frame.high_flux, 0, 1)
    /// ```
    ///
    /// Band hysteresis is applied to the four level values (see [`BridgeSettings`]); the
    /// onset readings pass through unmodified (only the `0..1` clamp). See the module docs'
    /// per-band onset contract.
    pub fn events(&mut self, frame: &TapFrame) -> Vec<AudioEvent> {
        let flux = frame.flux.clamp(0.0, 1.0);
        let low_flux = frame.low_flux.clamp(0.0, 1.0);
        let mid_flux = frame.mid_flux.clamp(0.0, 1.0);
        let high_flux = frame.high_flux.clamp(0.0, 1.0);
        // Snapshot the dead-band so the four level slots can be borrowed mutably in turn.
        let hysteresis = self.hysteresis;
        let full = smoothed(hysteresis, &mut self.last_full, frame.level);
        let low = smoothed(hysteresis, &mut self.last_low, frame.low);
        let mid = smoothed(hysteresis, &mut self.last_mid, frame.mid);
        let high = smoothed(hysteresis, &mut self.last_high, frame.high);
        vec![
            AudioEvent {
                kind: AudioKind::Onset,
                band: None,
                value: flux,
            },
            AudioEvent {
                kind: AudioKind::Level,
                band: None,
                value: full,
            },
            AudioEvent {
                kind: AudioKind::Level,
                band: Some(AudioBand::Low),
                value: low,
            },
            AudioEvent {
                kind: AudioKind::Level,
                band: Some(AudioBand::Mid),
                value: mid,
            },
            AudioEvent {
                kind: AudioKind::Level,
                band: Some(AudioBand::High),
                value: high,
            },
            AudioEvent {
                kind: AudioKind::Onset,
                band: Some(AudioBand::Low),
                value: low_flux,
            },
            AudioEvent {
                kind: AudioKind::Onset,
                band: Some(AudioBand::Mid),
                value: mid_flux,
            },
            AudioEvent {
                kind: AudioKind::Onset,
                band: Some(AudioBand::High),
                value: high_flux,
            },
        ]
    }

    /// Clears the hysteresis state: the next frame's levels pass through unmodified, as
    /// after [`AudioBridge::new`]. The settings are kept.
    ///
    /// Call it when the show starts a new song from the top, so no dead-band value is held
    /// from the previous one.
    pub fn reset(&mut self) {
        self.last_full = None;
        self.last_low = None;
        self.last_mid = None;
        self.last_high = None;
    }
}

/// Applies the dead-band to one level channel: returns `value` when it is finite and moves
/// at least `hysteresis` from the last emitted value (or there is no last value yet), else
/// holds the previous value. A non-finite reading is returned unchanged and does not move
/// the reference (the trigger engine ignores non-finite values).
fn smoothed(hysteresis: f64, last: &mut Option<f64>, value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    if let Some(previous) = *last {
        if previous.is_finite() && (value - previous).abs() < hysteresis {
            return previous;
        }
    }
    *last = Some(value);
    value
}
