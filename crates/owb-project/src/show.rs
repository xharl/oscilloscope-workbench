//! Show runtime: clock + trigger table + scene state (`docs/live-design.md` §6.2).
//!
//! [`ShowRuntime`] is the live show's one object. It wraps a [`Session`] (which owns the
//! compiled [`ProjectEngine`](crate::ProjectEngine) and [`TriggerEngine`]) and the scene
//! runtime from [`crate::scene`], so a show can be driven from one place:
//!
//! ```text
//! MIDI / OSC / audio ─→ Session::on_* ─→ TriggerEngine ─→ quantised action
//! │
//! clock (internal / MIDI / host) ───────┤
//! ▼
//! scene hook ─→ ShowRuntime scene switch
//! │
//! frame_now() ─────┴─→ Frame
//! ```
//!
//! # Clocks
//!
//! [`ShowClock`] names the three clocks of §3.1: [`ShowClock::Internal`] (the session's
//! `LocalTransport`), [`ShowClock::Midi`] (the 24 ppqn `MidiClockFollower`), and
//! [`ShowClock::Host`] (a DAW transport). The host clock is driven explicitly through
//! [`ShowRuntime::set_host_transport`] with `(playing, pos_beats, bpm)` — never a wall
//! clock — and the runtime advances its internal rail to the reported position, so the
//! trigger table's quantisation uses exactly the host's beats.
//!
//! # Scene launches
//!
//! A `scene` trigger row is handed to [`SceneHook`](crate::SceneHook) when the session's
//! quantisation point lands (a bar line for the default `NextBar`, or the next beat for
//! `NextBeat`). The hook records the request and [`ShowRuntime`] resolves the scene through
//! [`SceneState`], compiles it once, and launches it with [`SceneRuntime`] at that beat.
//! The scene's own beat starts at zero at the launch (`scene_start_beat`), matching
//! [`crate::scene`]'s local-beat rule. Switching between launched scenes uses the
//! sample-domain crossfade (`scene_fade_samples`, zero = cut).
//!
//! # Determinism and the control log
//!
//! No wall clock, no RNG, no I/O: the same event stream and clock steps always produce the
//! same beats, frames, scene states and control-log bytes. [`ShowRuntime::control_log`]
//! returns the trigger engine's deterministic [`ControlEvent`] sequence (one row per
//! accepted firing and momentary release); [`ShowRuntime::control_log_jsonl`] serialises it
//! as JSONL, so a live run and a replay of the same script can be compared byte for byte.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use owb_control::midi::MidiMsg;
use owb_control::osc::{OscMessage, SessionRouteError};
use owb_core::frame::Frame;

use crate::engine::ProjectEngine;
use crate::project::{Cue, Project, Scene, Transition};
use crate::scene::{SceneRuntime, SceneState};
use crate::session::{ClockSource, PositionInfo, Quantise, Session};
use crate::tap_mod::{self, TapFeature, TapModulator};
use crate::trigger::{AudioEvent, ControlEvent, TriggerEngine};

/// A scene's single playback cue is effectively unbounded: the scene is driven by its own
/// local beat until another scene is launched, so the synthetic cue never wraps or clamps.
const SCENE_CUE_BEATS: f64 = 1.0e9;

/// Sanitise one tap feature into `0..=1`: a non-finite reading is `0.0`, everything else
/// is clamped.
fn sanitise_tap_feature(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Where a [`ShowRuntime`]'s beat comes from (`docs/live-design.md` §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShowClock {
    /// The session's own `LocalTransport` at the project's bpm.
    Internal,
    /// An external MIDI clock (24 ppqn, Start/Stop/Continue).
    Midi,
    /// A DAW host transport, reported through [`ShowRuntime::set_host_transport`].
    Host,
}

/// Host-transport state for [`ShowClock::Host`].
#[derive(Debug, Clone, Copy)]
struct HostTransport {
    /// What the host last reported.
    playing: bool,
    /// Last reported beat position, clamped to `>= 0`.
    pos_beats: f64,
    /// Last reported tempo, in bpm.
    bpm: f64,
    /// Whether the runtime's internal rail was playing on the previous sync.
    was_playing: bool,
    /// The position the internal rail was last advanced to.
    last_beat: f64,
}

impl HostTransport {
    fn new(bpm: f64) -> Self {
        Self {
            playing: false,
            pos_beats: 0.0,
            bpm,
            was_playing: false,
            last_beat: 0.0,
        }
    }
}

/// The live show runtime: session (engine + trigger table) plus scene state and clock.
#[derive(Debug)]
pub struct ShowRuntime {
    clock: ShowClock,
    session: Session,
    /// Requests delivered by the session's scene hook, drained on the next advance.
    scene_requests: Arc<Mutex<Vec<String>>>,
    /// One compiled engine per launched scene name.
    scene_engines: BTreeMap<String, ProjectEngine>,
    /// The current scene and any crossfade window (absent until the first scene launch).
    scene_runtime: Option<SceneRuntime>,
    /// Timeline beat the current scene started at (its local beat 0).
    scene_origin: f64,
    /// Timeline beat the outgoing scene started at while a crossfade is running.
    outgoing_origin: f64,
    /// Crossfade window length in samples for scene switches (0 = cut).
    scene_fade_samples: u32,
    host: HostTransport,
    /// Installed tap modulators, driven by [`ShowRuntime::latch_tap`].
    tap_modulators: Vec<TapModulator>,
}

impl ShowRuntime {
    /// Build a show runtime for `project` with `clock`; scene switches are hard cuts.
    pub fn new(project: Project, clock: ShowClock) -> Result<Self, String> {
        Self::with_scene_fade_samples(project, clock, 0)
    }

    /// Build a show runtime whose scene switches crossfade over `fade_samples` samples.
    ///
    /// `0` reads as a one-sample cut, matching [`crate::scene::SceneRuntime`].
    pub fn with_scene_fade_samples(
        project: Project,
        clock: ShowClock,
        fade_samples: u32,
    ) -> Result<Self, String> {
        let session_clock = match clock {
            ShowClock::Internal | ShowClock::Host => ClockSource::Internal,
            ShowClock::Midi => ClockSource::Midi,
        };
        let mut session = Session::new(project, session_clock)?;
        if clock == ShowClock::Host {
            // The hidden internal rail waits for a host transport report; a fresh
            // `LocalTransport` is playing at beat 0.
            session.transport_stop(0.0);
        }
        let scene_requests = Arc::new(Mutex::new(Vec::new()));
        let sink = scene_requests.clone();
        session.set_scene_hook(move |scene: &Scene| {
            let mut queue = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.push(scene.name.clone());
        });
        let bpm = session.project().bpm;
        Ok(Self {
            clock,
            session,
            scene_requests,
            scene_engines: BTreeMap::new(),
            scene_runtime: None,
            scene_origin: 0.0,
            outgoing_origin: 0.0,
            scene_fade_samples: fade_samples,
            host: HostTransport::new(bpm),
            tap_modulators: Vec::new(),
        })
    }

    /// The clock this runtime was built with.
    pub fn clock(&self) -> ShowClock {
        self.clock
    }

    /// The project the runtime plays.
    pub fn project(&self) -> &Project {
        self.session.project()
    }

    /// The session inside this runtime.
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// The trigger engine's matching state and parameter values.
    pub fn trigger_engine(&self) -> &TriggerEngine {
        self.session.trigger_engine()
    }

    /// The resolved value of a registry parameter, when the id exists.
    pub fn param_value(&self, id: &str) -> Option<f64> {
        self.session.trigger_engine().param_value(id)
    }

