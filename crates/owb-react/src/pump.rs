//! The live tap pump: one music block → [`Tap`] → (latched modulators + trigger events) on
//! a [`Session`].
//!
//! The tap (`crate::tap`) and the trigger bridge (`crate::bridge`) are plain data; this
//! module is the one coupling a live run needs, so the CLI (`owb project play`), the GUI
//! live session and the Rack play thread all drive the same state machine in the same
//! order:
//!
//! ```text
//! live music input (pre-mix, interleaved f32) ──push──▶ Tap::push_samples
//!                                                        │ (one frame per video frame)
//!                                    ┌───────────────────┤
//!                    Session::latch_tap           AudioBridge::events
//!                    (Layer::Track, once per        (full-band + per-band
//!                     tap frame)                     onset + four levels)
//!                                                        │
//!                                              Session::on_audio (trigger rows)
//! ```
//!
//! # The input is the music, never the mix
//!
//! The pump is fed the **channel B / music signal before the mix**: the Rack's channel-B
//! slice (capture read or WAV bed frame), the live session's music-bed slice, the
//! `owb show --tap` replay. Feeding the post-mix frame would include the generated shape
//! and the modulation would drive itself.
//!
//! # One clock, one frame
//!
//! `frame_rate` is set to `fs / n` (`TapPump::for_frames`) so the tap emits exactly one
//! [`TapFrame`] per video frame; a run that pushes frame `k`'s music slice before rendering
//! frame `k` sees tap frame `k` in that same frame. The tap's own documented ±1-frame onset
//! quantisation and one-frame feature latency still describe when a *sample* is reflected
//! (a frame-length window plus the frame grid), not an extra delay here: the bridge maps a
//! frame synchronously.
//!
//! # Determinism
//!
//! No threads, clock, RNG or I/O: the same music blocks in the same order give the same
//! frames, the same latched values and the same fired rows. A live run and a replay of the
//! same music therefore drive the same picture.

use owb_project::{Quantise, Session};

use crate::bridge::{AudioBridge, BridgeSettings};
use crate::tap::{Tap, TapFrame, TapSettings};

/// The live tap pump: the streaming [`Tap`] plus its [`AudioBridge`], coupled to a
/// [`Session`].
#[derive(Debug)]
pub struct TapPump {
    tap: Tap,
    bridge: AudioBridge,
    /// Settings the tap was built with (kept so a reset can rebuild the filter state).
    settings: TapSettings,
    /// Sample rate the tap analyses at, Hz (the caller's stream rate).
    sample_rate: f64,
}

impl TapPump {
    /// A pump analysing at `sample_rate` with `settings` and no level hysteresis.
    ///
    /// For a live run at `n` samples per video frame use
    /// [`TapPump::for_frames`] so one tap frame is one video frame.
    pub fn new(sample_rate: f64, settings: TapSettings) -> Self {
        Self::with_bridge(sample_rate, settings, BridgeSettings::default())
    }

    /// [`TapPump::new`] with explicit bridge settings (`BridgeSettings::hysteresis`).
    pub fn with_bridge(sample_rate: f64, settings: TapSettings, bridge: BridgeSettings) -> Self {
        Self {
            tap: Tap::new(sample_rate, settings),
            bridge: AudioBridge::new(bridge),
            settings,
            sample_rate,
        }
    }

    /// A pump whose tap frame grid is the video frame grid: `settings.frame_rate` is
    /// `fs / n`, so `round(fs / frame_rate) == n` samples per tap frame. A non-finite or
    /// non-positive `n` falls back to the tap's own sanitisation (60 fps at `fs`).
    pub fn for_frames(sample_rate: f64, n: u32) -> Self {
        let frame_rate = if n == 0 {
            crate::tap::DEFAULT_FRAME_RATE
        } else {
            sample_rate / f64::from(n)
        };
        Self::new(
            sample_rate,
            TapSettings {
                frame_rate,
                sample_rate,
                ..TapSettings::default()
            },
        )
    }

    /// The tap (sample rate, frame length and cutoffs as sanitised).
    pub fn tap(&self) -> &Tap {
        &self.tap
    }

    /// The bridge (`hysteresis()` as sanitised).
    pub fn bridge(&self) -> &AudioBridge {
        &self.bridge
    }

