//! `owb-react` — the audio tap: WAV replay and live ring consumer.
//!
//! The tap listens to the music on the **visual thread only** and turns it into one
//! [`TapFrame`] per video frame: broadband level and peak, low/mid/high band RMS, positive
//! band-energy flux, an onset flag, a tempo estimate and a beat phase. It never runs in the
//! audio callback: the audio side (`owb-show-plug`'s SPSC ring, ) merely copies
//! samples, and the visual side drains them into [`Tap::push_samples`] in `f32` blocks
//! (`owb-react` does not depend on the plugin yet — wires the ring into this same
//! entry point).
//!
//! ```text
//! WAV bytes ──read_wav──▶ (rate, channels, interleaved f32) ─┐
//! ├─▶ Tap::push_samples ─▶ Vec<TapFrame>
//! live ring pop ─▶ &[f32] interleaved (1 or 2 channels) ─────┘   (one frame per fs/frame_rate samples)
//! ```
//!
//! Two entry points share one state machine:
//!
//! * [`Tap`] — the streaming consumer: [`Tap::new`] then [`Tap::push_samples`] per block
//! (any block size; the frame grid and the filter state are continuous across calls), so
//! the live ring path and the offline replay path produce the same frames;
//! * [`replay_wav`] — the offline shortcut: parse a WAV file with [`read_wav`] and push
//! everything through a fresh [`Tap`].
//!
//! Everything is deterministic `f64` arithmetic over `f32` inputs: no threads, no clock, no
//! RNG, no I/O, no `unsafe`. The same bytes in the same order always give the same
//! `TapFrame` vector, bit for bit (`replay_is_deterministic`).
//!
//! The only crate dependency is `owb-project`, for the `AudioEvent` / `AudioKind` /
//! `AudioBand` types [`bridge`] emits (task s6-03); there is no `nih_plug` and no audio
//! device dependency.
//!
//! * [`tap`] — [`TapSettings`], [`Tap`], [`TapFrame`] and the exact feature formulas;
//! * [`wav`] — the minimal std-only RIFF/WAVE reader ([`read_wav`]);
//! * [`bridge`] — [`AudioBridge`]: one [`TapFrame`] → up to five
//! [`owb_project::AudioEvent`]s for the project's `TriggerOn::Audio` rows (task s6-03).

pub mod bridge;
pub mod tap;
pub mod wav;

#[cfg(test)]
mod tests;

pub use bridge::{AudioBridge, BridgeSettings};
pub use tap::{Tap, TapFrame, TapSettings};
pub use wav::read_wav;

/// Parses a WAV file and runs the tap over all of its samples: the deterministic offline
/// replay path.
///
/// Equivalent to [`read_wav`] followed by `Tap::new(rate, settings)` (with the file's sample
/// rate in `settings.sample_rate`) and one [`Tap::push_samples`] over the whole interleaved
/// buffer. Returns the same [`TapFrame`] vector the live path produces for the same samples;
/// the trailing samples of a partial analysis frame are held by the tap and never emitted.
///
/// Errors are the [`read_wav`] parse errors as a `String` (bad magic, unsupported format,
/// truncated data).
pub fn replay_wav(bytes: &[u8], settings: TapSettings) -> Result<Vec<TapFrame>, String> {
    let (sample_rate, channels, interleaved) = read_wav(bytes)?;
    let mut settings = settings;
    // The file is the source of truth for the analysis rate.
    settings.sample_rate = sample_rate as f64;
    let mut tap = Tap::new(sample_rate as f64, settings);
    Ok(tap.push_samples(&interleaved, channels as usize))
}