    /// The scene the trigger engine last switched to, if any.
    pub fn requested_scene(&self) -> Option<&str> {
        self.session.requested_scene()
    }

    /// The deterministic control log of every accepted control event.
    pub fn control_log(&self) -> &[ControlEvent] {
        self.session.control_log()
    }

    /// The control log as JSONL (one `ControlEvent` object per line, each terminated by
    /// `\n`; empty log => empty string).
    pub fn control_log_jsonl(&self) -> Result<String, String> {
        let mut out = String::new();
        for event in self.session.control_log() {
            let line = serde_json::to_string(event)
                .map_err(|err| format!("show runtime: control log serialise failed: {err}"))?;
            out.push_str(&line);
            out.push('\n');
        }
        Ok(out)
    }

    /// Length in samples of every scene-switch crossfade window (0 = cut).
    pub fn scene_fade_samples(&self) -> u32 {
        self.scene_fade_samples
    }

    /// Change the scene-switch crossfade length before the first scene launches.
    ///
    /// Returns `Err` once a scene runtime exists: its window length is fixed at creation.
    pub fn set_scene_fade_samples(&mut self, samples: u32) -> Result<(), String> {
        if self.scene_runtime.is_some() {
            return Err(
                "show runtime: the scene fade length cannot change after a scene has launched"
                    .to_string(),
            );
        }
        self.scene_fade_samples = samples;
        Ok(())
    }

    // ---- clock / transport -------------------------------------------------------------

    /// `true` while the active clock is running.
    pub fn is_playing(&self, now_secs: f64) -> bool {
        match self.clock {
            ShowClock::Host => self.host.playing,
            ShowClock::Internal | ShowClock::Midi => self.session.is_playing(now_secs),
        }
    }

    /// `true` while a hold freezes the rendered beat.
    pub fn is_held(&self) -> bool {
        self.session.is_held()
    }

    /// Internal clock only: advance the transport by `dt_s` seconds. A no-op for the MIDI
    /// and host clocks (the tick train / host report moves those).
    pub fn advance_internal(&mut self, dt_s: f64) {
        if self.clock == ShowClock::Internal {
            self.session.advance_internal(dt_s);
        }
    }

    /// Report the host transport (`pos_beats`, `bpm`, `playing`); valid only when the
    /// runtime was built with [`ShowClock::Host`].
    ///
    /// Non-finite positions/tempos are rejected; a negative position reads as 0. The
    /// next beat/frame/position call advances the internal quantise rail to this position,
    /// so no wall clock is involved.
    pub fn set_host_transport(
        &mut self,
        playing: bool,
        pos_beats: f64,
        bpm: f64,
    ) -> Result<(), String> {
        if self.clock != ShowClock::Host {
            return Err("show runtime: set_host_transport requires the host clock".to_string());
        }
        if !pos_beats.is_finite() {
            return Err(format!(
                "show runtime: host position must be finite, got {pos_beats}"
            ));
        }
        if !(bpm.is_finite() && bpm > 0.0) {
            return Err(format!(
                "show runtime: host bpm must be finite and > 0, got {bpm}"
            ));
        }
        self.host.playing = playing;
        self.host.pos_beats = pos_beats.max(0.0);
        self.host.bpm = bpm;
        Ok(())
    }

    /// Host Start: rewind to beat 0 and play.
    pub fn transport_start(&mut self, now_secs: f64) {
        self.session.transport_start(now_secs);
        if self.clock == ShowClock::Host {
            self.host.playing = true;
            self.host.pos_beats = 0.0;
            self.host.last_beat = 0.0;
            self.host.was_playing = true;
        }
    }

    /// Host Continue: play on from the current position.
    pub fn transport_continue(&mut self, now_secs: f64) {
        self.session.transport_continue(now_secs);
        if self.clock == ShowClock::Host {
            self.host.playing = true;
            if !self.host.was_playing {
                self.host.last_beat = self.host.pos_beats;
                self.host.was_playing = true;
            }
        }
    }

    /// Host Stop: freeze where it stands.
    pub fn transport_stop(&mut self, now_secs: f64) {
        self.session.transport_stop(now_secs);
        if self.clock == ShowClock::Host {
            self.host.playing = false;
            self.host.was_playing = false;
        }
    }

    // ---- input events ------------------------------------------------------------------

    /// Feed one MIDI message (delegates to [`Session::on_midi`]).
    pub fn on_midi(&mut self, msg: &MidiMsg, at_secs: f64, quantise: Quantise) {
        self.session.on_midi(msg, at_secs, quantise);
    }

    /// Feed one OSC message (delegates to [`Session::on_osc`]).
    pub fn on_osc(&mut self, msg: &OscMessage, at_secs: f64, quantise: Quantise) -> bool {
        self.session.on_osc(msg, at_secs, quantise)
    }

    /// Feed one audio-tap reading (delegates to [`Session::on_audio`]).
    pub fn on_audio(&mut self, event: AudioEvent, quantise: Quantise) -> bool {
        self.session.on_audio(event, quantise)
    }

    /// Switch to the scene called `name` at `quantise` — the same rail a `scene` trigger row
    /// and `/owb/session/scene/<name>` take, and what the workbench's jack-bay fire button
    /// calls. `Err` (nothing queued) when the project has no such scene.
    pub fn scene(&mut self, name: &str, quantise: Quantise) -> Result<(), SessionRouteError> {
        self.session.scene(name, quantise)
    }

    /// Fire trigger row `row` by hand at `quantise`: the row's action lands on the same rail
    /// a live MIDI/OSC event uses ([`Session::fire_row`]).
    ///
    /// A `scene` row's switch lands through the session's scene hook, so this is the
    /// jack-bay button: arm it in the UI, click it, and the scene launches on the run's
    /// quantise like a mapped controller would have done it.
    pub fn fire_row(&mut self, row: usize, quantise: Quantise) -> Result<(), String> {
        self.session.fire_row(row, quantise)
    }

    // ---- tap modulators ----------------------------------------------------------------

    /// Install the tap modulators [`ShowRuntime::latch_tap`] drives.
    ///
    /// The list is validated against the registry
    /// (`tap_mod::validate_tap_modulators`): an unknown or blank target and a non-finite
    /// `amount` / `offset` are rejected and the previously installed list is left
    /// untouched. An empty list is allowed (no modulator is driven).
    pub fn set_tap_modulators(&mut self, modulators: Vec<TapModulator>) -> Result<(), String> {
        let registry = self.session.trigger_engine().params().registry();
        tap_mod::validate_tap_modulators(registry, &modulators)?;
        self.tap_modulators = modulators;
        Ok(())
    }

    /// The installed tap modulators, in latch order.
    pub fn tap_modulators(&self) -> &[TapModulator] {
        &self.tap_modulators
    }

