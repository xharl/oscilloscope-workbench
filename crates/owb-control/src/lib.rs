//! owb-control — sync & external control: transport time, events, event queue,
//! MIDI/OSC translation, SMF import/export, modulators.
//!
//! CONTRACT (frozen signatures). Implement bodies + tests per tasks/<id>.md.

pub mod clock;
pub mod event;
pub mod live;
pub mod midi;
pub mod midi_live;
pub mod modulate;
pub mod osc;
pub mod queue;
pub mod smf;
pub mod time;
pub mod track;
pub mod transport;

/// The single source of the tempo band (`20..=300` bpm) every crate clamps to: the clock
/// follower reports inside it, a project may declare inside it, and a `--bpm` / OSC tempo
/// message must name a value inside it.
pub use clock::{MAX_BPM, MIN_BPM};
