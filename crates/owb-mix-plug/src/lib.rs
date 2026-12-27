//! `owb-mix-plug` — the oscilloscope workbench mixer as a CLAP effect.
//!
//! One stereo input (the music signal, e.g. the DAW's music track) and one stereo output
//! that is the **mix**: the `.owb` shape timeline summed into the input, per channel, sample
//! for sample —
//!
//! ```text
//! out_x = shape_x * mix.shape_x + in_l * mix.music_l
//! out_y = shape_y * mix.shape_y + in_r * mix.music_r
//! ```
//!
//! — through [`owb_dsp::mix::mix_into`], the same arithmetic `owb project render --music`
//! runs offline: a live run at a given host beat and a render of the same project at the
//! same beat agree sample for sample (frame `k` covers `n` samples, beat
//! `k·n/fs·bpm/60 .. (k+1)·n/fs·bpm/60`, rendered at its centre `(k+0.5)·bpf`; the bed slice
//! for frame `k` is `k·n .. k·n+n`, which the plugin takes straight from its input).
//!
//! # Signal flow
//!
//! ```text
//! .owb document ──▶ ProjectEngine (doc::Timeline)
//!                        │  producer thread (producer::Producer): frame_at((k+0.5)·bpf)
//!                        ▼  lookahead on the host beat, 2 ms passes
//!              frame ring (rtrb SPSC, 16 frames)         host transport ──▶ Shared atomics
//!                        │  audio callback (rt::MixRt): cursor + per-sample mix
//!   music in ────────────┴────────▶ sum ──▶ out (the scope pair) ──▶ post-mix tap ring (preview)
//! ```
//!
//! The audio callback consumes whole frames from the ring (the consumed frame's buffer is
//! freed once per frame), keeps a sample cursor (`pos += 1`, wrap → next frame), and on a
//! ring *miss* — the frame index the host beat asks for is not at the head of the ring —
//! renders that frame inline from the document (locking the document mutex; see
//! [`rt::FrameSource`] and [`rt::grid_beat`]). The ring is a prefetch cache: the frame used
//! for grid index `k` is always `frame_at((k + 0.5)·bpf)`, whether the producer rendered it
//! ahead or the callback rendered it on the miss, so an offline (freewheel) bounce is
//! deterministic and equals `owb project render --music` sample for sample. On a miss with
//! no document loaded (no source, no ring entry) the callback repeats the last valid frame
//! and bumps the underrun counter (architecture §6). The producer renders ahead of the host
//! transport (`want`/`epoch` hand-off in [`Shared`]); a DAW seek, a tempo change or a stop
//! arrives as a different frame index and re-snaps the cursor. The gains are host parameters
//! (`mix.shape_x`, `mix.shape_y`, `mix.music_l`, `mix.music_r`, ±8) ramped per sample
//! ([`owb_dsp::mix::RampedGains`], 5 ms at the host rate) — automate them from the DAW.
//!
//! Every output sample is also copied into a lock-free **post-mix tap** ring
//! ([`OwbMixPlug::drain_tap`]): that is what a preview draws — the signal after the mix,
//! not the shape alone. (No embedded editor window is built here, as with the other OWB
//! plugins — D7/D9; the offline `--out` PNG of `owb project render --music` is the
//! look at the same post-mix signal.)
//!
//! # Loading a document
//!
//! - **State**: the `.owb` text is persisted under the `"owb"` field (the same key the
//!   show plugin uses), so a DAW project saves and restores the loaded show.
//! - **`OWB_MIX_OWB=<path.owb>`** environment variable: read (and re-read) on activation,
//!   so `OWB_MIX_OWB=show.owb reaper` (or any host launched from a shell) loads that file
//!   without a saved state — the quick way to test in a DAW.
//! - [`OwbMixPlug::load_owb`] / [`MixParams::load_owb`] for a host-side loader.
//!
//! A malformed document is refused with the parser's message and the previous one stays.
//!
//! # Install (Linux)
//!
//! ```text
//! cargo build -p owb-mix-plug --release
//! cp target/release/libowb_mix_plug.so ~/.clap/owb-mix.clap
//! ```
//!
//! The plugin id is `com.owb.owb-mix` (stereo effect: 2 in, 2 out; no MIDI input).

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use nih_plug::prelude::*;

pub mod cc;
pub mod doc;
pub mod params;
pub mod preview;
pub mod producer;
pub mod rt;
pub mod shared;

#[cfg(test)]
mod tests;

pub use doc::{build_timeline, DocState, Timeline};
pub use params::{MixParams, MIX_PARAM_IDS, STATE_OWB_KEY};
pub use preview::{MixPreview, PreviewSettings};
pub use producer::Producer;
pub use rt::{BlockView, MixRt, RingEntry};
pub use shared::Shared;