    /// Latch one audio-tap frame into the parameter store's modulator slot
    /// ([`Layer::Track`]).
    ///
    /// The tap frame cadence is the lock: the caller calls `latch_tap` once per
    /// `TapFrame` (feeds it from the WAV replay, from the ring); modulated
    /// parameters change only when a new frame is latched, never mid-frame. No wall
    /// clock and no allocation once the modulator list is set (the borrowed slice is
    /// iterated; its target ids are borrowed, never cloned).
    ///
    /// Each feature is sanitised (`!finite -> 0.0`, then clamped to `0..=1`); each
    /// modulator resolves its target `ParamSpec` from the registry and writes
    /// `tap_mod::modulated_value(spec.min, spec.max, offset, amount, feature)` through
    /// [`Session::set_track_param`]. Returns how many values were written; with no
    /// modulators it is a no-op returning `Ok(0)`.
    ///
    /// [`Layer::Track`]: owb_params::Layer::Track
    ///
    /// # Errors
    ///
    /// `Err` when a target is no longer in the registry (cannot happen through
    /// [`ShowRuntime::set_tap_modulators`]) or a write is refused.
    pub fn latch_tap(
        &mut self,
        level: f64,
        low: f64,
        mid: f64,
        high: f64,
        flux: f64,
    ) -> Result<usize, String> {
        if self.tap_modulators.is_empty() {
            return Ok(0);
        }
        let features = [
            sanitise_tap_feature(level),
            sanitise_tap_feature(low),
            sanitise_tap_feature(mid),
            sanitise_tap_feature(high),
            sanitise_tap_feature(flux),
        ];
        let mut written = 0usize;
        for modulator in &self.tap_modulators {
            let Some(spec) = self
                .session
                .trigger_engine()
                .params()
                .registry()
                .get(&modulator.target)
            else {
                return Err(format!(
                    "show runtime: tap modulator target {:?} is not in the registry",
                    modulator.target
                ));
            };
            let feature_value = match modulator.feature {
                TapFeature::Level => features[0],
                TapFeature::Low => features[1],
                TapFeature::Mid => features[2],
                TapFeature::High => features[3],
                TapFeature::Flux => features[4],
            };
            let value = tap_mod::modulated_value(
                spec.min,
                spec.max,
                modulator.offset,
                modulator.amount,
                feature_value,
            );
            self.session.set_track_param(&modulator.target, value)?;
            written += 1;
        }
        Ok(written)
    }

    // ---- playhead ----------------------------------------------------------------------

    /// Advance the active clock and apply any quantised actions that come due, returning
    /// the rendered beat (`None` while stopped / not locked).
    pub fn beat_now(&mut self, now_secs: f64) -> Result<Option<f64>, String> {
        self.advance(now_secs)
    }

    /// The frame for the current beat, or `None` when the transport has no beat.
    ///
    /// Once a scene has been launched its frame (at the scene's own local beat, blended
    /// through any running crossfade) is returned; before that the timeline frame does.
    pub fn frame_now(&mut self, now_secs: f64) -> Result<Option<Frame>, String> {
        let Some(beat) = self.advance(now_secs)? else {
            return Ok(None);
        };
        if self.scene_runtime.is_some() {
            return self.render_scene_frame(beat).map(Some);
        }
        let effective_now = match self.clock {
            ShowClock::Host => 0.0,
            ShowClock::Internal | ShowClock::Midi => now_secs,
        };
        self.session.frame_now(effective_now)
    }

    /// Beat, cue, position in the cue, project length and tempo.
    ///
    /// As with [`Session::position`], calling this also lands due quantised actions (so a
    /// scene launch does not wait for the next frame call).
    pub fn position(&mut self, now_secs: f64) -> Result<Option<PositionInfo>, String> {
        let Some(beat) = self.advance(now_secs)? else {
            return Ok(None);
        };
        match self.clock {
            ShowClock::Host => {
                let project = self.session.project();
                let locate = project.locate(beat);
                Ok(Some(PositionInfo {
                    beat,
                    cue_index: locate.cue_index,
                    beat_in_cue: locate.beat_in_cue,
                    total_beats: project.total_beats(),
                    bpm: self.host.bpm,
                }))
            }
            ShowClock::Internal | ShowClock::Midi => Ok(self.session.position(now_secs)),
        }
    }

    // ---- scene state -------------------------------------------------------------------

    /// The scene playing now (the incoming scene once its crossfade window is done).
    pub fn current_scene(&self) -> Option<&str> {
        self.scene_runtime
            .as_ref()
            .map(|runtime| runtime.current().name.as_str())
    }

    /// The current scene's resolved state.
    pub fn current_scene_state(&self) -> Option<&SceneState> {
        self.scene_runtime.as_ref().map(|runtime| runtime.current())
    }

    /// `true` while a scene-switch crossfade window is still running.
    pub fn is_fading(&self) -> bool {
        self.scene_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.is_fading())
    }

    /// Monotonic scene-switch counter: the first launched scene is generation 0, +1 per
    /// subsequent launch; `None` before the first launch.
    pub fn scene_generation(&self) -> Option<u64> {
        self.scene_runtime
            .as_ref()
            .map(|runtime| runtime.generation())
    }

    /// Timeline beat the current scene launched on (its local beat 0).
    pub fn scene_start_beat(&self) -> Option<f64> {
        self.scene_runtime.as_ref().map(|_| self.scene_origin)
    }

    // ---- internals ---------------------------------------------------------------------

    /// Advance the clock, resolve due actions, drain scene requests and return the beat.
    fn advance(&mut self, now_secs: f64) -> Result<Option<f64>, String> {
        let effective_now = match self.clock {
            ShowClock::Host => {
                self.sync_host();
                0.0
            }
            ShowClock::Internal | ShowClock::Midi => now_secs,
        };
        let beat = self.session.beat_now(effective_now);
        if let Some(beat) = beat {
            self.process_scene_requests(beat)?;
        }
        Ok(beat)
    }

    /// Advance the hidden internal rail to the host's reported position.
    ///
    /// The rail runs at the project bpm so a beat delta maps to a deterministic `dt_s`
    /// regardless of the host's tempo; the host's own tempo is reported by `position`.
    fn sync_host(&mut self) {
        if self.clock != ShowClock::Host {
            return;
        }
        let project_bpm = self.session.project().bpm;
        let playing = self.host.playing;
        let pos = self.host.pos_beats;
        if !playing {
            if self.host.was_playing {
                self.session.transport_stop(0.0);
                self.host.was_playing = false;
            }
            return;
        }
        let backward = pos < self.host.last_beat;
        if backward {
            // A host seek backwards restarts the timeline from 0 and lands on `pos`.
            self.session.transport_start(0.0);
            let dt = pos * 60.0 / project_bpm;
            if dt > 0.0 {
                self.session.advance_internal(dt);
            }
        } else {
            if !self.host.was_playing {
                // Continue from the frozen hidden beat so a trigger delivered while the
                // host was stopped keeps its quantise point.
                self.session.transport_continue(0.0);
            }
            let delta = pos - self.host.last_beat;
            if delta > 0.0 {
                self.session.advance_internal(delta * 60.0 / project_bpm);
            }
        }
        self.host.was_playing = true;
        self.host.last_beat = pos;
    }

    /// Resolve and launch every scene request delivered by the trigger engine's hook.
    fn process_scene_requests(&mut self, beat: f64) -> Result<(), String> {
        let names: Vec<String> = {
            let mut queue = self
                .scene_requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *queue)
        };
        for name in names {
            let project = self.session.project().clone();
            let state = resolve_scene(&project, &name, beat)?;
            if !self.scene_engines.contains_key(&state.name) {
                let engine = build_scene_engine(&project, &state)?;
                self.scene_engines.insert(state.name.clone(), engine);
            }
            let previous_origin = self.scene_origin;
            let fade_samples = self.scene_fade_samples;
            if let Some(runtime) = self.scene_runtime.as_mut() {
                self.outgoing_origin = previous_origin;
                runtime.switch_to(state, beat);
                self.scene_origin = beat;
            } else {
                let runtime = SceneRuntime::new(state, fade_samples);
                self.scene_origin = beat;
                self.outgoing_origin = beat;
                self.scene_runtime = Some(runtime);
            }
        }
        Ok(())
    }

    /// Render the current scene frame at timeline `beat`, blending a running crossfade.
    fn render_scene_frame(&mut self, beat: f64) -> Result<Frame, String> {
        let fading = self
            .scene_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.is_fading());
        if fading {
            let (outgoing, incoming, incoming_start, outgoing_start) = {
                let runtime = self
                    .scene_runtime
                    .as_ref()
                    .ok_or_else(|| "show runtime: no scene runtime".to_string())?;
                let window = runtime
                    .switching()
                    .ok_or_else(|| "show runtime: no scene switch window".to_string())?;
                (
                    window.outgoing().name.clone(),
                    window.incoming().name.clone(),
                    window.start_beat(),
                    self.outgoing_origin,
                )
            };
            let out_frame = self.scene_frame(&outgoing, beat - outgoing_start)?;
            let in_frame = self.scene_frame(&incoming, beat - incoming_start)?;
            let runtime = self
                .scene_runtime
                .as_mut()
                .ok_or_else(|| "show runtime: no scene runtime".to_string())?;
            runtime.mix(&out_frame, &in_frame)
        } else {
            let (name, local_beat) = {
                let runtime = self
                    .scene_runtime
                    .as_ref()
                    .ok_or_else(|| "show runtime: no scene runtime".to_string())?;
                (runtime.current().name.clone(), beat - self.scene_origin)
            };
            self.scene_frame(&name, local_beat)
        }
    }

    /// Render one launched scene's frame at its own local beat.
    fn scene_frame(&mut self, name: &str, local_beat: f64) -> Result<Frame, String> {
        let engine = self
            .scene_engines
            .get_mut(name)
            .ok_or_else(|| format!("show runtime: scene {name:?} has no compiled engine"))?;
        engine.frame_at(local_beat)
    }
}

