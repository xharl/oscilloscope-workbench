//! owb-audio — audio output plumbing: frame ring, crossfade, output chain, AudioSink
//! trait, and the cpal device binding (ALSA on Linux; WASAPI/CoreAudio via cpal).
//!
//! `device::NullSink` is the headless default (`default_sink`); `cpal_sink::CpalSink`
//! is the real output device. The device tests skip themselves on hosts with no
//! output device, so the crate still builds and tests headless.

pub mod capture;
pub mod cpal_sink;
pub mod device;
pub mod music;
pub mod output;
pub mod ring;