    /// Drop the tap's filter/feature state and the bridge's dead-band: the next block starts
    /// as after a fresh construction (call it when the music restarts from the top).
    pub fn reset(&mut self) {
        self.tap = Tap::new(self.sample_rate, self.settings);
        self.bridge.reset();
    }

    /// Feed one block of the live music input (interleaved `f32`, `channels` per sample,
    /// pre-mix) and deliver every tap frame it completes.
    ///
    /// Each completed frame is latched into the session's parameter store once
    /// ([`Session::latch_tap`], `Layer::Track`) and then its eight [`owb_project::AudioEvent`]
    /// readings go through [`Session::on_audio`] at `quantise`, so the project's `audio`
    /// trigger rows fire from the same tap stream. Returns the frames the block completed
    /// (one per video frame at [`TapPump::for_frames`]'s grid).
    ///
    /// # Errors
    ///
    /// `Err` from [`Session::latch_tap`] (a modulator target that left the registry) or a
    /// refused write; the trigger events are not delivered for that frame then.
    pub fn push(
        &mut self,
        session: &mut Session,
        interleaved: &[f32],
        channels: usize,
        quantise: Quantise,
    ) -> Result<Vec<TapFrame>, String> {
        let frames = self.tap.push_samples(interleaved, channels);
        for frame in &frames {
            self.deliver(session, frame, quantise)?;
        }
        Ok(frames)
    }

    /// Latch one already-measured tap frame and deliver its events (the replay path: the
    /// frames come from `replay_wav`, not from [`TapPump::push`]).
    pub fn deliver(
        &mut self,
        session: &mut Session,
        frame: &TapFrame,
        quantise: Quantise,
    ) -> Result<(), String> {
        session.latch_tap(frame.level, frame.low, frame.mid, frame.high, frame.flux)?;
        for event in self.bridge.events(frame) {
            session.on_audio(event, quantise);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use owb_graph::{Graph, Node};
    use owb_project::{
        AudioBand, AudioKind, AudioTrigger, Cue, Oscillation, Project, Transition, Trigger,
        TriggerAction, TriggerOn,
    };

    const FS: f64 = 48_000.0;
    const N: u32 = 800;

    /// One oscillation whose scan is a `fit` node's margin: `fit.margin` is a graph slot, so
    /// a latched modulator on it changes the scanned frame.
    fn project(modulators: Vec<owb_project::TapModulator>) -> Project {
        let mut g = Graph::new();
        let text = g.add_node(Node::new("src", "text").with_text("A"));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![f64::from(N)]));
        g.connect((text, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));
        let mut p = Project::new("pump-test");
        p.bpm = 120.0;
        p.oscillations = vec![Oscillation::new("a", g)];
        p.cues = vec![Cue::new("a", 4.0, Transition::cut())];
        p.tap_modulators = modulators;
        p.triggers = vec![Trigger::new(
            TriggerOn::Audio(AudioTrigger {
                kind: AudioKind::Onset,
                band: Some(AudioBand::High),
                threshold: 0.05,
            }),
            TriggerAction::Next,
        )];
        p
    }

    /// One 2 kHz exponential click (the high band), the same shape the tap tests use.
    fn click() -> Vec<f32> {
        (0..720)
            .map(|i| {
                let t = i as f64 / FS;
                (0.9 * (-t / 0.004).exp() * (2.0 * std::f64::consts::PI * 2_000.0 * t).sin()) as f32
            })
            .collect()
    }

    fn silent_frame() -> Vec<f32> {
        vec![0.0f32; N as usize * 2]
    }

    fn click_frame() -> Vec<f32> {
        let mut block = silent_frame();
        for (slot, sample) in block.chunks_exact_mut(2).zip(click()) {
            slot[0] = sample;
            slot[1] = sample;
        }
        block
    }

    #[test]
    fn for_frames_puts_one_tap_frame_on_each_video_frame() {
        let pump = TapPump::for_frames(FS, N);
        assert_eq!(pump.tap().samples_per_frame(), N as usize);
        assert_eq!(pump.tap().sample_rate(), FS);
        // The tap sanitises a zero frame budget back to its own default grid.
        let fallback = TapPump::for_frames(FS, 0);
        assert_eq!(
            fallback.tap().samples_per_frame(),
            (FS / crate::tap::DEFAULT_FRAME_RATE).round() as usize
        );
    }

