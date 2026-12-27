//! `owb-show-plug` — the oscilloscope workbench as a CLAP show plugin: the effect shell.
//!
//! Stereo audio in → stereo audio out, **bitwise identical pass-through**: the music passes
//! through the plugin untouched and the only thing the audio thread does to the samples is
//! copy them into a lock-free SPSC ring ([`Ring`]) for the visual side. The visual thread
//! consumes the ring at its own pace, and when it falls behind the ring drops the newest
//! samples — the audio callback never waits on visuals. (also feeds the loaded show
//! host with a non-blocking `try_lock`; see the realtime note in [`show`].)
//!
//! ```text
//! host input (stereo) ──▶ Buffer (in place: the wrapper copies input to output first)
//! │
//! ├─ output left untouched ──▶ host output (bitwise == input)
//! │
//! └─ push_interleaved [L0, R0, L1, R1, …] ──▶ Ring ──▶ visual thread
//! ```
//!
//! # Loading it in a host
//!
//! ```text
//! cargo build -p owb-show-plug --release
//! cp target/release/libowb_show_plug.so ~/.clap/owb-show.clap
//! ```
//!
//! Any CLAP host should list it as an effect (stereo in, stereo out).
//!
//! # What this slice is
//!
//! is the shell only: the ring, the pass-through and the plugin entry point. //! adds the host-transport clock: `process` reads `context.transport()`, fills a
//! [`TransportView`], builds a sample-accurate [`ShowClock`] for the block and publishes it
//! lock-free through [`SharedClock`] for the visual side. loads the `.owb` show from
//! state into a [`ShowHost`] (behind a shared mutex) and feeds the block's block-start
//! [`ShowClock`] to its host-clock `ShowRuntime`. replaces the placeholder
//! parameter with the six `show.*` host parameters ([`ShowParams`]), built from the
//! parameter registry: the stepped `show.scene` selector plus the five momentary verbs
//! `show.next` / `show.prev` / `show.go` / `show.hold` / `show.resume`. `process` does not
//! read them yet. declares the plugin's MIDI input (`MidiConfig::MidiCCs`) and, under
//! the same non-blocking `try_lock` as the transport feed, drains `context.next_event()`
//! into `ShowHost::handle_midi`: NoteOn / NoteOff / MidiCC become
//! [`owb_control::midi::MidiMsg`]s the show's trigger table matches (other `NoteEvent`
//! variants are ignored). adds the visual-thread end of the ring: [`TapConsumer`]
//! drains the ring into `owb_react::Tap` and bridges frames to `AudioEvent`s (the same
//! `Tap`/`AudioBridge` the CLI `--tap` replay runs); the audio path never touches it.
//! adds the host-free editor-thread preview core ([`preview`]): [`PreviewSettings`]
//! (raster/fps persisted in state — never host params, D14), [`ScopePreview`] and
//! [`ShowPreview`]. The embedded Stage window itself is deferred (D7/D9, no GUI dependency);
//! `owb scope` is the standalone Stage-like preview today.

use std::sync::{Arc, Mutex, TryLockError};

use nih_plug::prelude::*;
use owb_control::midi::MidiMsg;

mod clock;
pub mod consumer;
mod params;
pub mod preview;
mod ring;
mod show;

#[cfg(test)]
mod tests;

pub use clock::{SharedClock, ShowClock, TransportView};
pub use consumer::TapConsumer;
pub use params::{
    ShowParams, TapState, HOST_PARAM_COUNT, SHOW_PARAM_IDS, STATE_OWB_KEY, STATE_PREVIEW_KEY,
    STATE_TAP_KEY,
};
pub use preview::{
    PreviewSettings, ScopePreview, ShowPreview, DEFAULT_PREVIEW_FPS, DEFAULT_PREVIEW_RASTER,
    MAX_PREVIEW_FPS, MAX_PREVIEW_RASTER, MIN_PREVIEW_FPS, MIN_PREVIEW_RASTER,
};
pub use ring::{Ring, DEFAULT_FRAMES, DEFAULT_SAMPLE_CAPACITY};
pub use show::ShowHost;

/// The show plugin shell: the host parameters (shared with the host through an `Arc`) and
/// the audio-tap ring (shared with the visual side through an `Arc`, / ).
///
/// It holds no renderer and does no I/O; the show runtime sits behind `process` on its
/// shared [`ShowHost`] and the visual side consumes the ring.
pub struct OwbShowPlug {
    params: Arc<ShowParams>,
    ring: Arc<Ring>,
    /// The loaded show runtime, shared with [`ShowParams`] so the host state hook can
    /// load/restore an `.owb` while `process` feeds it the transport.
    show: Arc<Mutex<ShowHost>>,
    /// The show clock published for the visual side (beat at the block start, tempo,
    /// playing) — lock-free atomics, read through [`OwbShowPlug::clock`].
    clock: Arc<SharedClock>,
    /// The plugin's own running beat: end-of-block beat from the previous block, used to
    /// free-run when the host reports no `pos_beats`, and snapped when the host does.
    running_beat: f64,
    /// The sample rate from `initialize`, the fallback when the host reports a bad rate.
    sample_rate: f64,
}