/// Resolve a scene trigger's name into the state the show should render.
///
/// A scene that names its own oscillation resolves directly. A bare scene (parameters /
/// look / motion only, no oscillation) borrows the oscillation of the timeline cue the
/// launch beat falls on, like a cue that names the scene without an oscillation.
fn resolve_scene(project: &Project, name: &str, beat: f64) -> Result<SceneState, String> {
    let scene = project
        .scene(name)
        .ok_or_else(|| format!("show runtime: unknown scene {name:?}"))?;
    if scene.oscillation.is_some() {
        return SceneState::for_scene(project, scene);
    }
    let pos = project.locate(beat);
    let oscillation = project
        .cues
        .get(pos.cue_index)
        .and_then(|cue| project.cue_oscillation(cue))
        .map(|osc| osc.name.clone())
        .ok_or_else(|| {
            format!(
                "show runtime: scene {name:?} names no oscillation and the timeline has none to lend it"
            )
        })?;
    let cue = Cue::new(oscillation, 1.0, Transition::cut()).with_scene(name);
    SceneState::for_cue(project, &cue)
}

/// Compile a single-scene playback project for `state`.
///
/// `SceneState::apply` writes the scene's look / motion onto its oscillation and its
/// parameters into the graph nodes, keeping the project's whole oscillation table so a
/// cross-oscillation local-morph target on a sibling still resolves. Only the scene's own
/// oscillation plays: the synthetic one-cue project puts that oscillation at beat 0 with an
/// effectively unbounded cue, so `frame_at(local_beat)` renders the scene on its own local
/// clock and a scene that changes `scan.samples` cannot clash with another oscillation's
/// frame budget.
fn build_scene_engine(project: &Project, state: &SceneState) -> Result<ProjectEngine, String> {
    let mut sub = state.apply(project)?;
    sub.scenes.clear();
    sub.triggers.clear();
    sub.cues = vec![Cue::new(
        state.oscillation.clone(),
        SCENE_CUE_BEATS,
        Transition::cut(),
    )];
    sub.looping = false;
    ProjectEngine::new(&sub)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osc::{MotionMode, OscLook, OscMorph, OscMorphTarget, OscMotion, Oscillation};
    use crate::project::{
        ParamAction, ParamCurve, ProjectSettings, Scene, Trigger, TriggerAction, TriggerOn,
    };
    use owb_graph::{Graph, Node};
    use serde_json::Value;

    const N: f64 = 64.0;

    fn graph(text: &str, tx: f64) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let xform =
            g.add_node(Node::new("xform", "transform").with_params(vec![tx, 0.0, 0.0, 1.0, 1.0]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![N]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (xform, 0));
        g.connect((xform, 0), (scan, 0));
        g
    }

    fn osc(name: &str, text: &str, tx: f64) -> Oscillation {
        Oscillation::new(name, graph(text, tx))
    }

    fn sway(period_beats: f64, amp: f64, phase: f64) -> OscMotion {
        OscMotion {
            mode: MotionMode::Sway,
            period_beats,
            amp,
            phase,
        }
    }

    fn note_on(note: u8) -> MidiMsg {
        MidiMsg::NoteOn {
            channel: 0,
            note,
            velocity: 100,
        }
    }

    /// Three oscillations, three named scenes on them, three 8-beat cues, and the trigger
    /// table: notes 36/37/38 launch `intro`/`verse`/`chorus` on the next bar (row default),
    /// note 39 launches `verse` on the next beat.
    fn show_project() -> Project {
        let mut intro = Scene::new("intro");
        intro.oscillation = Some("a".into());
        intro.params.insert("xform.tx".into(), 0.25);
        intro.look = Some(OscLook {
            exposure: 2.0,
            ..OscLook::default()
        });
        intro.motion = Some(sway(3.0, 0.20, 0.0));

        let mut verse = Scene::new("verse");
        verse.oscillation = Some("b".into());
        verse.params.insert("xform.tx".into(), -0.20);
        verse.motion = Some(sway(2.5, 0.15, 0.125));

        let mut chorus = Scene::new("chorus");
        chorus.oscillation = Some("c".into());
        chorus.params.insert("xform.tx".into(), 0.35);
        chorus.look = Some(OscLook {
            exposure: 4.2,
            ..OscLook::default()
        });
        chorus.motion = Some(sway(2.25, 0.25, 0.5));

        let p = Project {
            name: "show-test".into(),
            bpm: 120.0,
            meter: [4, 4],
            clock: "internal".into(),
            looping: false,
            settings: ProjectSettings::default(),
            oscillations: vec![osc("a", "A", 0.0), osc("b", "B", 0.3), osc("c", "C", -0.1)],
            scenes: vec![intro, verse, chorus],
            cues: vec![
                Cue::new("a", 8.0, Transition::cut()).with_scene("intro"),
                Cue::new("b", 8.0, Transition::cut()).with_scene("verse"),
                Cue::new("c", 8.0, Transition::cut()).with_scene("chorus"),
            ],
            triggers: vec![
                Trigger::new(TriggerOn::Note(36), TriggerAction::Scene("intro".into())),
                Trigger::new(TriggerOn::Note(37), TriggerAction::Scene("verse".into())),
                Trigger::new(TriggerOn::Note(38), TriggerAction::Scene("chorus".into())),
                Trigger::new(TriggerOn::Note(39), TriggerAction::Scene("verse".into()))
                    .with_quantise(Quantise::NextBeat),
            ],
            automation: Vec::new(),
        };
        p.validate().expect("show fixture must be valid");
        p
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[derive(Debug, PartialEq)]
    struct Sample {
        beat: f64,
        cue_index: usize,
        bpm: f64,
        scene: Option<String>,
        scene_start: Option<f64>,
        generation: Option<u64>,
        frame: Frame,
    }

    #[derive(Debug, PartialEq)]
    struct ShowArtifacts {
        samples: Vec<Sample>,
        jsonl: String,
    }

    fn push_frame_bytes(out: &mut Vec<u8>, v: f32) {
        out.extend_from_slice(&v.to_bits().to_le_bytes());
    }

    /// Every field of the captured show, serialised byte for byte (no float formatting).
    fn artifact_bytes(artifacts: &ShowArtifacts) -> Vec<u8> {
        let mut out = artifacts.jsonl.as_bytes().to_vec();
        for s in &artifacts.samples {
            out.extend_from_slice(&s.beat.to_bits().to_le_bytes());
            out.extend_from_slice(&(s.cue_index as u64).to_le_bytes());
            out.extend_from_slice(&s.bpm.to_bits().to_le_bytes());
            match &s.scene {
                None => out.push(0),
                Some(name) => {
                    out.push(1);
                    out.extend_from_slice(&(name.len() as u64).to_le_bytes());
                    out.extend_from_slice(name.as_bytes());
                }
            }
            match s.scene_start {
                None => out.push(0),
                Some(beat) => {
                    out.push(1);
                    out.extend_from_slice(&beat.to_bits().to_le_bytes());
                }
            }
            match s.generation {
                None => out.push(0),
                Some(gen) => {
                    out.push(1);
                    out.extend_from_slice(&gen.to_le_bytes());
                }
            }
            out.extend_from_slice(&s.frame.index.to_le_bytes());
            out.extend_from_slice(&s.frame.n.to_le_bytes());
            out.extend_from_slice(&s.frame.generation.to_le_bytes());
            out.extend_from_slice(&(s.frame.xy.len() as u64).to_le_bytes());
            for v in &s.frame.xy {
                push_frame_bytes(&mut out, *v);
            }
            match &s.frame.z {
                None => out.push(0),
                Some(z) => {
                    out.push(1);
                    out.extend_from_slice(&(z.len() as u64).to_le_bytes());
                    for v in z {
                        push_frame_bytes(&mut out, *v);
                    }
                }
            }
        }
        out
    }

    /// Run the scripted show on the internal clock at 120 bpm in exact 0.25 s steps
    /// (`0.5` beat per frame): events are delivered at their arrival time and frames are
    /// captured at every step through beat 16.
    fn run_scripted_show(project: &Project, script: &[(f64, u8)]) -> Result<ShowArtifacts, String> {
        let mut show = ShowRuntime::new(project.clone(), ShowClock::Internal)?;
        show.transport_start(0.0);
        let dt = 0.25;
        let steps = 32usize; // 8 s = 16 beats
        let mut samples = Vec::new();
        let mut cursor = 0usize;
        for step in 0..=steps {
            let now = step as f64 * dt;
            while cursor < script.len() && script[cursor].0 <= now + 1e-12 {
                let note = script[cursor].1;
                show.on_midi(&note_on(note), now, Quantise::NextBar);
                cursor += 1;
            }
            if step > 0 {
                show.advance_internal(dt);
            }
            let frame = show
                .frame_now(now)?
                .ok_or_else(|| "scripted show: no frame while playing".to_string())?;
            let pos = show
                .position(now)?
                .ok_or_else(|| "scripted show: no position while playing".to_string())?;
            samples.push(Sample {
                beat: pos.beat,
                cue_index: pos.cue_index,
                bpm: pos.bpm,
                scene: show.current_scene().map(str::to_string),
                scene_start: show.scene_start_beat(),
                generation: show.scene_generation(),
                frame,
            });
        }
        let jsonl = show.control_log_jsonl()?;
        Ok(ShowArtifacts { samples, jsonl })
    }

    /// Done criterion: a 3-scene scripted show launches each scene exactly on the bar line,
    /// renders the scene at its own local beat 0, and a second ("replay") run of the same
    /// script is byte-identical to the live run (frames, positions, scenes and control
    /// log).
    #[test]
    fn show_three_scene_scripted_show_lands_on_bars_and_replays_byte_identically() {
        let project = show_project();
        let script = [(0.75, 36u8), (3.0, 37), (4.5, 38)];

        let live = run_scripted_show(&project, &script).expect("the live show runs");
        let replay = run_scripted_show(&project, &script).expect("the replay runs");

        // Byte-identical: every captured beat, frame float bit, scene and log byte.
        assert_eq!(
            artifact_bytes(&live),
            artifact_bytes(&replay),
            "live == replay byte-identical"
        );
        assert_eq!(live.jsonl, replay.jsonl);

        // Step 8 = beat 4.0 (bar 1), 16 = beat 8.0 (bar 2), 24 = beat 12.0 (bar 3).
        let at = |step: usize| &live.samples[step];
        assert!(close(at(7).beat, 3.5));
        assert_eq!(at(7).scene, None, "no scene before the bar line");
        assert_eq!(at(7).generation, None);

        for (step, name, start, generation) in [
            (8usize, "intro", 4.0, 0u64),
            (16, "verse", 8.0, 1),
            (24, "chorus", 12.0, 2),
        ] {
            let sample = at(step);
            assert!(close(sample.beat, start), "{name}: beat {}", sample.beat);
            assert_eq!(sample.scene.as_deref(), Some(name), "step {step}");
            assert!(
                close(sample.scene_start.expect("a launched scene"), start),
                "{name}: launch beat {:?}",
                sample.scene_start
            );
            assert_eq!(sample.generation, Some(generation), "{name}");
        }
        // The launches did not happen a frame early: still the previous scene (or none).
        assert_eq!(at(15).scene.as_deref(), Some("intro"));
        assert_eq!(at(23).scene.as_deref(), Some("verse"));

        // Each launched frame is the scene engine's own local beat 0, not the timeline pose.
        for (step, name, launch) in [
            (8usize, "intro", 4.0),
            (16, "verse", 8.0),
            (24, "chorus", 12.0),
        ] {
            let state = SceneState::for_name(&project, name).expect("the scene resolves");
            let mut engine =
                build_scene_engine(&project, &state).expect("the scene engine compiles");
            let expected = engine.frame_at(0.0).expect("local beat 0 renders");
            assert_eq!(
                at(step).frame,
                expected,
                "{name} must render its own beat 0 at launch"
            );
            assert_ne!(
                at(step).frame,
                engine.frame_at(launch).expect("the later beat renders"),
                "{name} must not render the timeline beat"
            );
        }

        // The control log is one JSONL line per accepted event (the three scene firings).
        let lines: Vec<&str> = live.jsonl.lines().collect();
        assert_eq!(lines.len(), 3, "{:?}", live.jsonl);
        assert!(live.jsonl.ends_with('\n'));
        for (line, target) in lines.iter().zip(["intro", "verse", "chorus"]) {
            let value: Value = serde_json::from_str(line).expect("a JSON object per line");
            assert_eq!(value["source"], "note");
            assert_eq!(value["action"], "scene");
            assert_eq!(value["quantise"], "next_bar");
            assert_eq!(value["target"], target);
            assert_eq!(
                value["released"],
                Value::Null,
                "released is omitted when false"
            );
        }
    }

    /// Scene launches honour both quantises: `NextBar` waits for the bar line and
    /// `NextBeat` for the next integer beat of the session.
    #[test]
    fn show_quantises_scene_launches_to_beat_and_bar() {
        let project = show_project();
        let mut show = ShowRuntime::new(project, ShowClock::Internal).expect("the show loads");
        show.transport_start(0.0);

        show.advance_internal(0.5); // beat 1.0
        show.on_midi(&note_on(36), 0.5, Quantise::NextBar);
        let beat = show.beat_now(0.5).expect("plays").expect("a beat");
        assert!(close(beat, 1.0));
        assert_eq!(show.current_scene(), None, "the bar line is beat 4");

        show.advance_internal(1.0); // beat 3.0
        let frame = show.frame_now(1.5).expect("renders").expect("a frame");
        assert!(!frame.xy.is_empty());
        assert_eq!(show.current_scene(), None);
        show.advance_internal(0.5); // beat 4.0, the bar line
        show.frame_now(2.0).expect("renders").expect("a frame");
        assert_eq!(show.current_scene(), Some("intro"));
        assert!(close(show.scene_start_beat().expect("launched"), 4.0));
        assert_eq!(show.scene_generation(), Some(0));

        // At beat 4.5, a `NextBeat` scene waits for beat 5.0.
        show.advance_internal(0.25); // beat 4.5
        show.on_midi(&note_on(39), 1.25, Quantise::NextBar);
        show.frame_now(1.25).expect("renders").expect("a frame");
        assert_eq!(show.current_scene(), Some("intro"), "not yet beat 5");
        assert_eq!(show.scene_generation(), Some(0));

        show.advance_internal(0.25); // beat 5.0
        show.frame_now(1.5).expect("renders").expect("a frame");
        assert_eq!(show.current_scene(), Some("verse"));
        assert!(close(show.scene_start_beat().expect("launched"), 5.0));
        assert_eq!(show.scene_generation(), Some(1));
    }

    /// The MIDI clock variant locks after 24 ticks and launches a `NextBar` scene on the
    /// 96th tick (beat 4.0 at 120 bpm).
    #[test]
    fn show_midi_clock_launches_scene_on_the_bar_line() {
        let project = show_project();
        let mut show = ShowRuntime::new(project, ShowClock::Midi).expect("the show loads");
        assert_eq!(show.clock(), ShowClock::Midi);
        assert!(show.frame_now(0.0).expect("no error").is_none());
        assert!(!show.is_playing(0.0));

        show.on_midi(&MidiMsg::Start, 0.0, Quantise::Now);
        let tick = 60.0 / (120.0 * 24.0);
        for k in 1..=96u32 {
            let now = tick * f64::from(k);
            show.on_midi(&MidiMsg::Clock, now, Quantise::Now);
            if k == 24 {
                show.on_midi(&note_on(36), now, Quantise::NextBar);
            }
            let frame = show.frame_now(now).expect("no error");
            if k < 24 {
                assert!(frame.is_none(), "tick {k}: not locked yet");
            } else {
                assert!(frame.is_some(), "tick {k}: locked");
            }
            if k < 96 {
                assert_eq!(show.current_scene(), None, "tick {k}: before the bar line");
            }
        }
        assert_eq!(show.current_scene(), Some("intro"));
        let start = show.scene_start_beat().expect("launched");
        assert!((start - 4.0).abs() < 1e-6, "launch beat {start}");
    }

    /// The host clock variant follows explicit `(playing, pos_beats, bpm)` reports — no
    /// wall clock — and rejects malformed reports / wrong-clock use.
    #[test]
    fn show_host_clock_follows_host_transport() {
        let project = show_project();
        let mut show = ShowRuntime::new(project.clone(), ShowClock::Host).expect("loads");
        assert_eq!(show.clock(), ShowClock::Host);
        assert!(
            show.frame_now(0.0).expect("no error").is_none(),
            "host not playing: no beat"
        );
        assert!(show.position(0.0).expect("no error").is_none());

        show.on_midi(&note_on(36), 0.0, Quantise::NextBar);
        show.set_host_transport(true, 1.5, 90.0)
            .expect("a valid host report");
        let frame = show.frame_now(0.0).expect("no error").expect("playing");
        assert!(!frame.xy.is_empty());
        assert_eq!(show.current_scene(), None);
        let pos = show.position(0.0).expect("no error").expect("playing");
        assert!(close(pos.beat, 1.5), "beat {}", pos.beat);
        assert!(close(pos.bpm, 90.0), "bpm {}", pos.bpm);

        show.set_host_transport(true, 3.9, 90.0).expect("valid");
        show.frame_now(0.0).expect("no error").expect("playing");
        assert_eq!(show.current_scene(), None, "not on the bar yet");

        show.set_host_transport(true, 4.0, 90.0).expect("valid");
        show.frame_now(0.0).expect("no error").expect("playing");
        assert_eq!(show.current_scene(), Some("intro"));
        assert!(close(show.scene_start_beat().expect("launched"), 4.0));

        show.set_host_transport(false, 4.0, 90.0).expect("valid");
        assert!(show.frame_now(0.0).expect("no error").is_none());

        // Malformed reports and wrong-clock use return Err, not panic.
        assert!(show.set_host_transport(true, f64::NAN, 120.0).is_err());
        assert!(show.set_host_transport(true, 1.0, 0.0).is_err());
        assert!(show.set_host_transport(true, 1.5, f64::INFINITY).is_err());
        let mut internal = ShowRuntime::new(project, ShowClock::Internal).expect("loads");
        assert!(internal.set_host_transport(true, 1.0, 120.0).is_err());
    }

    /// Control events are logged deterministically, unbound inputs are inert, and the
    /// JSONL serialisation is exact and repeatable.
    #[test]
    fn show_control_log_is_deterministic_jsonl() {
        let mut project = show_project();
        project.triggers.push(Trigger::new(
            TriggerOn::Note(60),
            TriggerAction::Param(ParamAction {
                id: "warp.amount".into(),
                value: Some(0.5),
                range: None,
                curve: ParamCurve::Linear,
            }),
        ));

        let run = || -> Result<(String, usize), String> {
            let mut show = ShowRuntime::new(project.clone(), ShowClock::Internal)?;
            show.transport_start(0.0);
            show.on_midi(&note_on(99), 0.0, Quantise::Now); // unbound: not logged
            show.on_midi(&note_on(36), 0.0, Quantise::NextBar);
            show.advance_internal(0.2);
            show.frame_now(0.2)?.ok_or_else(|| "no frame".to_string())?;
            show.on_midi(&note_on(60), 0.2, Quantise::Now);
            show.advance_internal(0.05);
            show.frame_now(0.25)?
                .ok_or_else(|| "no frame".to_string())?;
            let log = show.control_log();
            assert_eq!(log.len(), 2, "one line per accepted event");
            assert_eq!(
                show.param_value("warp.amount"),
                Some(0.5),
                "the param row landed"
            );
            Ok((show.control_log_jsonl()?, show.control_log().len()))
        };

        let (first, first_len) = run().expect("first run");
        let (second, second_len) = run().expect("second run");
        assert_eq!(first, second, "the log is deterministic");
        assert_eq!(first_len, 2);
        assert_eq!(second_len, 2);
        assert!(first.ends_with('\n'));

        let lines: Vec<&str> = first.lines().collect();
        assert_eq!(lines.len(), 2, "{first}");
        let first_value: Value = serde_json::from_str(lines[0]).expect("JSON per line");
        assert_eq!(first_value["source"], "note");
        assert_eq!(first_value["address"], "36");
        assert_eq!(first_value["action"], "scene");
        assert_eq!(first_value["quantise"], "next_bar");
        assert_eq!(first_value["target"], "intro");
        let second_value: Value = serde_json::from_str(lines[1]).expect("JSON per line");
        assert_eq!(second_value["action"], "param");
        assert_eq!(second_value["quantise"], "now");
        assert_eq!(second_value["target"], "warp.amount");
    }

    /// Construction validates the project once (through the session) and reports errors
    /// rather than panicking.
    #[test]
    fn show_runtime_new_propagates_validation_errors() {
        let mut bad = show_project();
        bad.bpm = 0.0;
        let err = ShowRuntime::new(bad, ShowClock::Internal)
            .expect_err("an invalid project cannot become a show");
        assert!(err.contains("bpm"), "{err}");
    }

    // ---- tap modulators --------------------------------------------------------

    fn tap_modulator(target: &str, feature: TapFeature, amount: f64, offset: f64) -> TapModulator {
        TapModulator {
            target: target.to_string(),
            feature,
            amount,
            offset,
        }
    }

    /// A latched tap frame writes `Layer::Track`, `param_value` reads the mapped native
    /// value, a re-latch moves it, and non-finite features are sanitised without panicking.
    #[test]
    fn latch_tap_writes_track_layer_and_param_value_reads_it() {
        use owb_params::Layer;

        let mut show = ShowRuntime::new(show_project(), ShowClock::Internal).expect("loads");
        let modulators = vec![
            // `warp.amount` is -4..=4; full-range Low drive.
            tap_modulator("warp.amount", TapFeature::Low, 1.0, 0.0),
            // `xform.sx` is -8..=8; full-range High drive.
            tap_modulator("xform.sx", TapFeature::High, 1.0, 0.0),
        ];
        show.set_tap_modulators(modulators.clone())
            .expect("valid modulators install");
        assert_eq!(show.tap_modulators(), modulators.as_slice());

        // Low 0.25 -> t=0.25 -> -4 + 0.25*8 = -2; High 0.75 -> t=0.75 -> -8 + 0.75*16 = 4.
        assert_eq!(show.latch_tap(0.9, 0.25, 0.5, 0.75, 0.1).expect("latch"), 2);
        assert_eq!(show.param_value("warp.amount"), Some(-2.0));
        assert_eq!(show.param_value("xform.sx"), Some(4.0));
        assert_eq!(
            show.trigger_engine()
                .params()
                .stored(Layer::Track, "warp.amount"),
            Some(-2.0),
            "the value lands in the Track (modulator) row"
        );
        assert!(
            show.trigger_engine()
                .params()
                .stored(Layer::Trigger, "warp.amount")
                .is_none(),
            "a latch is not a trigger row write"
        );
        assert!(show.control_log().is_empty(), "latching logs nothing");

        // Re-latch: the values change with the new frame.
        assert_eq!(show.latch_tap(0.1, 0.75, 0.5, 0.0, 0.0).expect("latch"), 2);
        assert_eq!(show.param_value("warp.amount"), Some(2.0));
        assert_eq!(show.param_value("xform.sx"), Some(-8.0));
        assert_ne!(show.param_value("warp.amount"), Some(-2.0));

        // Out-of-range features clamp into 0..=1 before mapping.
        show.latch_tap(-3.0, -3.0, 9.0, 2.0, 9.0).expect("latch");
        assert_eq!(
            show.param_value("warp.amount"),
            Some(-4.0),
            "low clamps to 0"
        );
        assert_eq!(show.param_value("xform.sx"), Some(8.0), "high clamps to 1");

        // Non-finite features sanitise to 0.0: no panic, no NaN, bottom of the range.
        show.latch_tap(
            f64::NAN,
            f64::NEG_INFINITY,
            f64::NAN,
            f64::INFINITY,
            f64::NAN,
        )
        .expect("non-finite latches are sanitised, not errors");
        assert_eq!(show.param_value("warp.amount"), Some(-4.0));
        assert_eq!(show.param_value("xform.sx"), Some(-8.0));
        assert!(show
            .trigger_engine()
            .params()
            .stored(Layer::Track, "xform.sx")
            .is_some_and(f64::is_finite));
    }

    /// A rejected list leaves the previously installed modulators untouched, and the
    /// validation helper catches every invalid field.
    #[test]
    fn tap_modulators_are_validated() {
        let mut show = ShowRuntime::new(show_project(), ShowClock::Internal).expect("loads");
        let good = vec![tap_modulator("warp.amount", TapFeature::Low, 1.0, 0.0)];
        show.set_tap_modulators(good.clone())
            .expect("the valid list installs");
        assert_eq!(show.tap_modulators().len(), 1);

        let bad_lists = [
            vec![tap_modulator("nope.id", TapFeature::Low, 1.0, 0.0)],
            vec![tap_modulator("   ", TapFeature::Low, 1.0, 0.0)],
            vec![tap_modulator("", TapFeature::Low, 1.0, 0.0)],
            vec![tap_modulator("warp.amount", TapFeature::Low, f64::NAN, 0.0)],
            vec![tap_modulator(
                "warp.amount",
                TapFeature::Low,
                1.0,
                f64::INFINITY,
            )],
            vec![
                tap_modulator("warp.amount", TapFeature::Low, 1.0, 0.0),
                tap_modulator("nope.id", TapFeature::Flux, 1.0, 0.0),
            ],
        ];
        for bad in bad_lists {
            assert!(
                show.set_tap_modulators(bad.clone()).is_err(),
                "{bad:?} must be refused"
            );
            assert_eq!(
                show.tap_modulators(),
                good.as_slice(),
                "a rejected list leaves the installed modulators untouched"
            );
        }

        // The helper itself: an empty list is valid, and an unknown id is an Err naming it.
        let registry = owb_params::table::registry();
        assert!(tap_mod::validate_tap_modulators(&registry, &[]).is_ok());
        let err = tap_mod::validate_tap_modulators(
            &registry,
            &[tap_modulator("nope.id", TapFeature::Low, 1.0, 0.0)],
        )
        .expect_err("unknown target");
        assert!(err.contains("nope.id"), "{err}");

        // An empty list clears the installed modulators.
        show.set_tap_modulators(Vec::new()).expect("empty is valid");
        assert!(show.tap_modulators().is_empty());
    }

    /// With no modulators `latch_tap` is a no-op returning `Ok(0)` and writes no layer.
    #[test]
    fn latch_with_no_modulators_is_a_noop() {
        use owb_params::Layer;

        let mut show = ShowRuntime::new(show_project(), ShowClock::Internal).expect("loads");
        assert!(show.tap_modulators().is_empty());
        assert_eq!(show.latch_tap(0.5, 0.25, 0.75, 1.0, 0.9).expect("no-op"), 0);
        assert_eq!(
            show.param_value("warp.amount"),
            Some(0.0),
            "the spec default is unchanged"
        );
        assert!(!show
            .trigger_engine()
            .params()
            .is_present(Layer::Track, "warp.amount"));
        assert!(
            show.latch_tap(f64::NAN, f64::NAN, f64::NAN, f64::NAN, f64::NAN)
                .expect("no-op even with non-finite input")
                == 0
        );
        assert!(show.control_log().is_empty());
    }

    /// Two text oscillations `a` (morphing to `b`) and `b`, one timeline cue on `a`, one
    /// scene `s` on `a`, and a note-60 trigger launching `s` immediately.
    fn cross_oscillation_morph_project() -> Project {
        let mut a = osc("a", "A", 0.0);
        a.morph = Some(OscMorph {
            target: OscMorphTarget::Oscillation { name: "b".into() },
            t: 0.3,
            ..OscMorph::default()
        });

        let mut scene = Scene::new("s");
        scene.oscillation = Some("a".into());

        let project = Project {
            name: "scene-morph-test".into(),
            bpm: 120.0,
            meter: [4, 4],
            clock: "internal".into(),
            looping: false,
            settings: ProjectSettings::default(),
            oscillations: vec![a, osc("b", "B", 0.3)],
            scenes: vec![scene],
            cues: vec![Cue::new("a", 8.0, Transition::cut())],
            triggers: vec![
                Trigger::new(TriggerOn::Note(60), TriggerAction::Scene("s".into()))
                    .with_quantise(Quantise::Now),
            ],
            automation: Vec::new(),
        };
        project
            .validate()
            .expect("cross-oscillation morph fixture must be valid");
        project
    }

    fn assert_scene_frame_is_finite(frame: &Frame, expected_n: u32) {
        assert_eq!(frame.n, expected_n, "frame sample count");
        assert!(!frame.xy.is_empty(), "frame has xy samples");
        assert!(
            frame.xy.iter().all(|v| v.is_finite()),
            "every xy sample must be finite (no NaN/inf)"
        );
        assert!(
            frame.xy.iter().any(|v| *v != 0.0),
            "the scene frame is non-zero"
        );
        if let Some(z) = &frame.z {
            assert!(z.iter().all(|v| v.is_finite()), "every z sample is finite");
        }
    }

    /// #115: launching a scene whose oscillation carries a cross-oscillation local-morph
    /// target builds its engine and renders a finite, non-zero frame instead of failing
    /// with "morph target names unknown oscillation".
    #[test]
    fn scene_launch_with_cross_oscillation_morph_target_renders() {
        let project = cross_oscillation_morph_project();
        let mut show =
            ShowRuntime::new(project.clone(), ShowClock::Internal).expect("the show loads");
        show.transport_start(0.0);
        show.on_midi(&note_on(60), 0.0, Quantise::Now);

        let frame = show
            .frame_now(0.0)
            .expect("the scene launch must not error")
            .expect("the scene renders a frame");
        assert_eq!(show.current_scene(), Some("s"), "note 60 launched scene s");
        assert_scene_frame_is_finite(&frame, N as u32);

        // Later local beats of the same launched scene also render finite frames.
        show.advance_internal(0.25);
        let later = show
            .frame_now(0.25)
            .expect("later scene frame must not error")
            .expect("the launched scene keeps rendering");
        assert_scene_frame_is_finite(&later, N as u32);

        // The scene engine alone compiles and renders the same local beat 0.
        let state = SceneState::for_name(&project, "s").expect("the scene resolves");
        let mut engine = build_scene_engine(&project, &state).expect("the scene engine compiles");
        let direct = engine.frame_at(0.0).expect("local beat 0 renders");
        assert_eq!(
            direct, frame,
            "the launched frame is the scene engine's beat 0"
        );
    }

    /// Keeping the siblings must not leak other cues or weaken scene semantics: the
    /// sub-project plays only the scene's single cue, keeps sibling oscillations intact,
    /// and still applies the scene's params, look and motion.
    #[test]
    fn scene_engine_keeps_siblings_only_its_own_cue_and_applies_scene_state() {
        let project = show_project();
        let state = SceneState::for_name(&project, "intro").expect("the scene resolves");
        let mut engine = build_scene_engine(&project, &state).expect("the scene engine compiles");
        let sub = engine.project();

        let names: Vec<&str> = sub
            .oscillations
            .iter()
            .map(|osc| osc.name.as_str())
            .collect();
        assert_eq!(
            names,
            ["a", "b", "c"],
            "the whole oscillation table is kept for morph targets"
        );
        assert_eq!(
            sub.oscillation("b"),
            project.oscillation("b"),
            "a sibling oscillation is unchanged"
        );
        assert_eq!(
            sub.oscillation("c"),
            project.oscillation("c"),
            "a sibling oscillation is unchanged"
        );

        assert!(
            sub.scenes.is_empty(),
            "scenes are cleared in the sub-project"
        );
        assert!(
            sub.triggers.is_empty(),
            "triggers are cleared in the sub-project"
        );
        assert!(!sub.looping);
        assert_eq!(sub.cues.len(), 1, "other project cues must not leak in");
        assert_eq!(sub.cues[0].oscillation, "a");
        assert_eq!(sub.cues[0].scene, None);
        assert_eq!(sub.cues[0].length_beats, SCENE_CUE_BEATS);
        assert_eq!(sub.cues[0].transition, Transition::cut());

        let scened = sub.oscillation("a").expect("the scene's oscillation");
        assert_eq!(scened.look.exposure, 2.0, "the scene look applied");
        assert_eq!(
            scened.motion,
            sway(3.0, 0.20, 0.0),
            "the scene motion applied"
        );
        let xform = scened
            .graph
            .nodes
            .iter()
            .find(|node| node.id == "xform")
            .expect("the transform node");
        assert_eq!(xform.params[0], 0.25, "the scene param xform.tx applied");

        for beat in [0.0, 0.5, 1.75, 4.0] {
            let frame = engine.frame_at(beat).expect("the scene frame renders");
            assert_scene_frame_is_finite(&frame, N as u32);
        }
    }

    /// A morph target that names no oscillation in the project still errors (validation is
    /// not weakened by keeping the sibling oscillations).
    #[test]
    fn scene_with_unknown_morph_target_still_errors() {
        let mut project = cross_oscillation_morph_project();
        project.oscillations[0].morph = Some(OscMorph {
            target: OscMorphTarget::Oscillation {
                name: "ghost".into(),
            },
            t: 0.25,
            ..OscMorph::default()
        });
        let state = SceneState::for_name(&project, "s").expect("the scene resolves");
        let err = build_scene_engine(&project, &state)
            .expect_err("an unknown morph target must still be rejected");
        assert!(err.contains("unknown oscillation"), "{err}");
        assert!(err.contains("ghost"), "{err}");
    }

    /// A scene on an oscillation without a morph target renders exactly what the old
    /// single-oscillation sub-project produced, sample for sample.
    #[test]
    fn scene_without_morph_is_byte_identical_to_single_oscillation_sub_project() {
        let project = show_project();
        let state = SceneState::for_name(&project, "intro").expect("the scene resolves");

        let mut old_osc = state
            .oscillation(&project)
            .expect("the scene's oscillation");
        state.apply_params(&mut old_osc.graph, &owb_graph::Registry::builtin());
        let mut old_sub = project.clone();
        old_sub.oscillations = vec![old_osc];
        old_sub.scenes.clear();
        old_sub.triggers.clear();
        old_sub.cues = vec![Cue::new(
            state.oscillation.clone(),
            SCENE_CUE_BEATS,
            Transition::cut(),
        )];
        old_sub.looping = false;
        let mut old_engine =
            ProjectEngine::new(&old_sub).expect("the old single-oscillation project compiles");

        let mut new_engine =
            build_scene_engine(&project, &state).expect("the scene engine compiles");

        for beat in [0.0, 0.5, 1.75, 4.0] {
            let old = old_engine.frame_at(beat).expect("old frame renders");
            let new = new_engine.frame_at(beat).expect("new frame renders");
            assert_eq!(
                old, new,
                "beat {beat}: unchanged for a scene without a morph"
            );
            assert_scene_frame_is_finite(&new, N as u32);
        }
    }
}