/// Frames the producer may keep queued (power of two; 16 frames ≈ 0.8 s at 48 kHz / n 2400).
pub const FRAME_RING_SLOTS: usize = 16;
/// Post-mix tap ring size in f32 samples (power of two; 32768 stereo pairs ≈ 0.68 s at 48 kHz).
pub const TAP_RING_SLOTS: usize = 1 << 16;
/// Gain-ramp length in seconds (5 ms — a step never clicks).
pub const GAIN_RAMP_S: f64 = 0.005;
/// Environment variable naming a `.owb` to load on activation (DAW testing bootstrap).
pub const ENV_OWB: &str = "OWB_MIX_OWB";
/// Tempo used when neither the host nor the project reports a usable one.
pub const FALLBACK_BPM: f64 = 120.0;
/// Sample rate used before `initialize` (or when the host reports a bad one).
pub const FALLBACK_FS: f64 = 48_000.0;

/// The host tempo when usable (finite, `1..=1000` bpm), else `fallback` (then 120).
pub fn resolve_bpm(host: Option<f64>, fallback: f64) -> f64 {
    if let Some(bpm) = host {
        if bpm.is_finite() && (1.0..=1000.0).contains(&bpm) {
            return bpm;
        }
    }
    if fallback.is_finite() && fallback > 0.0 {
        fallback
    } else {
        FALLBACK_BPM
    }
}

/// The host sample rate when usable, else the rate stored by `initialize` (then 48 kHz).
pub fn resolve_fs(host: f64, stored: f64) -> f64 {
    if host.is_finite() && host > 0.0 {
        host
    } else if stored.is_finite() && stored > 0.0 {
        stored
    } else {
        FALLBACK_FS
    }
}

/// The mixer plugin: parameters + document, the shared atomics, the audio-side mixer
/// state, the post-mix tap and the producer thread's pending ring end.
pub struct OwbMixPlug {
    params: Arc<MixParams>,
    shared: Arc<Shared>,
    rt: MixRt,
    tap: Option<Arc<Mutex<rtrb::Consumer<f32>>>>,
    /// The ring's producer end, moved into the producer thread on the first `initialize`.
    pending_ring: Mutex<Option<rtrb::Producer<RingEntry>>>,
    stop: Arc<AtomicBool>,
    producer_started: bool,
    sample_rate: f64,
    /// Per-channel CC gain overrides (`cc::apply_cc` fills one slot per controller seen;
    /// `None` = the host parameter is the gain). Audio-thread local, no lock.
    cc: [Option<f32>; 4],
}

impl Default for OwbMixPlug {
    fn default() -> Self {
        let shared = Arc::new(Shared::new());
        let doc = Arc::new(Mutex::new(DocState::default()));
        let params = Arc::new(MixParams::new(doc, shared.clone()));
        // All rings are allocated once here: the audio callback never allocates.
        let (ring_prod, ring_cons) = rtrb::RingBuffer::<RingEntry>::new(FRAME_RING_SLOTS);
        let (tap_prod, tap_cons) = rtrb::RingBuffer::<f32>::new(TAP_RING_SLOTS);
        Self {
            params,
            shared,
            rt: MixRt::new(ring_cons, Some(tap_prod)),
            tap: Some(Arc::new(Mutex::new(tap_cons))),
            pending_ring: Mutex::new(Some(ring_prod)),
            stop: Arc::new(AtomicBool::new(false)),
            producer_started: false,
            sample_rate: FALLBACK_FS,
            cc: [None; 4],
        }
    }
}

impl Drop for OwbMixPlug {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl OwbMixPlug {
    /// Load `.owb` text into the mixer. `Err` leaves the previous document loaded.
    pub fn load_owb(&self, text: &str) -> Result<(), String> {
        self.params.load_owb(text)
    }

    /// The audio-side mixer state (tests drive it directly).
    pub fn rt_mut(&mut self) -> &mut MixRt {
        &mut self.rt
    }

    /// The shared atomics (tests publish transport / read counters).
    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Drain the post-mix tap into `out` (interleaved pairs, the mixed output as played).
    /// Returns how many samples were appended. Never touches the audio thread.
    pub fn drain_tap(&self, out: &mut Vec<f32>) -> usize {
        let Some(tap) = &self.tap else {
            return 0;
        };
        let mut guard = tap.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut count = 0;
        while let Ok(sample) = guard.pop() {
            out.push(sample);
            count += 1;
        }
        count
    }