impl Default for OwbShowPlug {
    fn default() -> Self {
        let params = ShowParams::default();
        let show = params.show();
        Self {
            params: Arc::new(params),
            // Pre-allocated once here; the audio ring never allocates.
            ring: Arc::new(Ring::default()),
            show,
            clock: Arc::new(SharedClock::new()),
            running_beat: 0.0,
            sample_rate: ShowClock::FALLBACK_SAMPLE_RATE,
        }
    }
}

impl OwbShowPlug {
    /// Handle to the audio-tap ring, for the visual side (the consumer of the other end).
    pub fn ring(&self) -> Arc<Ring> {
        self.ring.clone()
    }

    /// Handle to the published show clock, for the visual side.
    pub fn clock(&self) -> Arc<SharedClock> {
        self.clock.clone()
    }

    /// Handle to the shared show host (same mutex as [`ShowParams`]'s state hook).
    pub fn show(&self) -> Arc<Mutex<ShowHost>> {
        self.show.clone()
    }

    /// Creates the visual-thread audio tap consumer (`Ring → Tap → AudioBridge`), analysing
    /// at the plugin's sample rate (`sample_rate`, set by `initialize`; 48 kHz before that).
    ///
    /// Owned and driven by the visual thread, which drains [`OwbShowPlug::ring`] with
    /// [`TapConsumer::drain`] and turns frames into events with [`TapConsumer::events`].
    /// The audio callback never touches it; `process` is unchanged.
    pub fn tap_consumer(&self, settings: owb_react::TapSettings) -> TapConsumer {
        TapConsumer::new(self.sample_rate, settings)
    }

    /// Load `.owb` text into the show host. `Err` leaves the previous show untouched.
    pub fn load_owb(&self, text: &str) -> Result<(), String> {
        let mut host = self
            .show
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        host.load_owb(text)
    }