    #[test]
    fn push_latches_modulators_and_fires_the_bands_trigger_row_on_one_clock() {
        let mut session = Session::new(
            project(vec![owb_project::TapModulator {
                target: "fit.margin".into(),
                feature: owb_project::TapFeature::High,
                amount: 1.0,
                offset: 0.0,
            }]),
            owb_project::ClockSource::Internal,
        )
        .expect("the project loads");
        session.transport_start(0.0);
        let base = session.frame_now(0.0).expect("renders").expect("playing");

        let mut pump = TapPump::for_frames(FS, N);
        // Silence: one tap frame, no onset, the modulated margin at its minimum.
        let quiet = pump
            .push(&mut session, &silent_frame(), 2, Quantise::NextBeat)
            .expect("silence is accepted");
        assert_eq!(quiet.len(), 1, "one video frame is one tap frame");
        assert_eq!(quiet[0].index, 0);
        let quiet_frame = session.frame_now(0.0).expect("renders").expect("playing");
        assert_ne!(base.xy, quiet_frame.xy, "the modulator drives the picture");

        // The 2 kHz click: a high-band onset on the frame that contains it, the band row
        // fires at the next beat, and the high feature moves `fit.margin` to its maximum.
        let frames = pump
            .push(&mut session, &click_frame(), 2, Quantise::Now)
            .expect("the click is accepted");
        assert_eq!(frames.len(), 1);
        assert!(frames[0].onset, "the click onsets on its own frame");
        assert!(
            frames[0].high_flux > 0.05,
            "the click is a high-band attack: {}",
            frames[0].high_flux
        );
        // `fit.margin` spans 0..=0.5 and the modulator maps the high-band RMS onto the
        // full range: value = 0.5 * high.
        let want = frames[0].high * 0.5;
        assert!(want > 0.0, "the click carries high-band energy");
        assert_eq!(
            session.trigger_engine().param_value("fit.margin"),
            Some(want),
            "the high feature latched the mapped margin"
        );
        // The high-band onset row landed on the next beat query.
        session.beat_now(0.0);
        assert_eq!(
            session.control_log().len(),
            1,
            "the band-scoped audio row fired"
        );
        assert_eq!(session.control_log()[0].address, "onset/high");
        // `next` moved the playhead to cue 0 (the only cue, no loop): the beat did not
        // change but the row is logged exactly once.
        assert_eq!(session.control_log()[0].source, "audio");
    }

    #[test]
    fn pump_replay_matches_the_pushed_stream() {
        // The same music, push-per-frame and then delivered frame by frame, drives identical
        // state: the pump adds no latency or look-ahead of its own.
        let mut p = project(vec![owb_project::TapModulator {
            target: "fit.margin".into(),
            feature: owb_project::TapFeature::Flux,
            amount: 1.0,
            offset: 0.0,
        }]);
        p.triggers.clear();
        let mut live =
            Session::new(p.clone(), owb_project::ClockSource::Internal).expect("the project loads");
        let mut replay =
            Session::new(p, owb_project::ClockSource::Internal).expect("the project loads");

        let blocks = [silent_frame(), click_frame(), silent_frame()];
        let mut pump = TapPump::for_frames(FS, N);
        let mut frames = Vec::new();
        for block in &blocks {
            frames.extend(
                pump.push(&mut live, block, 2, Quantise::Now)
                    .expect("the block is accepted"),
            );
        }
        assert_eq!(frames.len(), blocks.len(), "one tap frame per block");

        let mut replay_pump = TapPump::for_frames(FS, N);
        for frame in &frames {
            replay_pump
                .deliver(&mut replay, frame, Quantise::Now)
                .expect("the replay frame is accepted");
        }
        assert_eq!(
            live.trigger_engine().param_value("fit.margin"),
            replay.trigger_engine().param_value("fit.margin"),
            "the pushed and replayed streams latch the same value"
        );
        let a = live.frame_now(0.0).expect("renders").expect("playing");
        let b = replay.frame_now(0.0).expect("renders").expect("playing");
        assert_eq!(a.xy, b.xy, "the pushed and replayed pictures agree");
    }
}