    /// `OWB_MIX_OWB`: load the file named by the environment (re-read on every
    /// activation, so editing the file and toggling the plugin reloads it). Missing or
    /// malformed files leave the current document alone.
    fn load_env_document(&self) {
        if let Ok(path) = std::env::var(ENV_OWB) {
            let path = path.trim().to_string();
            if !path.is_empty() {
                let mut guard = self
                    .params
                    .doc
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let _ = guard.load_file(std::path::Path::new(&path));
                drop(guard);
                self.params.publish_layout();
            }
        }
    }
}

impl Plugin for OwbMixPlug {
    const NAME: &'static str = "OWB Mix";
    const VENDOR: &'static str = "OWB";
    const URL: &'static str = "https://github.com/xharl/oscilloscope-workbench";
    const EMAIL: &'static str = "noreply@example.com";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    /// Effect: one stereo input (the music signal) and one stereo output (the mix).
    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[AudioIOLayout {
        main_input_channels: NonZeroU32::new(2),
        main_output_channels: NonZeroU32::new(2),
        ..AudioIOLayout::const_default()
    }];

    /// MIDI CCs in: CC 20..=23 drive the four gains (`cc::CC_SHAPE_X` .. `CC_MUSIC_R`).
    const MIDI_INPUT: MidiConfig = MidiConfig::MidiCCs;
    const MIDI_OUTPUT: MidiConfig = MidiConfig::None;
    const SAMPLE_ACCURATE_AUTOMATION: bool = false;

    type SysExMessage = ();
    type BackgroundTask = ();

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    /// Stores the host rate, sizes the gain ramp for it, starts the one producer thread
    /// (first call only) and re-reads [`ENV_OWB`]. No allocation on the audio path.
    fn initialize(
        &mut self,
        _audio_io_layout: &AudioIOLayout,
        buffer_config: &BufferConfig,
        _context: &mut impl InitContext<Self>,
    ) -> bool {
        let rate = buffer_config.sample_rate as f64;
        if rate.is_finite() && rate > 0.0 {
            self.sample_rate = rate;
            self.shared.set_fs(rate);
        }
        self.rt
            .set_ramp_len((GAIN_RAMP_S * self.sample_rate).round() as u32);
        if !self.producer_started {
            let taken = self
                .pending_ring
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(ring) = taken {
                let producer = Producer::new(self.shared.clone(), ring, self.params.doc.clone());
                let stop = self.stop.clone();
                if std::thread::Builder::new()
                    .name("owb-mix-producer".to_string())
                    .spawn(move || producer.run(stop))
                    .is_ok()
                {
                    self.producer_started = true;
                }
            }
        }
        self.load_env_document();
        true
    }

    /// Audio thread: read the host transport, fold the block's MIDI CCs into the gain
    /// overrides (CC 20..=23), aim the gains and run the mixer over the block in place.
    /// No locks, no allocation, no logging.
    fn process(
        &mut self,
        buffer: &mut Buffer,
        _aux: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        let transport = context.transport();
        let view = BlockView {
            playing: transport.playing,
            bpm: resolve_bpm(transport.tempo, self.shared.bpm()),
            pos_beats: transport.pos_beats().unwrap_or(0.0),
            fs: resolve_fs(f64::from(transport.sample_rate), self.sample_rate),
        };
        // MIDI CCs arrive at block granularity (SAMPLE_ACCURATE_AUTOMATION is false);
        // the per-sample ramp glides to each new target.
        while let Some(event) = context.next_event() {
            if let NoteEvent::MidiCC { cc, value, .. } = event {
                crate::cc::apply_cc(&mut self.cc, cc, crate::cc::unit_to_u7(value));
            }
        }
        let target = crate::cc::gains_with_overrides(self.params.gains(), &self.cc);
        self.rt.set_gains(target);
        // The deterministic frame source (render on a ring miss): the document's timeline
        // frame for grid index k, `frame_at((k + 0.5)·bpf)` — the same pure function the
        // producer renders into the ring. Called on activation, on a seek, and on every
        // frame of an offline bounce that outruns the producer; in steady playback the ring
        // is ahead and the closure is never called (no lock, no render).
        let doc = self.params.doc.clone();
        let (n, fs, bpm) = (self.shared.n(), view.fs, view.bpm);
        let mut render = |k: u64| {
            let mut guard = doc.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let timeline = guard.timeline.as_mut()?;
            timeline
                .engine
                .frame_at(crate::rt::grid_beat(k, n, fs, bpm))
                .ok()
        };
        self.rt
            .process(buffer.as_slice(), &view, &self.shared, &mut render);
        ProcessStatus::Normal
    }
}

impl ClapPlugin for OwbMixPlug {
    const CLAP_ID: &'static str = "com.owb.owb-mix";
    const CLAP_DESCRIPTION: Option<&'static str> = Some(
        "The oscilloscope workbench mixer: the .owb shape timeline summed with the stereo \
         input (the music) on the same pair, per-channel gains as host parameters",
    );
    const CLAP_MANUAL_URL: Option<&'static str> = Some(Self::URL);
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = &[ClapFeature::AudioEffect, ClapFeature::Stereo];
}

nih_export_clap!(OwbMixPlug);