    /// Feeds the block-start [`ShowClock`] to the show host without blocking the audio
    /// callback: if the host-thread state hook currently holds the mutex, this block skips
    /// the show update (the audio pass-through is unaffected). `after_transport` runs while
    /// the same `try_lock` is held — the plugin's `process` drains the block's MIDI events
    /// there, so a contended block misses the transport and MIDI batch together.
    fn feed_show<F>(&self, clock: &ShowClock, after_transport: F)
    where
        F: FnOnce(&mut ShowHost),
    {
        let mut host = match self.show.try_lock() {
            Ok(host) => host,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        let _ = host.feed_transport(clock);
        after_transport(&mut host);
    }

    /// Runs a block with a host-transport report: updates the show clock, publishes it for
    /// the visual side, advances the running beat by `len` samples and taps the audio into
    /// the ring. The host buffer stays bitwise identical to the input (nothing is written to
    /// the slices; see [`process_block`]).
    ///
    /// While the transport is not playing the beat holds and the ring push stops so the
    /// visual side freezes; the audio still passes through untouched. Returns how many
    /// samples were pushed to the ring (0 while stopped).
    /// Exposed so the tests can drive it without a CLAP host; `Plugin::process` calls it.
    pub fn process_with_transport(
        &mut self,
        channels: &mut [&mut [f32]],
        view: TransportView,
    ) -> usize {
        self.process_with_transport_and_midi(channels, view, |_| {})
    }

    /// [`process_with_transport`] plus an `after_transport` hook that runs on the locked
    /// [`ShowHost`] inside the same non-blocking `try_lock` as the transport feed.
    fn process_with_transport_and_midi<F>(
        &mut self,
        channels: &mut [&mut [f32]],
        view: TransportView,
        after_transport: F,
    ) -> usize
    where
        F: FnOnce(&mut ShowHost),
    {
        let len = channels.first().map(|channel| channel.len()).unwrap_or(0);
        let mut view = view;
        // The host's rate wins when usable; otherwise keep the rate `initialize` stored.
        if !(view.sample_rate.is_finite() && view.sample_rate > 0.0) {
            view.sample_rate = self.sample_rate as f32;
        }
        let mut clock =
            ShowClock::from_transport_continuing(view, ShowClock::FALLBACK_BPM, self.running_beat);
        // Publish the block-start clock (the beat at sample 0 of this block), feed it to
        // the loaded show runtime, then advance so the audio's beat is continuous into the
        // next block.
        self.clock.publish(&clock);
        self.feed_show(&clock, after_transport);
        clock.advance(len.min(u32::MAX as usize) as u32);
        self.running_beat = clock.beat;

        if clock.playing {
            process_block(&self.ring, channels)
        } else {
            0
        }
    }
}

/// Copies `input` into `output` sample for sample and taps the stereo pair into `ring`.
///
/// Every channel is copied with `copy_from_slice` — a plain `memcpy`, no arithmetic, gain or
/// clamping — so `output` is bitwise identical to `input`. The first two channels (the
/// stereo main pair) are then pushed into `ring` interleaved as `[L0, R0, L1, R1, …]`; a
/// single channel is pushed as-is, and channels beyond the second are copied but not tapped.
/// Returns how many samples were handed to the ring (fewer than `2 * frames` when the ring
/// was full: the producer drops instead of waiting).
pub fn pass_through(ring: &Ring, input: &[&[f32]], output: &mut [&mut [f32]]) -> usize {
    for (inp, out) in input.iter().zip(output.iter_mut()) {
        let out: &mut [f32] = out;
        let n = inp.len().min(out.len());
        out[..n].copy_from_slice(&inp[..n]);
    }
    tap(ring, input.first().copied(), input.get(1).copied())
}

/// The audio-thread body on the host's in-place buffer; [`OwbShowPlug::process_with_transport`]
/// calls it on the playing path, exposed so the tests can drive it without a CLAP host.
///
/// nih-plug hands `process` a [`Buffer`] whose output slices *already contain the input*
/// (the wrapper copies input to output before calling the plugin), so leaving the slices
/// untouched **is** the bitwise pass-through: nothing is written back and no sample is ever
/// used for arithmetic, so `output == input` bit for bit. All this does is tap the stereo
/// pair into `ring` (see [`pass_through`] for the explicit-copy variant used when input and
/// output are separate buffers). Returns how many samples were handed to the ring.
pub fn process_block(ring: &Ring, channels: &mut [&mut [f32]]) -> usize {
    let first: Option<&[f32]> = channels.first().map(|channel| &**channel);
    let second: Option<&[f32]> = channels.get(1).map(|channel| &**channel);
    tap(ring, first, second)
}

/// Taps the first stereo pair into `ring`, interleaved; a lone channel is pushed mono, and
/// nothing at all pushes nothing. No allocation, no waiting.
fn tap(ring: &Ring, first: Option<&[f32]>, second: Option<&[f32]>) -> usize {
    match (first, second) {
        (Some(left), Some(right)) => ring.push_interleaved(left, right),
        (Some(mono), None) => ring.push_slice(mono),
        _ => 0,
    }
}

impl Plugin for OwbShowPlug {
    const NAME: &'static str = "OWB Show";
    const VENDOR: &'static str = "OWB";
    const URL: &'static str = "https://github.com/xharl/oscilloscope-workbench";
    const EMAIL: &'static str = "noreply@example.com";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    /// Effect: stereo in, stereo out (the music passes through untouched).
    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[AudioIOLayout {
        main_input_channels: NonZeroU32::new(2),
        main_output_channels: NonZeroU32::new(2),
        ..AudioIOLayout::const_default()
    }];

    /// MIDI input: `MidiCCs` (required for CC, the trigger table's `cc` rows; ); no MIDI
    /// out.
    const MIDI_INPUT: MidiConfig = MidiConfig::MidiCCs;
    const MIDI_OUTPUT: MidiConfig = MidiConfig::None;
    const SAMPLE_ACCURATE_AUTOMATION: bool = false;

    type SysExMessage = ();
    type BackgroundTask = ();

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    /// Editor window: **deferred** (D7/D9, Xavier's recorded call — see `preview.rs` docs).
    ///
    /// The embedded Stage window (`raw-window-handle` webview inside the CLAP plugin) is not
    /// built now: neither plugin carries a GUI toolkit, the window output stays in the app /
    /// `owb scope` (the standalone Stage-like preview today), and an embedded webview cannot
    /// be verified headlessly. [`ShowPreview`] is the editor-thread core a future `Editor`
    /// wraps (the plugin's ring → [`TapConsumer`] → [`ScopePreview`], with
    /// [`PreviewSettings`] persisted in state); the full Stage web UI lives in `app/web`.
    /// Returning `None` is the trait's default and keeps the plugin GUI-free.
    fn editor(&mut self, _async_executor: AsyncExecutor<Self>) -> Option<Box<dyn Editor>> {
        None
    }

    /// Stores the host sample rate as the fallback for a bad transport rate. No allocation.
    fn initialize(
        &mut self,
        _audio_io_layout: &AudioIOLayout,
        buffer_config: &BufferConfig,
        _context: &mut impl InitContext<Self>,
    ) -> bool {
        let rate = buffer_config.sample_rate as f64;
        if rate.is_finite() && rate > 0.0 {
            self.sample_rate = rate;
        }
        true
    }

    /// Audio thread: the samples are bitwise identical; no logging, no waiting.
    ///
    /// The host buffer already holds the input in place, so the pass-through writes nothing:
    /// the output stays bitwise identical to the input. The ring tap is a copy into the
    /// pre-allocated ring for the visual thread, which consumes at its own pace (and misses
    /// frames when it is behind — this callback never waits). The show clock rides
    /// alongside: the host transport is copied into a [`TransportView`], advanced by the
    /// block length and published lock-free through atomics ([`SharedClock`]). When a show
    /// is loaded, its host is fed the block-start clock under a non-blocking `try_lock`,
    /// and the host's MIDI events (`context.next_event()`, available because `MIDI_INPUT`
    /// is `MidiCCs`) are drained under that same lock into `ShowHost::handle_midi`: NoteOn /
    /// NoteOff / MidiCC only, mapped with channel 0 and 0..=127 data values; other
    /// `NoteEvent` variants are ignored. `at_secs` is `0.0`: the host clock is beat-driven
    /// (the block reports `pos_beats`, not seconds) and `ShowRuntime`'s host advance is
    /// beat-based. A contended block skips the show update and that MIDI batch together
    /// (see the realtime note in [`show`]).
    fn process(
        &mut self,
        buffer: &mut Buffer,
        _aux: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        let transport = context.transport();
        let view = TransportView {
            playing: transport.playing,
            tempo: transport.tempo,
            pos_beats: transport.pos_beats(),
            time_sig_num: transport.time_sig_numerator,
            sample_rate: transport.sample_rate,
        };
        let channels = buffer.as_slice();
        let _ = self.process_with_transport_and_midi(channels, view, |host: &mut ShowHost| {
            // `NoteEvent` is `#[non_exhaustive]`: everything not handled here falls into `_`.
            while let Some(event) = context.next_event() {
                match event {
                    NoteEvent::NoteOn { note, velocity, .. } => {
                        let msg = host_note_on(note, velocity);
                        let _ = host.handle_midi(&msg, 0.0);
                    }
                    NoteEvent::NoteOff { note, .. } => {
                        let msg = host_note_off(note);
                        let _ = host.handle_midi(&msg, 0.0);
                    }
                    NoteEvent::MidiCC { cc, value, .. } => {
                        let msg = host_control_change(cc, value);
                        let _ = host.handle_midi(&msg, 0.0);
                    }
                    _ => {}
                }
            }
        });
        ProcessStatus::Normal
    }
}

/// Scale a host MIDI/CC value (nominal `0.0..=1.0`) to the wire's `0..=127` integer.
/// Clamps out-of-range values; a NaN casts to `0` through the saturating float-to-int cast.
fn unit_to_midi_u7(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 127.0).round() as u8
}

/// Host `NoteEvent::NoteOn` → [`MidiMsg::NoteOn`] on channel 0.
fn host_note_on(note: u8, velocity: f32) -> MidiMsg {
    MidiMsg::NoteOn {
        channel: 0,
        note,
        velocity: unit_to_midi_u7(velocity),
    }
}

/// Host `NoteEvent::NoteOff` → [`MidiMsg::NoteOff`] on channel 0 with velocity 0.
fn host_note_off(note: u8) -> MidiMsg {
    MidiMsg::NoteOff {
        channel: 0,
        note,
        velocity: 0,
    }
}

/// Host `NoteEvent::MidiCC` → [`MidiMsg::ControlChange`] on channel 0.
fn host_control_change(cc: u8, value: f32) -> MidiMsg {
    MidiMsg::ControlChange {
        channel: 0,
        cc,
        value: unit_to_midi_u7(value),
    }
}

impl ClapPlugin for OwbShowPlug {
    const CLAP_ID: &'static str = "com.owb.owb-show";
    const CLAP_DESCRIPTION: Option<&'static str> = Some(
        "The oscilloscope workbench show plugin: stereo pass-through with a lock-free audio tap (show runtime: )",
    );
    const CLAP_MANUAL_URL: Option<&'static str> = Some(Self::URL);
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = &[
        ClapFeature::AudioEffect,
        ClapFeature::Stereo,
        ClapFeature::Utility,
    ];
}

nih_export_clap!(OwbShowPlug);
