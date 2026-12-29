//! Live session runtime: one MIDI stream → one beat → one project frame (task
//! `project-session`).
//!
//! [`Session`] is the glue a live set needs. It owns a [`ProjectEngine`], a beat source
//! ([`ClockSource`]) and the playhead, so a host can hand it parsed MIDI messages and draw
//! frames without ever touching a clock:
//!
//! ```text
//! MidiMsg ─┬─ Clock / Start / Continue / Stop ─→ MidiClockFollower ─┐
//! └─ NoteOn / NoteOff / CC ─→ TriggerEngine ─→ Fire ────────┤
//! (scene / param hand-off)     ├─→ beat ─→ Frame
//! OSC ─→ trigger rows, then /owb/session/* verbs ───────────────────┤
//! Audio tap ─→ on_audio ────────────────────────────────────────────┤
//! LocalTransport (internal clock) ───────────────────────────────────┘
//! ```
//!
//! # Triggers: one engine, one path
//!
//! The project's `triggers` table is compiled into a [`TriggerEngine`] when the session is
//! built. `on_midi`, `on_osc` and `on_audio` offer their events to it; a matching row comes
//! back as one [`Fire`] naming the action and the quantise it lands on, and the session
//! queues that action on the *same* rail `next` / `prev` / `goto` / `hold` / `resume` use.
//! A trigger row therefore does exactly what the transport button does — one path, not two
//! — and a `scene` or `param` row lands through the same quantisation machinery. The engine
//! owns the parameter values a `param` row writes (through `owb_params`' trigger layer) and
//! keeps the deterministic control log [`Session::control_log`] returns; scene state itself
//! is handed to an installed `SceneHook` (s2-02/s2-04), so this item leaves the runtime only
//! the one method to implement.
//!
//! Every event that carries no row is inert: an unbound note/CC, a released control and a
//! non-matching OSC address change nothing, exactly as before the engine existed.
//!
//! # A pure function of the event stream
//!
//! No threads, no wall clock, no RNG. Every method takes the caller's monotonic time (or, for
//! the internal clock, the elapsed seconds), and the same `(message, timestamp)` stream always
//! yields the same beat and the same frames. [`Session`] owns no cache that a seek could
//! invalidate: the beat is the whole state.
//!
//! # The playhead, and cue jumps that keep the beat continuous
//!
//! The rendered beat is `raw + offset`, `raw` being the clock's own beat. A `next` / `prev` /
//! `goto` trigger stores the target cue **and** re-anchors the offset so the target cue starts
//! at the instant the trigger applies:
//!
//! ```text
//! offset = cue_start(target) − raw_beat_at_apply      →      effective = cue_start(target)
//! ```
//!
//! There is no separate cue counter to keep in sync and no reset to beat zero: the playhead is
//! an ordinary timeline position, so [`Project::locate`] alone decides which cue is showing and
//! `loop` / hold-at-the-end keep working exactly as they do for a plain beat.
//! [`Session::override_cue`] reports the cue the last jump forced the playhead into.
//!
//! # Quantisation
//!
//! [`Quantise::Now`] applies on the next [`Session::beat_now`] call. [`Quantise::NextBeat`] and
//! [`Quantise::NextBar`] are armed on the first beat the session reports after the trigger —
//! so a trigger that lands while the transport is stopped or unlocked quantises from the beat
//! it eventually lands on — and apply when the beat reaches the next multiple of 1 beat /
//! `meter[0]` beats. A second trigger replaces the pending one: one action waits at a time
//! (the live-desk rule — the newest button wins).
//!
//! # Hold and resume
//!
//! `hold` freezes the **rendered** beat, not the clock: a MIDI clock keeps ticking and an
//! internal transport keeps advancing underneath, while [`Session::beat_now`] repeats the
//! frozen beat and [`Session::frame_now`] repeats the identical frame. `resume` re-anchors the
//! offset so the beat continues from the frozen value — no jump, and the time spent held is
//! not replayed.
//!
//! # Clock sources
//!
//! [`ClockSource::Midi`] follows `owb_control::clock::MidiClockFollower`, which only reports a
//! beat once it is `valid` (24 ticks since `Start`) *and* `playing`; before that every beat
//! query is `None`. [`ClockSource::Internal`] runs an `owb_control::LocalTransport` at the
//! project's `bpm`, advanced by [`Session::advance_internal`] and ignoring clock bytes.
//!
//! `Start` rewinds to beat 0 in both modes (the follower resets; the internal transport is
//! replaced), `Continue` keeps the beat, `Stop` freezes it. `Start` also drops the offset, the
//! cue override, the hold and any pending action — a new song starts from the top.
//!
//! # The OSC control surface
//!
//! [`Session::on_osc`] drives the same verbs from decoded OSC messages on the
//! `/owb/session/…` namespace, reusing the `owb_control::osc` codec — no new message types.
//! It is a thin dispatch layer over the methods above: a message either queues the same
//! action a MIDI note would or moves the host transport / the internal tempo, so the two
//! surfaces cannot drift apart. `/owb/session/scene/<name>` is the scene switch a
//! `scene` trigger row fires, and an unknown scene is rejected with a
//! [`SessionRouteError`] by [`Session::try_on_osc`] (the `bool` form [`Session::on_osc`]
//! reports it as `false`).

use owb_control::clock::{MidiClockFollower, MAX_BPM, MIN_BPM};
use owb_control::midi::MidiMsg;
use owb_control::osc::{
    to_param, to_session, OscArg, OscMessage, ParamRoute, SessionRoute, SessionRouteError,
};
use owb_control::transport::LocalTransport;
use std::collections::BTreeMap;

use owb_core::frame::Frame;
use owb_params::Layer;
use serde::{Deserialize, Serialize};

use crate::engine::ProjectEngine;
use crate::project::{ParamAction, Project, TriggerAction};
use crate::tap_mod::{self, TapModulator};
use crate::trigger::{AudioEvent, ControlEvent, Fire, SceneHook, TriggerEngine};

/// Beats closer than this count as *on* a grid line. Quantising rounds, so a beat that is
/// mathematically on the bar can land a few ULPs either side of it; the guard keeps a
/// `NextBeat` trigger from waiting one more beat for that.
const BEAT_EPS: f64 = 1e-9;

/// Where the beat comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockSource {
    /// The session runs its own `LocalTransport` at the project's tempo.
    Internal,
    /// The session follows an external MIDI clock (24 ppqn) via `MidiClockFollower`.
    Midi,
}

/// When a trigger's action takes effect.
///
/// The wire spelling is `now | next_beat | next_bar` (`docs/live-design.md` §3.2); a
/// `.owb` trigger that omits `quantise` stores `None` and the trigger engine applies the
/// table default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quantise {
    /// On the next beat query.
    Now,
    /// When the beat reaches the next integer beat.
    NextBeat,
    /// When the beat reaches the next bar line (`meter[0]` beats).
    NextBar,
}

impl Quantise {
    /// The wire spelling (`now | next_beat | next_bar`), as a `.owb` file writes it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Now => "now",
            Self::NextBeat => "next_beat",
            Self::NextBar => "next_bar",
        }
    }
}

/// Where the playhead is: the answer to "what is the status line showing?".
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionInfo {
    /// The rendered beat (`raw + offset`, frozen while held).
    pub beat: f64,
    /// Cue covering `beat`.
    pub cue_index: usize,
    /// Beats since that cue's start.
    pub beat_in_cue: f64,
    /// Sum of every cue length in the project.
    pub total_beats: f64,
    /// Tempo of the active clock, in bpm.
    pub bpm: f64,
}

/// A playhead action waiting for its quantisation point.
#[derive(Debug, Clone, PartialEq)]
enum Action {
    Next,
    Prev,
    Goto(usize),
    Hold,
    Resume,
    /// Switch to the named scene (a `scene` trigger row; the scene runtime is s2-02/s2-04).
    Scene(String),
    /// Write a registry parameter (a `param` trigger row). `row` lets a momentary press
    /// that was released before its quantise point be dropped.
    Param {
        row: usize,
        param: ParamAction,
    },
}

impl Action {
    /// A jump needs a running clock to re-anchor the offset to; hold/resume do not need one
    /// for the frozen beat (resume still does, and checks it separately).
    fn needs_clock(&self) -> bool {
        matches!(self, Self::Next | Self::Prev | Self::Goto(_))
    }
}

/// The quantisation point of a pending action.
#[derive(Debug, Clone, Copy, PartialEq)]
enum When {
    /// Fire on the next beat query.
    Now,
    /// Fire when the beat reaches `at`; armed on the first beat the session reports after the
    /// action was queued.
    Grid { quantum: f64, at: Option<f64> },
}

/// One queued action. A new trigger replaces it.
#[derive(Debug, Clone, PartialEq)]
struct Pending {
    action: Action,
    when: When,
}

/// One live session: project engine + beat source + playhead.
///
/// Built by [`Session::new`], which validates the project exactly once (through
/// [`ProjectEngine::new`]); every later operation is a pure function of the event stream.
#[derive(Debug)]
pub struct Session {
    engine: ProjectEngine,
    /// The project's trigger table: matching, parameter values, scene hand-off and log.
    triggers: TriggerEngine,
    source: ClockSource,
    /// Used in [`ClockSource::Midi`] mode.
    follower: MidiClockFollower,
    /// Used in [`ClockSource::Internal`] mode.
    transport: LocalTransport,
    /// `effective beat = raw beat + offset`. Zero until a jump applies.
    offset: f64,
    /// Cue the last jump forced the playhead into (cleared by `Start`).
    override_cue: Option<usize>,
    /// Frozen rendered beat while held.
    held: Option<f64>,
    /// The action waiting for its quantisation point.
    pending: Option<Pending>,
    /// Audio-tap modulators installed from the document (`Project::tap_modulators`) or by a
    /// host through [`Session::set_tap_modulators`]; latched once per tap frame by
    /// [`Session::latch_tap`] into the parameter store's [`Layer::Track`] row.
    tap_modulators: Vec<TapModulator>,
}

impl Session {
    /// Build a session for `project`, feeding it `clock`.
    ///
    /// Fails with the project's own validation error (the engine compiles every oscillation
    /// here, so a project that cannot render never produces a session).
    pub fn new(project: Project, clock: ClockSource) -> Result<Self, String> {
        let transport = LocalTransport::new(project.bpm);
        // The document's tap modulators travel with the project (`Project::tap_modulators`,
        // `docs/live.md` §tap) and are installed here so every live run (CLI `owb project
        // play`, the GUI live session, `owb show`, `owb scope`) drives the same mapping.
        let tap_modulators = project.tap_modulators.clone();
        tap_mod::validate_tap_modulators(&owb_params::table::registry(), &tap_modulators)
            .map_err(|err| format!("session: {err}"))?;
        let engine = ProjectEngine::new(&project)?;
        let triggers = TriggerEngine::new(&project);
        Ok(Self {
            engine,
            triggers,
            source: clock,
            follower: MidiClockFollower::new(),
            transport,
            offset: 0.0,
            override_cue: None,
            held: None,
            pending: None,
            tap_modulators,
        })
    }

    /// The project this session plays.
    pub fn project(&self) -> &Project {
        self.engine.project()
    }

    /// The beat source this session was built with.
    pub fn clock_source(&self) -> ClockSource {
        self.source
    }

    /// `true` while `hold` is in force and the beat is frozen.
    pub fn is_held(&self) -> bool {
        self.held.is_some()
    }

    /// The cue the last `next` / `prev` / `goto` forced the playhead into, if any.
    pub fn override_cue(&self) -> Option<usize> {
        self.override_cue
    }

    /// The scene the trigger engine last switched to, if any.
    ///
    /// This is the *requested* state: resolving a scene into parameter / look / motion
    /// state is the scene runtime's (s2-02), and a `ShowRuntime` (s2-04) drives both.
    pub fn requested_scene(&self) -> Option<&str> {
        self.triggers.requested_scene()
    }

    /// The trigger engine's deterministic control log, in arrival order.
    pub fn control_log(&self) -> &[ControlEvent] {
        self.triggers.log()
    }

    /// The trigger engine: matching state, parameter values and the scene hand-off.
    pub fn trigger_engine(&self) -> &TriggerEngine {
        &self.triggers
    }

    /// Install the handler a `scene` trigger row hands its resolved scene to.
    pub fn set_scene_hook(&mut self, hook: impl SceneHook + Send + 'static) {
        self.triggers.set_scene_hook(hook);
    }

    // ---- modulator (track) layer -------------------------------------------------------

    /// Write `value` into the shared parameter store's modulator slot ([`Layer::Track`])
    /// for the registry id `id` — what a latched tap modulator drives.
    ///
    /// Thin wrapper over [`TriggerEngine::set_track_param`], which refuses an id that is
    /// not in the registry. The raw value is stored unclamped; the resolver clamps at
    /// read time.
    ///
    /// Precedence (verified in `crates/owb-params/src/resolve.rs`; [`Layer`]'s derived
    /// `Ord` is the order and the highest present layer wins):
    /// `Base < Track < Automation < Trigger < Manual`. So a `Layer::Track` write sits
    /// under `Automation`, `Trigger` and `Manual` and above `Base`; a higher layer
    /// shadows it without touching it and a release hands the id back.
    ///
    /// [`Layer::Track`]: owb_params::Layer::Track
    /// [`Layer`]: owb_params::Layer
    ///
    /// # Errors
    ///
    /// `Err` when `id` is not in the registry.
    pub fn set_track_param(&mut self, id: &str, value: f64) -> Result<(), String> {
        self.triggers.set_track_param(id, value)
    }

    /// Release every [`Layer::Track`] write at once (all latched modulator values); the
    /// next lower layer resolves for each id again.
    pub fn clear_track_params(&mut self) {
        self.triggers.clear_track_params();
    }

    /// Write `value` into the shared parameter store's host-automation slot
    /// ([`Layer::Automation`]) for the registry id `id` — the CC / OSC live stream lane.
    ///
    /// Thin wrapper over [`TriggerEngine::set_automation_param`], which refuses an id that
    /// is not in the registry. The raw value is stored unclamped; the resolver clamps and
    /// filters at read time (a non-finite value resolves to the spec default), so an
    /// out-of-range write lands on the nearest bound and never corrupts a lower layer.
    ///
    /// Precedence `Base < Track < Automation < Trigger < Manual`: an OSC write outranks a
    /// latched modulator and is shadowed by a trigger row or a manual edit. The next
    /// [`Session::frame_now`] folds the store into the engine ([`Session::apply_param_store`]),
    /// so the write reaches the rendered frame.
    ///
    /// [`Layer::Automation`]: owb_params::Layer::Automation
    ///
    /// # Errors
    ///
    /// `Err` when `id` is not in the registry.
    pub fn set_automation_param(&mut self, id: &str, value: f64) -> Result<(), String> {
        self.triggers.set_automation_param(id, value)
    }

    /// Release every [`Layer::Automation`] write at once (the CC / OSC live lane; a live
    /// run ended): the next lower layer resolves for each id again.
    ///
    /// [`Layer::Automation`]: owb_params::Layer::Automation
    pub fn clear_automation_params(&mut self) {
        self.triggers.clear_automation_params();
    }

    // ---- tap modulators ----------------------------------------------------------------

    /// Install the tap modulators [`Session::latch_tap`] drives.
    ///
    /// The list is validated against the registry (`tap_mod::validate_tap_modulators`): an
    /// unknown or blank target and a non-finite `amount` / `offset` are rejected and the
    /// previously installed list is left untouched. An empty list is allowed. A session
    /// built from a document starts with that document's `tap_modulators`.
    pub fn set_tap_modulators(&mut self, modulators: Vec<TapModulator>) -> Result<(), String> {
        tap_mod::validate_tap_modulators(self.triggers.params().registry(), &modulators)?;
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
    /// The tap frame cadence is the lock: the caller calls `latch_tap` once per tap frame
    /// (the live runs feed it from the music input, the replay from the WAV); modulated
    /// parameters change only when a new frame is latched, never mid-frame, and the next
    /// [`Session::frame_now`] renders with the new values. No wall clock and no allocation
    /// once the modulator list is set (the borrowed slice is iterated; its target ids are
    /// borrowed, never cloned). A non-finite or out-of-range feature is sanitised
    /// (`!finite -> 0.0`, then clamped to `0..=1`); each modulator resolves its target
    /// `ParamSpec` from the registry and writes
    /// `tap_mod::modulated_value(spec.min, spec.max, offset, amount, feature)` through
    /// [`Session::set_track_param`]. Returns how many values were written; with no
    /// modulators it is a no-op returning `Ok(0)`.
    ///
    /// # Errors
    ///
    /// `Err` when a target is no longer in the registry (cannot happen through
    /// [`Session::set_tap_modulators`]) or a write is refused.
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
        let mut written = 0usize;
        for modulator in &self.tap_modulators {
            let Some(spec) = self.triggers.params().registry().get(&modulator.target) else {
                return Err(format!(
                    "session: tap modulator target {:?} is not in the registry",
                    modulator.target
                ));
            };
            let feature = modulator.feature_of(level, low, mid, high, flux);
            let value = tap_mod::modulated_value(
                spec.min,
                spec.max,
                modulator.offset,
                modulator.amount,
                feature,
            );
            // Disjoint field borrows: `self.triggers` (the store) while the modulator
            // list is read, so a latch stays allocation-free.
            self.triggers.set_track_param(&modulator.target, value)?;
            written += 1;
        }
        Ok(written)
    }

    /// `true` while the transport is running.
    ///
    /// In [`ClockSource::Midi`] mode this follows the follower's `playing` flag, which is
    /// independent of `valid`: a clock that is running but has not locked yet is playing and
    /// still has no beat.
    pub fn is_playing(&self, now_secs: f64) -> bool {
        match self.source {
            ClockSource::Internal => self.transport.is_playing(),
            ClockSource::Midi => self.follower.estimate(now_secs).playing,
        }
    }

    // ---- host transport buttons --------------------------------------------------------

    /// `Start`: rewind to beat 0 and play, dropping the cue override, the hold and any
    /// pending action — a new song from the top.
    pub fn transport_start(&mut self, now_secs: f64) {
        if !now_secs.is_finite() {
            return;
        }
        match self.source {
            ClockSource::Internal => {
                self.transport = LocalTransport::new(self.engine.project().bpm);
                self.reset_timeline();
            }
            ClockSource::Midi => {
                self.follower.on_message(&MidiMsg::Start, now_secs);
                self.reset_timeline();
            }
        }
    }

    /// `Continue`: play on, keeping the beat where it stands.
    pub fn transport_continue(&mut self, now_secs: f64) {
        if !now_secs.is_finite() {
            return;
        }
        match self.source {
            ClockSource::Internal => self.transport.start(),
            ClockSource::Midi => self.follower.on_message(&MidiMsg::Continue, now_secs),
        }
    }

    /// `Stop`: freeze the beat where it stands.
    pub fn transport_stop(&mut self, now_secs: f64) {
        if !now_secs.is_finite() {
            return;
        }
        match self.source {
            ClockSource::Internal => self.transport.stop(),
            ClockSource::Midi => self.follower.on_message(&MidiMsg::Stop, now_secs),
        }
    }

    // ---- the event stream --------------------------------------------------------------

    /// Feed one parsed MIDI message with its arrival time in seconds (the caller's monotonic
    /// clock).
    ///
    /// `Clock` / `Start` / `Continue` / `Stop` drive the transport. Note-on, note-off and
    /// control-change messages are offered to the project's trigger engine (channel is
    /// ignored, as in `owb_control::midi::ControlMap`): a matching row queues its action
    /// with the row's own `quantise`, else the table default ([`crate::trigger::table_default`])
    /// — the transport verbs keep the pre-engine rule and land on `quantise`. A note-off
    /// (or a velocity-0 note-on) and a zero-valued CC are releases: they let a momentary
    /// `param` row go and never queue an action. Unbound notes/CCs, system realtime and a
    /// non-finite timestamp change nothing.
    pub fn on_midi(&mut self, msg: &MidiMsg, at_secs: f64, quantise: Quantise) {
        if !at_secs.is_finite() {
            return;
        }
        match msg {
            MidiMsg::Clock => {
                // An internal session owns its tempo; an external clock is not its business.
                if matches!(self.source, ClockSource::Midi) {
                    self.follower.on_message(msg, at_secs);
                }
            }
            MidiMsg::Start => self.transport_start(at_secs),
            MidiMsg::Continue => self.transport_continue(at_secs),
            MidiMsg::Stop => self.transport_stop(at_secs),
            MidiMsg::NoteOn { note, velocity, .. } => {
                let fire = self.triggers.on_note(*note, *velocity, quantise);
                self.dispatch(fire);
            }
            MidiMsg::NoteOff { note, .. } => {
                let fire = self.triggers.on_note(*note, 0, quantise);
                self.dispatch(fire);
            }
            MidiMsg::ControlChange { cc, value, .. } => {
                let fire = self.triggers.on_cc(*cc, *value, quantise);
                self.dispatch(fire);
            }
            MidiMsg::Other(_) => {}
        }
    }

    /// Internal clock only: advance the transport by `dt_s` seconds. A no-op in
    /// [`ClockSource::Midi`] mode (the ticks move that one) and while the transport is
    /// stopped; a hold does **not** stop the clock, only the rendered beat.
    pub fn advance_internal(&mut self, dt_s: f64) {
        if self.source == ClockSource::Internal {
            self.transport.advance(dt_s);
        }
    }

    // ---- OSC control surface -----------------------------------------------------------

    /// Handle one decoded OSC message at `at_secs`; `quantise` applies to the jump, hold and
    /// resume verbs.
    ///
    /// The project's trigger table claims the address **first**: any row with
    /// `{"on": {"osc": path}}` fires for a message on exactly that path — including a
    /// `/owb/session/…` verb, which lets a document rebind the desk's own buttons — and the
    /// built-in surface below is reached only by an address no row names. The row's first
    /// numeric argument (clamped into `0..=1`) is its source value, which a momentary
    /// `param` row sweeps from.
    ///
    /// The built-in surface is the host transport and the internal tempo, on the `/owb/…`
    /// namespace of `docs/contracts.md` Rev 2 (same namespace as
    /// `owb_control::osc::to_event`, different sub-tree — `/owb/session/…` is a verb, not a
    /// parameter):
    ///
    /// | address | arg | effect |
    /// |---|---|---|
    /// | `/owb/param/<group>/<name>` | value (`f` / `i` / `d`) | [`Session::set_automation_param`]`(id, value)` — the registry route of [`owb_control::osc::to_param`] (slashes in the path are dots in the id, `/owb/param/xform/rz` → `xform.rz`), clamped through the spec; the query form and a malformed route (`ParamError`) are ignored, returning `false` |
    /// | `/owb/session/scene/<name>` | – | [`Session::scene`]`(name, quantise)`: the `scene` trigger action; an unknown scene is rejected with [`SessionRouteError::UnknownScene`] |
    /// | `/owb/session/next` | – | [`Session::next`]`(quantise)` |
    /// | `/owb/session/prev` | – | [`Session::prev`]`(quantise)` |
    /// | `/owb/session/goto` | cue index | [`Session::goto`]`(index, quantise)`; an index outside the project is ignored |
    /// | `/owb/session/hold` | – | [`Session::hold`]`(quantise)` |
    /// | `/owb/session/resume` | – | [`Session::resume`]`(quantise)` |
    /// | `/owb/session/transport` | – or `0` stop / `1` start / `2` continue | [`Session::transport_stop`] / [`Session::transport_start`] / [`Session::transport_continue`] at `at_secs` |
    /// | `/owb/session/tempo` | bpm | the **internal** clock's tempo, clamped to `20..=300`; inert under [`ClockSource::Midi`] |
    ///
    /// The bare `/owb/session/transport` form (a button that sends no argument) is the play
    /// button: `Start`. Codes outside `0..=2` are not verbs and are ignored.
    ///
    /// There is deliberately **no** `/owb/session/quantise` address. The quantise a
    /// built-in verb lands on is the `quantise` argument of every call (a trigger row's own
    /// `quantise` overrides it for that row), so a sticky default would be session state the
    /// MIDI path does not have; a host that wants one keeps it beside the [`Quantise`] it
    /// already passes here.
    ///
    /// # Arguments
    ///
    /// Numbers arrive as OSC `i` or `f`: an `i` is widened, and an `f` is accepted when it is
    /// integer-valued (`2.0` names cue 2, `2.5` names nothing). The first argument is the one
    /// that counts; further arguments are ignored. A string argument, a missing argument, a
    /// non-finite number, a fractional index and a cue index outside the project are all
    /// ignored — `false`, no panic, no queued action — as is a non-finite `at_secs`, which is
    /// malformed for the whole surface.
    ///
    /// # Return value
    ///
    /// `true` when the address was recognised, its argument was well formed and the command
    /// was dispatched (an action queued, or the transport / tempo moved); `false` when
    /// nothing was dispatched. A well-formed press that the current state makes inert —
    /// `resume` with no hold, `next` on the last cue of a non-looping project — still returns
    /// `true`: the desk received the press, exactly as it would from the same MIDI note.
    /// A rejected `/owb/session/scene/…` is `false`; [`Session::try_on_osc`] names the
    /// reason.
    pub fn on_osc(&mut self, msg: &OscMessage, at_secs: f64, quantise: Quantise) -> bool {
        self.try_on_osc(msg, at_secs, quantise).unwrap_or(false)
    }

    /// [`Session::on_osc`], with the rejection reasons surfaced.
    ///
    /// `Ok(true)`/`Ok(false)` mean the same thing as `on_osc`'s `true`/`false`;
    /// `Err(SessionRouteError::MissingSceneName)` for `/owb/session/scene` without a name
    /// and `Err(SessionRouteError::UnknownScene { name })` when the project has no such
    /// scene. A rejected scene queues nothing and changes no state. The dispatch is the
    /// same single path as `on_osc`: a trigger row claims its address first, then
    /// [`to_session`] parses the five `scene`/`next`/`prev`/`hold`/`resume` verbs, then the
    /// remaining built-in verbs run.
    pub fn try_on_osc(
        &mut self,
        msg: &OscMessage,
        at_secs: f64,
        quantise: Quantise,
    ) -> Result<bool, SessionRouteError> {
        if !at_secs.is_finite() {
            return Ok(false);
        }
        // The show's own table claims an address before the built-in desk surface: a row
        // can bind any path, including a `/owb/session/…` verb. Only an address no row
        // names falls through to the verbs below, so a press is dispatched exactly once.
        let value = msg
            .args
            .first()
            .and_then(osc_number)
            .filter(|value| value.is_finite());
        if let Some(fire) = self.triggers.on_osc(&msg.address, value, quantise) {
            self.dispatch(Some(fire));
            return Ok(true);
        }
        // The registry route `/owb/param/<group>/<name>` writes one parameter into the
        // automation lane (the CC / OSC stream layer): `to_param` clamps through the spec
        // (`ParamSpec::resolve`), and the next `frame_now` folds the store into the engine
        // (`apply_param_store`). The query form has no reply path (parity with the session
        // verbs) and a malformed/unknown route is one of the `ParamError` cases: both are
        // ignored — `Ok(false)`, nothing written, never fatal.
        if let Some(route) = to_param(msg) {
            return match route {
                Ok(ParamRoute::Set(param)) => Ok(self
                    .set_automation_param(param.param.id, param.value)
                    .is_ok()),
                Ok(ParamRoute::Query(_)) | Err(_) => Ok(false),
            };
        }
        if let Some(route) = to_session(msg) {
            match route? {
                SessionRoute::Scene(name) => {
                    self.scene(&name, quantise)?;
                    return Ok(true);
                }
                SessionRoute::Next => {
                    self.next(quantise);
                    return Ok(true);
                }
                SessionRoute::Prev => {
                    self.prev(quantise);
                    return Ok(true);
                }
                SessionRoute::Hold => {
                    self.hold(quantise);
                    return Ok(true);
                }
                SessionRoute::Resume => {
                    self.resume(quantise);
                    return Ok(true);
                }
            }
        }
        // The cue budget is read before the dispatch: `goto` needs `&mut self`, so no borrow
        // of the project may outlive the match scrutinee.
        let cues = self.engine.project().cues.len();
        match msg.address.as_str() {
            "/owb/session/goto" => {
                let Some(cue) = osc_cue_index(msg.args.first(), cues) else {
                    return Ok(false);
                };
                self.goto(cue, quantise);
                Ok(true)
            }
            "/owb/session/transport" => Ok(self.osc_transport(msg.args.first(), at_secs)),
            "/owb/session/tempo" => Ok(self.osc_tempo(msg.args.first())),
            _ => Ok(false),
        }
    }

    // ---- audio tap ---------------------------------------------------------------------

    /// Feed one audio-tap reading (S6 wires the live tap; a host or a test supplies it
    /// until then).
    ///
    /// The reading is matched against the project's `audio` rows by `kind` and `band`
    /// (exactly: `band: None` is the full-band reading, not "any band"); an onset fires on
    /// every reading at or above its threshold, a level gates. Returns whether a row fired.
    pub fn on_audio(&mut self, event: AudioEvent, quantise: Quantise) -> bool {
        let fire = self.triggers.on_audio(event, quantise);
        let fired = fire.is_some();
        self.dispatch(fire);
        fired
    }

    // ---- playhead ----------------------------------------------------------------------

    /// The beat to render now, or `None` while the transport is stopped (or, in MIDI mode,
    /// before the clock has locked and started).
    ///
    /// This is also where quantised actions land: a due action is applied on this call, so a
    /// `NextBeat` jump shows its new cue exactly at the grid line and a `Now` action shows on
    /// the next call after the trigger.
    pub fn beat_now(&mut self, now_secs: f64) -> Option<f64> {
        let raw = self.raw_beat(now_secs);
        let beat = match (self.held, raw) {
            // A hold freezes the output even if the clock underneath stops.
            (Some(frozen), _) => frozen,
            (None, Some(raw)) => raw + self.offset,
            (None, None) => return None,
        };
        Some(self.resolve_pending(beat, raw))
    }

    /// The frame for the current beat, or `None` when the transport has none.
    ///
    /// The parameter store's live layers are folded into the engine before the frame is
    /// rendered ([`Session::apply_param_store`]), so a trigger `param` row or a latched tap
    /// modulator (`Layer::Track`) drives the picture — the scanned X/Y signal — not just the
    /// store's readouts.
    pub fn frame_now(&mut self, now_secs: f64) -> Result<Option<Frame>, String> {
        match self.beat_now(now_secs) {
            Some(beat) => {
                self.apply_param_store()?;
                self.engine.frame_at(beat).map(Some)
            }
            None => Ok(None),
        }
    }

    /// Fold every parameter the store holds above its base layer into the engine.
    ///
    /// The store's precedence (`Base < Track < Automation < Trigger < Manual`) is resolved
    /// per id by [`owb_params::ParamStore::resolved`]; the resulting map is handed to
    /// [`ProjectEngine::apply_param_overrides`], which writes each id into the node slot its
    /// registry target names and restores the authored value when an id is released. Ids
    /// with no graph slot (`motion.*`, `look.*`) are ignored by the engine. With nothing
    /// written above the base layer the call is a no-op (no map, no allocation).
    ///
    /// # Errors
    ///
    /// `Err` when a plan refuses a write ([`ProjectEngine::apply_param_overrides`]).
    pub fn apply_param_store(&mut self) -> Result<(), String> {
        let overrides = self.live_param_overrides();
        if overrides.is_empty() && self.engine.param_override_ids() == 0 {
            return Ok(());
        }
        self.engine.apply_param_overrides(&overrides)
    }

    /// Every parameter the store holds above its base layer, resolved through the layer
    /// precedence (`Base < Track < Automation < Trigger < Manual`), keyed by registry id.
    ///
    /// This is the one map a consumer folds into an engine
    /// ([`ProjectEngine::apply_param_overrides`]): [`Session::apply_param_store`] uses it for
    /// the session's own engine and a show's scene engines read it for theirs. Ids with no
    /// non-base write are absent (the graph's authored value is not overridden).
    pub fn live_param_overrides(&self) -> BTreeMap<String, f64> {
        let params = self.triggers.params();
        let mut overrides: BTreeMap<String, f64> = BTreeMap::new();
        for spec in params.registry().specs() {
            if Layer::ALL
                .iter()
                .any(|layer| *layer != Layer::Base && params.is_present(*layer, spec.id))
            {
                overrides.insert(spec.id.to_string(), params.resolved(spec.id));
            }
        }
        overrides
    }

    /// Beat, cue, position in the cue, project length and tempo — the status line's data.
    pub fn position(&mut self, now_secs: f64) -> Option<PositionInfo> {
        let beat = self.beat_now(now_secs)?;
        let project = self.engine.project();
        let pos = project.locate(beat);
        Some(PositionInfo {
            beat,
            cue_index: pos.cue_index,
            beat_in_cue: pos.beat_in_cue,
            total_beats: project.total_beats(),
            bpm: self.bpm(now_secs),
        })
    }

    // ---- trigger buttons ---------------------------------------------------------------

    /// Jump to the following cue's start (`loop` wraps to cue 0; without `loop` the last cue
    /// stays).
    pub fn next(&mut self, quantise: Quantise) {
        self.queue(Action::Next, quantise);
    }

    /// Switch to the scene called `name`, queued at `quantise` on the same rail a `scene`
    /// trigger row and `/owb/session/scene/<name>` use.
    ///
    /// Fails with [`SessionRouteError::UnknownScene`] when the project has no scene called
    /// `name`; nothing is queued then. A validated project only has resolvable scene rows,
    /// so this guard matters for hand-built projects and for the OSC path.
    pub fn scene(&mut self, name: &str, quantise: Quantise) -> Result<(), SessionRouteError> {
        if self.engine.project().scene(name).is_none() {
            return Err(SessionRouteError::UnknownScene {
                name: name.to_string(),
            });
        }
        self.queue(Action::Scene(name.to_string()), quantise);
        Ok(())
    }

    /// Jump to the current cue's start when it is more than one beat in, else to the previous
    /// cue's start (at cue 0: the last cue when `loop`, else the top of the setlist).
    pub fn prev(&mut self, quantise: Quantise) {
        self.queue(Action::Prev, quantise);
    }

    /// Jump to cue `cue`'s start. An index outside the project is ignored (no panic, no
    /// queued action).
    pub fn goto(&mut self, cue: usize, quantise: Quantise) {
        if cue >= self.engine.project().cues.len() {
            return;
        }
        self.queue(Action::Goto(cue), quantise);
    }

    /// Freeze the rendered beat.
    pub fn hold(&mut self, quantise: Quantise) {
        self.queue(Action::Hold, quantise);
    }

    /// Continue from the frozen beat.
    pub fn resume(&mut self, quantise: Quantise) {
        self.queue(Action::Resume, quantise);
    }

    /// Fire trigger row `row` as if its source had fired by hand — the workbench's jack-bay
    /// button, and the same rail a live note/CC/OSC row takes.
    ///
    /// The row's action lands on `quantise` (the run's own, as `next`/`prev` do); the row's
    /// own `quantise` override is not consulted, because a hand fire is a live gesture, not
    /// a mapped one. A `param` row with a momentary mode and no held source writes nothing,
    /// exactly as a released press does — the action is still consumed.
    ///
    /// # Errors
    ///
    /// `Err` when `row` names no row of the project's trigger table; nothing is queued.
    pub fn fire_row(&mut self, row: usize, quantise: Quantise) -> Result<(), String> {
        let count = self.engine.project().triggers.len();
        let Some(trigger) = self.engine.project().triggers.get(row) else {
            return Err(format!(
                "trigger row {row} does not exist ({count} row{})",
                if count == 1 { "" } else { "s" }
            ));
        };
        let fire = Fire {
            row,
            action: trigger.action.clone(),
            quantise,
            source: None,
        };
        self.dispatch(Some(fire));
        Ok(())
    }

    // ---- internals ---------------------------------------------------------------------

    /// The clock's own beat, before the playhead offset.
    fn raw_beat(&self, now_secs: f64) -> Option<f64> {
        let beat = match self.source {
            ClockSource::Internal => {
                if !self.transport.is_playing() {
                    return None;
                }
                self.transport.beat()
            }
            ClockSource::Midi => {
                let estimate = self.follower.estimate(now_secs);
                if !(estimate.valid && estimate.playing) {
                    return None;
                }
                estimate.beat
            }
        };
        beat.is_finite().then_some(beat)
    }

    /// The tempo of the active clock.
    fn bpm(&self, now_secs: f64) -> f64 {
        match self.source {
            ClockSource::Internal => self.transport.tempo(),
            ClockSource::Midi => self.follower.estimate(now_secs).bpm,
        }
    }

    /// Beat in a bar, floored to at least one.
    fn bar_beats(&self) -> f64 {
        f64::from(self.engine.project().meter[0].max(1))
    }

    /// Back to beat 0 with nothing carried over.
    fn reset_timeline(&mut self) {
        self.offset = 0.0;
        self.override_cue = None;
        self.held = None;
        self.pending = None;
        // A new song from the top starts with no trigger still holding a parameter.
        self.triggers.reset();
    }

    /// Queue `action` at `quantise`, replacing any action already waiting.
    fn queue(&mut self, action: Action, quantise: Quantise) {
        let when = match quantise {
            Quantise::Now => When::Now,
            Quantise::NextBeat => When::Grid {
                quantum: 1.0,
                at: None,
            },
            Quantise::NextBar => When::Grid {
                quantum: self.bar_beats(),
                at: None,
            },
        };
        self.pending = Some(Pending { action, when });
    }

    /// Queue the action a trigger row fired (if any) on the ordinary playhead rail.
    ///
    /// A transport verb lands through the very methods the host buttons call; `scene` and
    /// `param` queue through the same pending machinery and are applied by [`Session::apply`]
    /// when they come due.
    fn dispatch(&mut self, fire: Option<Fire>) {
        let Some(fire) = fire else {
            return;
        };
        match fire.action {
            TriggerAction::Next => self.next(fire.quantise),
            TriggerAction::Prev => self.prev(fire.quantise),
            TriggerAction::Goto(target) => {
                // `Project::validate` rejects an unresolvable target, so the `None` arm only
                // guards a session built around a hand-made project.
                if let Some(index) = self.engine.project().resolve_cue(&target) {
                    self.goto(index, fire.quantise);
                }
            }
            TriggerAction::Hold => self.hold(fire.quantise),
            TriggerAction::Resume => self.resume(fire.quantise),
            TriggerAction::Scene(name) => {
                // One path with the OSC `/owb/session/scene/<name>` verb: both queue
                // `Action::Scene` through `Session::scene`. A validated project resolves
                // every row; a hand-built one naming a missing scene is rejected there.
                let _ = self.scene(&name, fire.quantise);
            }
            TriggerAction::Param(param) => self.queue(
                Action::Param {
                    row: fire.row,
                    param,
                },
                fire.quantise,
            ),
        }
    }

    /// `/owb/session/transport`: an integer code picks the verb, and the bare form — a
    /// button that sends no argument — is the play button.
    fn osc_transport(&mut self, arg: Option<&OscArg>, at_secs: f64) -> bool {
        let verb = match arg {
            None => 1,
            Some(arg) => match osc_integer(arg) {
                Some(verb) => verb,
                None => return false,
            },
        };
        match verb {
            0 => self.transport_stop(at_secs),
            1 => self.transport_start(at_secs),
            2 => self.transport_continue(at_secs),
            _ => return false,
        }
        true
    }

    /// `/owb/session/tempo`: set the internal clock's tempo, clamped into the project's own
    /// `20..=300` band. A MIDI session takes its tempo from its clock, so the address is
    /// inert there (and says so with `false`).
    fn osc_tempo(&mut self, arg: Option<&OscArg>) -> bool {
        let Some(bpm) = arg.and_then(osc_number) else {
            return false;
        };
        if !bpm.is_finite() || self.source != ClockSource::Internal {
            return false;
        }
        // Clamped to the shared tempo band (owb_control's), the same one `Project::validate`
        // holds a project's own `bpm` to — a message can never leave the session playing a
        // tempo the `.owb` file could not have declared.
        self.transport.set_tempo(bpm.clamp(MIN_BPM, MAX_BPM));
        true
    }

    /// Apply the pending action if its quantisation point has been reached.
    fn resolve_pending(&mut self, beat: f64, raw: Option<f64>) -> f64 {
        let Some(pending) = self.pending.as_mut() else {
            return beat;
        };
        // Arm lazily: the grid line is computed from the first beat the session reports
        // after the trigger, which is what a trigger delivered against a stopped (or not yet
        // locked) clock needs.
        if let When::Grid { quantum, at } = &mut pending.when {
            if at.is_none() {
                *at = Some(next_grid(beat, *quantum));
            }
        }
        let ready = match &pending.when {
            When::Now => true,
            When::Grid { at, .. } => at.is_some_and(|at| beat + BEAT_EPS >= at),
        };
        if !ready {
            return beat;
        }
        // A jump with no running clock has nothing to anchor to: keep it queued for the beat
        // the transport eventually reports.
        if pending.action.needs_clock() && raw.is_none() {
            return beat;
        }
        let Some(pending) = self.pending.take() else {
            return beat;
        };
        self.apply(pending.action, beat, raw)
    }

    /// Carry out `action` at `beat` (`raw` is the clock beat behind it) and return the beat to
    /// render now.
    fn apply(&mut self, action: Action, beat: f64, raw: Option<f64>) -> f64 {
        match action {
            Action::Hold => {
                self.held = Some(beat);
                beat
            }
            Action::Resume => {
                let Some(frozen) = self.held else {
                    return beat;
                };
                let Some(raw) = raw else {
                    // No clock to continue from: stay frozen rather than inventing a beat.
                    return beat;
                };
                self.held = None;
                self.offset = frozen - raw;
                frozen
            }
            Action::Next | Action::Prev | Action::Goto(_) => {
                let Some(raw) = raw else {
                    return beat;
                };
                let Some(target) = self.jump_target(action, beat) else {
                    return beat;
                };
                let start = self.engine.project().cue_start_beats(target);
                self.offset = start - raw;
                self.override_cue = Some(target);
                if self.held.is_some() {
                    // A jump while held moves the frozen playhead to the new cue; `offset`
                    // already points there so a later resume continues from it.
                    self.held = Some(start);
                }
                start
            }
            Action::Scene(name) => {
                // The engine records the request and hands the resolved scene to the
                // installed hook; the scene runtime itself is s2-02/s2-04.
                self.triggers.apply_scene(&name);
                beat
            }
            Action::Param { row, param } => {
                // A momentary press released before this point writes nothing (the engine
                // checks its hold).
                self.triggers.apply_param(row, &param);
                beat
            }
        }
    }

    /// The cue a jump lands on, or `None` when there is nowhere to go.
    fn jump_target(&self, action: Action, beat: f64) -> Option<usize> {
        let project = self.engine.project();
        let count = project.cues.len();
        if count == 0 {
            return None;
        }
        let pos = project.locate(beat);
        match action {
            Action::Next => {
                if pos.cue_index + 1 < count {
                    Some(pos.cue_index + 1)
                } else if project.looping {
                    Some(0)
                } else {
                    None
                }
            }
            Action::Prev => {
                if pos.beat_in_cue > 1.0 {
                    Some(pos.cue_index)
                } else if pos.cue_index > 0 {
                    Some(pos.cue_index - 1)
                } else if project.looping && count > 1 {
                    Some(count - 1)
                } else {
                    Some(0)
                }
            }
            Action::Goto(index) => (index < count).then_some(index),
            Action::Hold | Action::Resume | Action::Scene(_) | Action::Param { .. } => None,
        }
    }
}

/// The next multiple of `quantum` strictly after `beat`.
///
/// A beat already on a grid line waits for the following one: a `NextBeat` trigger at exactly
/// beat 2 fires at beat 3, which is what "the next beat" means to a player. A non-positive or
/// non-finite quantum (an impossible meter, guarded upstream) leaves the beat alone.
fn next_grid(beat: f64, quantum: f64) -> f64 {
    if !(quantum.is_finite() && quantum > 0.0) || !beat.is_finite() {
        return beat;
    }
    let next = ((beat / quantum).floor() + 1.0) * quantum;
    if next.is_finite() {
        next
    } else {
        beat
    }
}

/// The number a numeric OSC argument carries (`i` widened to `f64`), or `None` for a string.
fn osc_number(arg: &OscArg) -> Option<f64> {
    match arg {
        OscArg::I32(v) => Some(f64::from(*v)),
        OscArg::F32(v) => Some(*v),
        OscArg::Str(_) => None,
    }
}

/// The integer a numeric OSC argument denotes — an `i`, or an `f` that is integer-valued —
/// or `None` when the argument is a string, non-finite, fractional or too large to name
/// anything.
fn osc_integer(arg: &OscArg) -> Option<i64> {
    let value = osc_number(arg)?;
    if !value.is_finite() || value.fract() != 0.0 {
        return None;
    }
    // `i64::MAX as f64` rounds *up* past the last representable `i64`, so this is a
    // half-open bound. The check is what keeps `1e300` from saturating onto a real index.
    if !(i64::MIN as f64..i64::MAX as f64).contains(&value) {
        return None;
    }
    Some(value as i64)
}

/// The cue index a `/owb/session/goto` argument names, or `None` when it names none —
/// absent, a string, fractional, negative or past the last of `cues` cues.
fn osc_cue_index(arg: Option<&OscArg>, cues: usize) -> Option<usize> {
    let index = usize::try_from(osc_integer(arg?)?).ok()?;
    (index < cues).then_some(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osc::Oscillation;
    use crate::project::{
        AudioBand, AudioKind, AudioTrigger, Cue, CueRef, ParamAction, ParamCurve, Scene,
        Transition, Trigger, TriggerOn,
    };
    use crate::tap_mod::TapFeature;
    use owb_control::osc::{decode, encode};
    use owb_graph::{Graph, Node};
    use std::sync::{Arc, Mutex};

    /// 120 bpm, 24 ppqn: 20.8333… ms per tick.
    const TICK_120: f64 = 60.0 / (120.0 * 24.0);

    /// A small fixed frame budget, so the tests spend their time on timing, not scanning.
    const N: f64 = 64.0;

    fn graph(text: &str) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![N]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));
        g
    }

    fn cue(name: &str, length: f64) -> Cue {
        Cue::new(name, length, Transition::cut())
    }

    fn trigger(on: TriggerOn, action: TriggerAction) -> Trigger {
        Trigger::new(on, action)
    }

    /// Cue 0 `a` (4 beats), cue 1 `b` (4 beats), no loop; note 60 → next, 61 → prev,
    /// 62 → goto 1, cc 21 → goto 1, cc 22 → hold, cc 23 → resume.
    fn setlist() -> Project {
        let mut p = Project::new("session-test");
        p.bpm = 120.0;
        p.meter = [4, 4];
        p.oscillations = vec![
            Oscillation::new("a", graph("A")),
            Oscillation::new("b", graph("B")),
        ];
        p.cues = vec![cue("a", 4.0), cue("b", 4.0)];
        p.triggers = vec![
            trigger(TriggerOn::Note(60), TriggerAction::Next),
            trigger(TriggerOn::Note(61), TriggerAction::Prev),
            trigger(TriggerOn::Note(62), TriggerAction::Goto(CueRef::Index(1))),
            trigger(TriggerOn::Cc(21), TriggerAction::Goto(CueRef::Index(1))),
            trigger(TriggerOn::Cc(22), TriggerAction::Hold),
            trigger(TriggerOn::Cc(23), TriggerAction::Resume),
        ];
        p
    }

    /// Long cues (16 beats each), so a bar-quantised jump is visible well before the natural
    /// cue change.
    fn long_setlist() -> Project {
        let mut p = setlist();
        p.cues = vec![cue("a", 16.0), cue("b", 16.0)];
        p
    }

    fn note_on(note: u8) -> MidiMsg {
        MidiMsg::NoteOn {
            channel: 0,
            note,
            velocity: 100,
        }
    }

    fn control(cc: u8, value: u8) -> MidiMsg {
        MidiMsg::ControlChange {
            channel: 9,
            cc,
            value,
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn assert_close(a: f64, b: f64) {
        assert!(close(a, b), "{a} != {b}");
    }

    /// Deterministic uniform noise (small LCG, no RNG dependency).
    struct Rng(u32);

    impl Rng {
        fn new(seed: u32) -> Self {
            Self(seed)
        }

        /// Uniform in `[-amp, amp)`.
        fn sym(&mut self, amp: f64) -> f64 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let unit = f64::from(self.0 >> 8) / f64::from(1u32 << 24);
            (unit * 2.0 - 1.0) * amp
        }
    }

    // ---- clock sources ----------------------------------------------------------------

    #[test]
    fn session_internal_clock_tracks_beats_and_stops() {
        let project = setlist();
        let mut session =
            Session::new(project.clone(), ClockSource::Internal).expect("the setlist loads");
        let mut engine = ProjectEngine::new(&project).expect("the setlist compiles");

        assert_eq!(session.clock_source(), ClockSource::Internal);
        assert_eq!(
            session.beat_now(0.0),
            Some(0.0),
            "an internal clock starts at 0"
        );

        // 120 bpm: 0.5 s is exactly one beat.
        session.advance_internal(0.5);
        assert_eq!(session.beat_now(0.5), Some(1.0));
        let frame = session
            .frame_now(0.5)
            .expect("the beat renders")
            .expect("the transport runs");
        assert_eq!(
            frame,
            engine.frame_at(1.0).expect("beat 1 renders"),
            "frame_now must be the engine at the session's beat"
        );

        let position = session
            .position(0.5)
            .expect("a running clock has a position");
        assert_eq!(position.cue_index, 0);
        assert_eq!(position.beat, 1.0);
        assert_eq!(position.beat_in_cue, 1.0);
        assert_eq!(position.total_beats, 8.0);
        assert_eq!(position.bpm, 120.0);
        assert_eq!(session.override_cue(), None);

        // Stopped: no beat, no frame, no position, and the clock does not advance.
        session.transport_stop(0.5);
        assert!(!session.is_playing(0.5));
        assert_eq!(session.beat_now(0.5), None);
        assert!(session
            .frame_now(0.5)
            .expect("stopped is not an error")
            .is_none());
        assert!(session.position(0.5).is_none());
        session.advance_internal(1.0);
        assert_eq!(session.beat_now(1.5), None);

        // Continue keeps the beat; Start rewinds to the top.
        session.transport_continue(1.5);
        assert_eq!(session.beat_now(1.5), Some(1.0));
        session.advance_internal(0.25);
        assert_eq!(session.beat_now(1.75), Some(1.5));
        session.transport_start(1.75);
        assert_eq!(session.beat_now(1.75), Some(0.0), "Start rewinds to beat 0");
        session.advance_internal(0.125); // a quarter beat
        assert_eq!(session.beat_now(1.875), Some(0.25));
    }

    #[test]
    fn session_midi_clock_tracks_the_tick_train() {
        let mut session = Session::new(setlist(), ClockSource::Midi).expect("the setlist loads");

        // Nothing before Start.
        assert!(session.beat_now(0.0).is_none(), "no clock, no beat");
        assert!(!session.is_playing(0.0));

        session.on_midi(&MidiMsg::Start, 0.0, Quantise::Now);
        assert!(session.is_playing(0.0), "Start plays");
        assert!(
            session.beat_now(0.0).is_none(),
            "a follower that has not locked has no beat"
        );

        let mut rng = Rng::new(0x5EED_1234);
        let mut worst: f64 = 0.0;
        for k in 1..=96u32 {
            // ±2 ms of uniform arrival jitter on a fixed grid: every tick lands near its
            // ideal instant, so the phase error never accumulates.
            let at = TICK_120 * f64::from(k) + rng.sym(0.002);
            session.on_midi(&MidiMsg::Clock, at, Quantise::Now);
            let now = TICK_120 * f64::from(k);
            if k < 24 {
                assert!(
                    session.beat_now(now).is_none(),
                    "tick {k}: the clock must not lock before 24 ticks"
                );
            } else {
                let beat = session.beat_now(now).expect("locked after 24 ticks");
                let expected = f64::from(k) / 24.0;
                worst = worst.max((beat - expected).abs());
            }
        }
        let estimate = session.position(96.0 * TICK_120).expect("locked");
        println!(
            "session midi clock ±2 ms: worst beat error {worst:.5} beats over 96 ticks, \
             bpm {:.4}, beat {:.5} (expected 4.0)",
            estimate.bpm, estimate.beat
        );
        assert!(worst < 0.01, "±2 ms jitter: worst beat error {worst} beats");
        assert!(
            (estimate.bpm - 120.0).abs() / 120.0 < 0.005,
            "±2 ms jitter: bpm {}",
            estimate.bpm
        );

        // Stop freezes; Continue resumes from the same beat.
        let stopped_at = 96.0 * TICK_120 + 0.004;
        session.on_midi(&MidiMsg::Stop, stopped_at, Quantise::Now);
        assert!(!session.is_playing(stopped_at));
        assert!(session.beat_now(stopped_at).is_none());
        assert!(session.frame_now(stopped_at).expect("stopped").is_none());
        let frozen = 96.0 / 24.0;
        session.on_midi(&MidiMsg::Continue, stopped_at + 1.0, Quantise::Now);
        let resumed = session
            .beat_now(stopped_at + 1.0)
            .expect("Continue plays on");
        assert!(
            (resumed - frozen).abs() < 0.01,
            "Continue must keep the beat: {resumed} vs {frozen}"
        );
        // ...and the next tick moves it on.
        session.on_midi(&MidiMsg::Clock, stopped_at + 2.0 * TICK_120, Quantise::Now);
        assert!(
            session
                .beat_now(stopped_at + 2.0 * TICK_120)
                .expect("playing")
                > resumed - 1e-9
        );
    }

    // ---- triggers and quantisation -----------------------------------------------------

    #[test]
    fn session_next_applies_at_the_next_beat() {
        let mut session = Session::new(setlist(), ClockSource::Internal).expect("loads");
        session.advance_internal(0.6); // beat 1.2
        assert_close(session.beat_now(0.6).expect("playing"), 1.2);

        session.on_midi(&note_on(60), 0.6, Quantise::NextBeat);
        session.advance_internal(0.15); // beat 1.5: before the grid line
        assert_eq!(session.position(0.75).expect("playing").cue_index, 0);
        assert_eq!(session.beat_now(0.75), Some(1.5));

        session.advance_internal(0.25); // beat 2.0: the grid line
        assert_close(session.beat_now(1.0).expect("playing"), 4.0);
        assert_eq!(
            session.position(1.0).expect("playing").cue_index,
            1,
            "a NextBeat jump lands on cue 1 at beat 2"
        );
        assert_eq!(session.override_cue(), Some(1));
        assert_eq!(
            session.position(1.0).expect("playing").beat_in_cue,
            0.0,
            "the override cue starts at the trigger's moment"
        );

        // `Now` applies on the very next beat query.
        let mut now = Session::new(setlist(), ClockSource::Internal).expect("loads");
        now.advance_internal(0.6); // beat 1.2
        now.on_midi(&note_on(60), 0.6, Quantise::Now);
        assert_eq!(now.position(0.6).expect("playing").cue_index, 1);
        assert_close(now.beat_now(0.6).expect("playing"), 4.0);

        // The beat stays continuous past the jump: one more second is two more beats.
        now.advance_internal(1.0);
        assert_close(now.beat_now(1.6).expect("playing"), 6.0);
        assert_eq!(now.position(1.6).expect("playing").cue_index, 1);
    }

    #[test]
    fn session_prev_and_goto_jump_to_cue_starts() {
        let mut session = Session::new(setlist(), ClockSource::Internal).expect("loads");

        // goto 1 from the top of cue 0: the playhead becomes cue 1's start beat.
        session.goto(1, Quantise::Now);
        assert_close(session.beat_now(0.0).expect("playing"), 4.0);
        assert_eq!(session.position(0.0).expect("playing").cue_index, 1);

        // Half a beat into cue 1, `prev` goes to the previous cue's start.
        session.advance_internal(0.25); // beat 4.5
        session.on_midi(&note_on(61), 0.25, Quantise::Now);
        assert_close(session.beat_now(0.25).expect("playing"), 0.0);
        assert_eq!(session.position(0.25).expect("playing").cue_index, 0);

        // Two beats into cue 1, `prev` restarts cue 1 instead.
        session.goto(1, Quantise::Now);
        assert_close(session.beat_now(0.25).expect("playing"), 4.0);
        session.advance_internal(1.0); // beat 6.0
        assert_eq!(session.position(1.25).expect("playing").cue_index, 1);
        assert_close(session.position(1.25).expect("playing").beat_in_cue, 2.0);
        session.prev(Quantise::Now);
        assert_close(session.beat_now(1.25).expect("playing"), 4.0);

        // A project that loops wraps `next` off the last cue; without `loop` the last cue
        // stays put.
        let mut looping = long_setlist();
        looping.looping = true;
        let mut session = Session::new(looping, ClockSource::Internal).expect("loads");
        session.goto(1, Quantise::Now);
        assert_close(session.beat_now(0.0).expect("playing"), 16.0);
        session.next(Quantise::Now);
        assert_close(session.beat_now(0.0).expect("playing"), 0.0);
        assert_eq!(session.override_cue(), Some(0));

        let mut last = Session::new(long_setlist(), ClockSource::Internal).expect("loads");
        last.goto(1, Quantise::Now);
        assert_close(last.beat_now(0.0).expect("playing"), 16.0);
        last.next(Quantise::Now);
        assert!(
            close(last.beat_now(0.0).expect("playing"), 16.0),
            "next on the last cue of a non-looping project stays put"
        );
    }

    #[test]
    fn session_next_bar_waits_for_the_bar_line() {
        let mut session = Session::new(long_setlist(), ClockSource::Internal).expect("loads");
        session.advance_internal(0.6); // beat 1.2
        session.next(Quantise::NextBar);

        session.advance_internal(1.35); // beat 3.9, still bar 1
        assert_eq!(session.position(1.95).expect("playing").cue_index, 0);
        assert_close(session.beat_now(1.95).expect("playing"), 3.9);

        session.advance_internal(0.05); // beat 4.0: the bar line
        assert_close(session.beat_now(2.0).expect("playing"), 16.0);
        assert_eq!(session.position(2.0).expect("playing").cue_index, 1);
    }

    #[test]
    fn session_hold_freezes_the_frame_and_resume_continues() {
        let mut session = Session::new(setlist(), ClockSource::Internal).expect("loads");
        session.advance_internal(0.5); // beat 1.0
        let frozen_frame = session.frame_now(0.5).expect("renders").expect("playing");

        session.on_midi(&control(22, 127), 0.5, Quantise::Now);
        assert_close(session.beat_now(0.5).expect("playing"), 1.0);
        assert!(session.is_held());

        // The clock runs on; the rendered beat and the frame do not move.
        session.advance_internal(1.0);
        assert_close(session.beat_now(1.5).expect("held"), 1.0);
        assert_eq!(
            session.frame_now(1.5).expect("renders").expect("held"),
            frozen_frame,
            "hold must freeze the frame"
        );
        let held = session.position(1.5).expect("held");
        assert_close(held.beat, 1.0);
        assert_eq!(held.cue_index, 0, "a hold keeps the playhead where it was");
        assert_close(held.beat_in_cue, 1.0);

        session.on_midi(&control(23, 127), 1.5, Quantise::Now);
        assert_close(session.beat_now(1.5).expect("playing"), 1.0);
        assert!(!session.is_held(), "resume releases the hold");
        session.advance_internal(0.25); // half a beat
        assert!(
            close(session.beat_now(1.75).expect("playing"), 1.5),
            "resume continues from the frozen beat without a jump"
        );
        assert_ne!(
            session.frame_now(1.75).expect("renders").expect("playing"),
            frozen_frame
        );

        // Hold is also reachable from the host buttons, and a jump while held moves the
        // frozen playhead to the new cue.
        session.hold(Quantise::Now);
        assert_close(session.beat_now(1.75).expect("playing"), 1.5);
        assert!(session.is_held());
        session.goto(1, Quantise::Now);
        assert_close(session.beat_now(1.75).expect("held"), 4.0);
        session.resume(Quantise::Now);
        assert_close(session.beat_now(1.75).expect("playing"), 4.0);
    }

    #[test]
    fn session_cc_triggers_and_unbound_messages() {
        let mut session = Session::new(setlist(), ClockSource::Internal).expect("loads");

        // Unbound note, unbound CC, a note-off, a velocity-0 note-on, a released CC and a
        // system realtime byte all change nothing.
        for msg in [
            note_on(63),
            control(99, 127),
            control(21, 0),
            MidiMsg::NoteOff {
                channel: 0,
                note: 60,
                velocity: 0,
            },
            MidiMsg::NoteOn {
                channel: 0,
                note: 60,
                velocity: 0,
            },
            MidiMsg::Other(0xFE),
        ] {
            session.on_midi(&msg, 0.0, Quantise::Now);
        }
        assert_eq!(session.beat_now(0.0), Some(0.0));
        assert_eq!(session.override_cue(), None);

        // `cc 21 -> goto 1` works exactly like the note binding.
        session.on_midi(&control(21, 127), 0.0, Quantise::Now);
        assert_close(session.beat_now(0.0).expect("playing"), 4.0);
        assert_eq!(session.position(0.0).expect("playing").cue_index, 1);
        assert_eq!(session.override_cue(), Some(1));

        // A released CC (value 0) is not a trigger.
        session.on_midi(&control(21, 0), 0.0, Quantise::Now);
        assert_close(session.beat_now(0.0).expect("playing"), 4.0);
    }

    #[test]
    fn session_ignores_out_of_range_goto_and_garbage() {
        let mut session = Session::new(setlist(), ClockSource::Internal).expect("loads");
        session.goto(9, Quantise::Now);
        assert_eq!(
            session.beat_now(0.0),
            Some(0.0),
            "an unknown cue is ignored"
        );
        assert_eq!(session.override_cue(), None);

        // Garbage timestamps and deltas are rejected, never panicked on.
        session.on_midi(&MidiMsg::Clock, f64::NAN, Quantise::Now);
        session.on_midi(&control(21, 127), f64::INFINITY, Quantise::Now);
        session.on_midi(&control(21, 127), f64::NEG_INFINITY, Quantise::Now);
        assert_eq!(session.beat_now(0.0), Some(0.0));
        assert_eq!(session.beat_now(f64::NAN), Some(0.0));
        session.advance_internal(f64::NAN);
        session.advance_internal(f64::INFINITY);
        session.advance_internal(-1.0);
        assert_eq!(session.beat_now(0.0), Some(0.0));

        // A MIDI session ignores messages that arrive before Start.
        let mut midi = Session::new(setlist(), ClockSource::Midi).expect("loads");
        for _ in 0..48 {
            midi.on_midi(&MidiMsg::Clock, 0.010, Quantise::Now);
        }
        midi.on_midi(&note_on(60), 0.5, Quantise::Now);
        assert!(midi.beat_now(1.0).is_none(), "no beat before Start");
        assert!(midi.position(1.0).is_none());
        assert!(midi
            .frame_now(1.0)
            .expect("no beat is not an error")
            .is_none());
        assert_eq!(midi.override_cue(), None, "the trigger had no beat to move");
    }

    #[test]
    fn session_new_validates_the_project() {
        let mut bad = setlist();
        bad.bpm = 400.0;
        let err = Session::new(bad, ClockSource::Internal).expect_err("bpm is out of range");
        assert!(err.contains("bpm"), "{err}");

        let mut no_cues = setlist();
        no_cues.cues.clear();
        let err = Session::new(no_cues, ClockSource::Internal).expect_err("no cues");
        assert!(err.contains("no cues"), "{err}");
    }

    // ---- the trigger engine (s2-03) ----------------------------------------------------

    fn param_set(id: &str, value: f64) -> ParamAction {
        ParamAction {
            id: id.to_string(),
            value: Some(value),
            range: None,
            curve: ParamCurve::Linear,
        }
    }

    fn param_momentary(id: &str, min: f64, max: f64) -> ParamAction {
        ParamAction {
            id: id.to_string(),
            value: None,
            range: Some([min, max]),
            curve: ParamCurve::Linear,
        }
    }

    /// A setlist wired for every action of the engine: note 70 → scene `intro` (table
    /// default `NextBar`), 71 → `warp.amount` set, 72 → `xform.sx` momentary, 73 →
    /// `motion.preset` toggle, cc 25 → scene `wide` (`Now`), an OSC address → scene
    /// `intro` (`Now`), and an audio onset → next (`Now`).
    fn trigger_setlist() -> Project {
        let mut p = setlist();
        p.scenes = vec![Scene::new("intro"), Scene::new("wide")];
        p.triggers = vec![
            trigger(TriggerOn::Note(70), TriggerAction::Scene("intro".into())),
            trigger(
                TriggerOn::Note(71),
                TriggerAction::Param(param_set("warp.amount", 0.5)),
            ),
            trigger(
                TriggerOn::Note(72),
                TriggerAction::Param(param_momentary("xform.sx", 0.0, 8.0)),
            ),
            trigger(
                TriggerOn::Note(73),
                TriggerAction::Param(ParamAction::new("motion.preset")),
            ),
            trigger(TriggerOn::Cc(25), TriggerAction::Scene("wide".into()))
                .with_quantise(Quantise::Now),
            trigger(
                TriggerOn::Osc("/owb/scene/intro".into()),
                TriggerAction::Scene("intro".into()),
            )
            .with_quantise(Quantise::Now),
            trigger(
                TriggerOn::Audio(AudioTrigger {
                    kind: AudioKind::Onset,
                    band: Some(AudioBand::Low),
                    threshold: 0.6,
                }),
                TriggerAction::Next,
            )
            .with_quantise(Quantise::Now),
        ];
        p
    }

    /// A note-on that is definitely a press (velocity 127).
    fn hit(note: u8) -> MidiMsg {
        MidiMsg::NoteOn {
            channel: 0,
            note,
            velocity: 127,
        }
    }

    fn release(note: u8) -> MidiMsg {
        MidiMsg::NoteOff {
            channel: 0,
            note,
            velocity: 0,
        }
    }

    #[test]
    fn session_scene_trigger_lands_on_the_next_bar() {
        let mut session = Session::new(trigger_setlist(), ClockSource::Internal).expect("loads");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        session.set_scene_hook(move |scene: &Scene| {
            sink.lock().expect("lock").push(scene.name.clone())
        });

        session.advance_internal(0.6); // beat 1.2
        session.on_midi(&hit(70), 0.6, Quantise::Now);
        assert_eq!(
            session.requested_scene(),
            None,
            "a scene row without quantise defaults to NextBar"
        );
        assert!(seen.lock().expect("lock").is_empty());

        session.advance_internal(1.35); // beat 3.9, still bar 1
        assert_close(session.beat_now(1.95).expect("playing"), 3.9);
        assert_eq!(session.requested_scene(), None);

        session.advance_internal(0.05); // beat 4.0, the bar line
        assert_close(session.beat_now(2.0).expect("playing"), 4.0);
        assert_eq!(session.requested_scene(), Some("intro"));
        assert_eq!(*seen.lock().expect("lock"), ["intro".to_string()]);
    }

    #[test]
    fn session_param_triggers_set_toggle_and_release() {
        let mut session = Session::new(trigger_setlist(), ClockSource::Internal).expect("loads");
        session.advance_internal(0.5); // beat 1.0

        // A set row lands on the next beat query whatever the desk default is: `param`
        // defaults to Now, not the `--quantise` argument.
        session.on_midi(&hit(71), 0.5, Quantise::NextBar);
        assert_eq!(session.trigger_engine().param_written("warp.amount"), None);
        assert_close(session.beat_now(0.5).expect("playing"), 1.0);
        assert_eq!(
            session.trigger_engine().param_written("warp.amount"),
            Some(0.5)
        );

        // A momentary row sweeps from the source while held and releases on note-off.
        session.on_midi(&hit(72), 0.5, Quantise::Now);
        session.beat_now(0.5);
        assert_eq!(
            session.trigger_engine().param_written("xform.sx"),
            Some(8.0)
        );
        session.on_midi(&release(72), 0.5, Quantise::Now);
        assert_eq!(session.trigger_engine().param_written("xform.sx"), None);
        assert_eq!(
            session.trigger_engine().param_value("xform.sx"),
            Some(1.0),
            "the spec default shows again"
        );

        // A toggle row flips the stepped selector between its end indices.
        for expected in [13.0, 0.0] {
            session.on_midi(&hit(73), 0.5, Quantise::Now);
            session.beat_now(0.5);
            assert_eq!(
                session.trigger_engine().param_value("motion.preset"),
                Some(expected)
            );
        }
    }

    #[test]
    fn session_start_releases_a_held_trigger_param() {
        let mut session = Session::new(trigger_setlist(), ClockSource::Internal).expect("loads");
        session.on_midi(&hit(72), 0.0, Quantise::Now);
        session.beat_now(0.0);
        assert_eq!(
            session.trigger_engine().param_written("xform.sx"),
            Some(8.0)
        );

        session.transport_start(0.0);
        assert_eq!(
            session.trigger_engine().param_written("xform.sx"),
            None,
            "Start starts a new song with no trigger still holding a parameter"
        );
        // The later note-off is a no-op, not a panic.
        session.on_midi(&release(72), 0.0, Quantise::Now);
        assert_eq!(session.trigger_engine().param_written("xform.sx"), None);
    }

    #[test]
    fn session_osc_trigger_rows_claim_their_address() {
        let mut project = trigger_setlist();
        project.triggers.push(
            trigger(
                TriggerOn::Osc("/owb/session/next".into()),
                TriggerAction::Param(param_set("warp.amount", 0.25)),
            )
            .with_quantise(Quantise::Now),
        );
        let mut session = Session::new(project, ClockSource::Internal).expect("loads");

        // A row on a built-in verb wins: the param writes and the playhead does not move.
        assert!(session.on_osc(&osc_plain("/owb/session/next"), 0.0, Quantise::Now));
        assert_eq!(
            session.beat_now(0.0),
            Some(0.0),
            "the row shadowed the built-in next"
        );
        assert_eq!(
            session.trigger_engine().param_written("warp.amount"),
            Some(0.25)
        );

        // An address no row names still reaches the built-in surface.
        assert!(session.on_osc(
            &osc("/owb/session/goto", vec![OscArg::I32(1)]),
            0.0,
            Quantise::Now
        ));
        assert_close(session.beat_now(0.0).expect("playing"), 4.0);
        assert_eq!(session.override_cue(), Some(1));

        // A row's own path switches the scene when its quantise comes due.
        assert!(session.on_osc(&osc_plain("/owb/scene/intro"), 0.0, Quantise::Now));
        assert_eq!(session.requested_scene(), None, "queued, not applied yet");
        session.beat_now(0.0);
        assert_eq!(session.requested_scene(), Some("intro"));
    }

    #[test]
    fn session_audio_trigger_fires_a_transport_action() {
        let mut session = Session::new(trigger_setlist(), ClockSource::Internal).expect("loads");
        let below = AudioEvent {
            kind: AudioKind::Onset,
            band: Some(AudioBand::Low),
            value: 0.4,
        };
        assert!(!session.on_audio(below, Quantise::Now));
        assert_eq!(session.beat_now(0.0), Some(0.0));

        let onset = AudioEvent {
            value: 0.8,
            ..below
        };
        assert!(session.on_audio(onset, Quantise::Now));
        assert_close(session.beat_now(0.0).expect("playing"), 4.0);
        assert_eq!(session.position(0.0).expect("playing").cue_index, 1);
    }

    #[test]
    fn session_trigger_stream_replays_identically() {
        #[derive(Clone, Copy)]
        enum Step {
            Advance(f64),
            Note(u8, u8),
            Cc(u8, u8),
            Off(u8),
            Osc(&'static str),
            Audio(f64),
        }

        /// One scripted performance, delivered as it happens: a "replay" is the same
        /// stream handed to a fresh session, and every read-out must match.
        const SCRIPT: [Step; 16] = [
            Step::Advance(0.25),
            Step::Note(70, 127),
            Step::Advance(0.25),
            Step::Advance(1.5), // the scene lands on the bar line at beat 4
            Step::Note(71, 100),
            Step::Advance(0.25),
            Step::Cc(25, 127),
            Step::Off(71),
            Step::Osc("/owb/scene/intro"),
            Step::Advance(0.25),
            Step::Audio(0.9),
            Step::Note(72, 127),
            Step::Advance(0.25),
            Step::Off(72),
            Step::Note(73, 100),
            Step::Advance(0.25),
        ];

        type Transcript = (
            Vec<Option<f64>>,
            Vec<Option<PositionInfo>>,
            Vec<Option<Frame>>,
            Vec<Option<f64>>,
            Vec<Option<String>>,
            String,
        );

        fn play(script: &[Step]) -> Transcript {
            let mut session =
                Session::new(trigger_setlist(), ClockSource::Internal).expect("loads");
            let mut beats = Vec::new();
            let mut positions = Vec::new();
            let mut frames = Vec::new();
            let mut params = Vec::new();
            let mut scenes = Vec::new();
            let mut at = 0.0;
            for step in script {
                match *step {
                    Step::Advance(dt) => session.advance_internal(dt),
                    Step::Note(note, velocity) => session.on_midi(
                        &MidiMsg::NoteOn {
                            channel: 0,
                            note,
                            velocity,
                        },
                        at,
                        Quantise::Now,
                    ),
                    Step::Cc(cc, value) => session.on_midi(&control(cc, value), at, Quantise::Now),
                    Step::Off(note) => session.on_midi(&release(note), at, Quantise::Now),
                    Step::Osc(address) => {
                        let _ = session.on_osc(&osc_plain(address), at, Quantise::Now);
                    }
                    Step::Audio(value) => {
                        let _ = session.on_audio(
                            AudioEvent {
                                kind: AudioKind::Onset,
                                band: Some(AudioBand::Low),
                                value,
                            },
                            Quantise::Now,
                        );
                    }
                }
                at += 0.001; // the arrival time is part of the stream
                beats.push(session.beat_now(at));
                positions.push(session.position(at));
                frames.push(session.frame_now(at).expect("a beat renders"));
                params.push(session.trigger_engine().param_value("warp.amount"));
                scenes.push(session.requested_scene().map(str::to_string));
            }
            let log = session
                .control_log()
                .iter()
                .map(|event| serde_json::to_string(event).expect("a log line serialises"))
                .collect::<Vec<_>>()
                .join("\n");
            (beats, positions, frames, params, scenes, log)
        }

        let live = play(&SCRIPT);
        let replay = play(&SCRIPT);
        assert_eq!(live, replay, "the same stream must replay identically");
        assert!(live.5.contains(r#""action":"scene""#), "{}", live.5);
        assert!(live.5.contains(r#""released":true"#), "{}", live.5);
        assert!(live.4.iter().any(|scene| scene.as_deref() == Some("intro")));
    }

    // ---- OSC control surface ----------------------------------------------------------

    /// A message as a desk would send it: encoded to OSC 1.0 bytes and decoded back.
    fn osc(address: &str, args: Vec<OscArg>) -> OscMessage {
        let msg = OscMessage {
            address: address.to_string(),
            args,
        };
        decode(&encode(&msg)).expect("the codec round-trips its own encoding")
    }

    fn osc_plain(address: &str) -> OscMessage {
        osc(address, Vec::new())
    }

    /// Advance both clocks by the same `dt`.
    fn tick(a: &mut Session, b: &mut Session, dt: f64) {
        a.advance_internal(dt);
        b.advance_internal(dt);
    }

    /// Everything a host draws must be identical from both sessions.
    fn same(a: &mut Session, b: &mut Session, at_secs: f64) {
        assert_eq!(
            a.position(at_secs),
            b.position(at_secs),
            "position at {at_secs} s"
        );
        assert_eq!(
            a.frame_now(at_secs).expect("a beat renders"),
            b.frame_now(at_secs).expect("a beat renders"),
            "frame at {at_secs} s"
        );
        assert_eq!(
            a.beat_now(at_secs),
            b.beat_now(at_secs),
            "beat at {at_secs} s"
        );
        assert_eq!(a.override_cue(), b.override_cue(), "override cue");
        assert_eq!(a.is_held(), b.is_held(), "hold state");
        assert_eq!(
            a.is_playing(at_secs),
            b.is_playing(at_secs),
            "transport at {at_secs} s"
        );
    }

    #[test]
    fn session_osc_verbs_match_the_direct_methods() {
        // One session driven by OSC, one by the methods the MIDI triggers call: the same
        // elapsed time, the same presses, and every read-out compared step by step. Long
        // cues, so the bar line is not also a cue boundary.
        let mut via_osc = Session::new(long_setlist(), ClockSource::Internal).expect("loads");
        let mut direct = Session::new(long_setlist(), ClockSource::Internal).expect("loads");

        // /owb/session/next, bar-quantised: nothing moves before the bar line.
        tick(&mut via_osc, &mut direct, 0.6); // beat 1.2
        assert!(via_osc.on_osc(&osc_plain("/owb/session/next"), 0.6, Quantise::NextBar));
        direct.next(Quantise::NextBar);
        same(&mut via_osc, &mut direct, 0.6);
        assert_eq!(via_osc.position(0.6).expect("playing").cue_index, 0);
        tick(&mut via_osc, &mut direct, 1.35); // beat 3.9
        same(&mut via_osc, &mut direct, 1.95);
        assert_eq!(via_osc.position(1.95).expect("playing").cue_index, 0);
        tick(&mut via_osc, &mut direct, 0.05); // beat 4.0: the bar line
        same(&mut via_osc, &mut direct, 2.0);
        assert_eq!(via_osc.override_cue(), Some(1), "next landed on cue 1");
        assert_eq!(via_osc.position(2.0).expect("playing").cue_index, 1);

        // /owb/session/prev, immediate: two beats into cue 1 it restarts cue 1.
        tick(&mut via_osc, &mut direct, 1.0); // beat 18.0
        assert!(via_osc.on_osc(&osc_plain("/owb/session/prev"), 3.0, Quantise::Now));
        direct.prev(Quantise::Now);
        same(&mut via_osc, &mut direct, 3.0);
        assert_close(via_osc.beat_now(3.0).expect("playing"), 16.0);

        // /owb/session/goto with the index as an integer-valued float, on the next beat.
        assert!(via_osc.on_osc(
            &osc("/owb/session/goto", vec![OscArg::F32(0.0)]),
            4.0,
            Quantise::NextBeat
        ));
        direct.goto(0, Quantise::NextBeat);
        same(&mut via_osc, &mut direct, 4.0);
        tick(&mut via_osc, &mut direct, 0.5); // beat 5.0: the next beat line
        same(&mut via_osc, &mut direct, 4.5);
        assert_close(via_osc.beat_now(4.5).expect("playing"), 0.0);
        assert_eq!(via_osc.position(4.5).expect("playing").cue_index, 0);

        // /owb/session/hold freezes the rendered beat while the clock runs on.
        assert!(via_osc.on_osc(&osc_plain("/owb/session/hold"), 4.5, Quantise::Now));
        direct.hold(Quantise::Now);
        same(&mut via_osc, &mut direct, 4.5);
        assert!(via_osc.is_held());
        tick(&mut via_osc, &mut direct, 1.0); // two beats of clock
        same(&mut via_osc, &mut direct, 5.5);
        assert_close(via_osc.beat_now(5.5).expect("held"), 0.0);

        // /owb/session/resume continues from the frozen beat.
        assert!(via_osc.on_osc(&osc_plain("/owb/session/resume"), 5.5, Quantise::Now));
        direct.resume(Quantise::Now);
        same(&mut via_osc, &mut direct, 5.5);
        assert!(!via_osc.is_held());
        tick(&mut via_osc, &mut direct, 0.25);
        same(&mut via_osc, &mut direct, 5.75);
        assert_close(via_osc.beat_now(5.75).expect("playing"), 0.5);

        // /owb/session/transport: 0 stop, 2 continue, 1 start, bare = start.
        assert!(via_osc.on_osc(
            &osc("/owb/session/transport", vec![OscArg::I32(0)]),
            5.75,
            Quantise::Now
        ));
        direct.transport_stop(5.75);
        same(&mut via_osc, &mut direct, 5.75);
        assert_eq!(via_osc.beat_now(5.75), None, "Stop freezes the transport");

        assert!(via_osc.on_osc(
            &osc("/owb/session/transport", vec![OscArg::I32(2)]),
            6.0,
            Quantise::Now
        ));
        direct.transport_continue(6.0);
        same(&mut via_osc, &mut direct, 6.0);
        assert_close(via_osc.beat_now(6.0).expect("playing"), 0.5);

        assert!(via_osc.on_osc(
            &osc("/owb/session/transport", vec![OscArg::I32(1)]),
            6.0,
            Quantise::Now
        ));
        direct.transport_start(6.0);
        same(&mut via_osc, &mut direct, 6.0);
        assert_close(via_osc.beat_now(6.0).expect("playing"), 0.0);
        assert_eq!(via_osc.override_cue(), None, "Start drops the cue override");

        assert!(via_osc.on_osc(&osc_plain("/owb/session/transport"), 6.0, Quantise::Now));
        direct.transport_start(6.0);
        same(&mut via_osc, &mut direct, 6.0);
    }

    #[test]
    fn session_osc_goto_accepts_integers_and_ignores_the_rest() {
        let mut session = Session::new(long_setlist(), ClockSource::Internal).expect("loads");

        // An f32 that is exactly one names cue 1 (16 beats in).
        assert!(session.on_osc(
            &osc("/owb/session/goto", vec![OscArg::F32(1.0)]),
            0.0,
            Quantise::Now
        ));
        assert_close(session.beat_now(0.0).expect("playing"), 16.0);
        assert_eq!(session.override_cue(), Some(1));

        // An i32 does too.
        assert!(session.on_osc(
            &osc("/owb/session/goto", vec![OscArg::I32(0)]),
            0.0,
            Quantise::Now
        ));
        assert_close(session.beat_now(0.0).expect("playing"), 0.0);
        assert_eq!(session.override_cue(), Some(0));

        // Fractional, negative, past the last cue, huge, non-finite, a string and a missing
        // argument are all ignored: `false`, no state change, no panic.
        for args in [
            vec![OscArg::F32(1.5)],
            vec![OscArg::I32(-1)],
            vec![OscArg::I32(2)],
            vec![OscArg::I32(i32::MAX)],
            vec![OscArg::F32(1e20)],
            vec![OscArg::F32(1e300)],
            vec![OscArg::F32(f64::NAN)],
            vec![OscArg::Str("1".to_string())],
            Vec::new(),
        ] {
            assert!(
                !session.on_osc(&osc("/owb/session/goto", args.clone()), 0.0, Quantise::Now),
                "{args:?}"
            );
            assert_close(session.beat_now(0.0).expect("playing"), 0.0);
            assert_eq!(session.override_cue(), Some(0), "{args:?}");
        }

        // Further arguments are ignored; the first one is the index.
        assert!(session.on_osc(
            &osc(
                "/owb/session/goto",
                vec![OscArg::I32(1), OscArg::Str("ignored".to_string())]
            ),
            0.0,
            Quantise::Now
        ));
        assert_close(session.beat_now(0.0).expect("playing"), 16.0);
    }

    #[test]
    fn session_osc_unknown_addresses_leave_the_beat_alone() {
        let mut session = Session::new(setlist(), ClockSource::Internal).expect("loads");
        session.advance_internal(0.6); // beat 1.2
        let before = session.position(0.6).expect("playing");

        for address in [
            "/owb/session",
            "/owb/session/",
            "/owb/session/next/",
            "/owb/session/nextt",
            "/owb/session/quantise",
            "/owb/transport",
            "/owb/scene/wide",
            "/OWB/session/next",
        ] {
            assert!(
                !session.on_osc(&osc_plain(address), 0.6, Quantise::Now),
                "{address}"
            );
        }
        assert_eq!(
            session.position(0.6),
            Some(before),
            "nothing moved the beat"
        );
        assert_eq!(session.override_cue(), None);

        // Every supported address survives the wire: encode → decode → dispatch.
        for (address, args) in [
            ("/owb/session/next", Vec::new()),
            ("/owb/session/prev", Vec::new()),
            ("/owb/session/goto", vec![OscArg::I32(1)]),
            ("/owb/session/hold", Vec::new()),
            ("/owb/session/resume", Vec::new()),
            ("/owb/session/transport", vec![OscArg::I32(2)]),
            ("/owb/session/tempo", vec![OscArg::F32(90.0)]),
        ] {
            let bytes = encode(&OscMessage {
                address: address.to_string(),
                args: args.clone(),
            });
            let decoded = decode(&bytes).expect("a well-formed message decodes");
            assert!(session.on_osc(&decoded, 0.6, Quantise::Now), "{address}");
        }
    }

    #[test]
    fn session_osc_tempo_sets_the_internal_clock_and_clamps() {
        let mut session = Session::new(setlist(), ClockSource::Internal).expect("loads");
        assert_eq!(session.position(0.0).expect("playing").bpm, 120.0);

        assert!(session.on_osc(
            &osc("/owb/session/tempo", vec![OscArg::F32(174.0)]),
            0.0,
            Quantise::Now
        ));
        assert_eq!(session.position(0.0).expect("playing").bpm, 174.0);
        // The change keeps the beat and adopts the new rate: 1 s at 174 bpm is 2.9 beats.
        session.advance_internal(1.0);
        assert_close(session.beat_now(1.0).expect("playing"), 2.9);

        for (arg, want) in [
            (OscArg::I32(90), 90.0),
            (OscArg::F32(1000.0), 300.0),
            (OscArg::F32(5.0), 20.0),
            (OscArg::F32(0.0), 20.0),
        ] {
            assert!(
                session.on_osc(
                    &osc("/owb/session/tempo", vec![arg.clone()]),
                    1.0,
                    Quantise::Now
                ),
                "{arg:?}"
            );
            assert_eq!(session.position(1.0).expect("playing").bpm, want, "{arg:?}");
        }

        // Garbage is ignored: no change, no panic.
        for arg in [
            OscArg::F32(f64::NAN),
            OscArg::F32(f64::INFINITY),
            OscArg::Str("90".to_string()),
        ] {
            assert!(
                !session.on_osc(
                    &osc("/owb/session/tempo", vec![arg.clone()]),
                    1.0,
                    Quantise::Now
                ),
                "{arg:?}"
            );
            assert_eq!(session.position(1.0).expect("playing").bpm, 20.0, "{arg:?}");
        }
        assert!(!session.on_osc(&osc_plain("/owb/session/tempo"), 1.0, Quantise::Now));

        // A MIDI session takes its tempo from its clock, so the address is inert there.
        let mut midi = Session::new(setlist(), ClockSource::Midi).expect("loads");
        midi.on_midi(&MidiMsg::Start, 0.0, Quantise::Now);
        for k in 1..=96u32 {
            midi.on_midi(&MidiMsg::Clock, TICK_120 * f64::from(k), Quantise::Now);
        }
        let at = 96.0 * TICK_120;
        let before = midi.position(at).expect("a locked clock reports");
        assert!(
            (before.bpm - 120.0).abs() / 120.0 < 0.005,
            "the follower's bpm is {}",
            before.bpm
        );
        assert!(
            !midi.on_osc(
                &osc("/owb/session/tempo", vec![OscArg::F32(90.0)]),
                at,
                Quantise::Now
            ),
            "a MIDI session follows its clock"
        );
        assert_eq!(
            midi.position(at),
            Some(before),
            "the tempo address changed a MIDI session"
        );
    }

    #[test]
    fn session_osc_transport_codes_drive_the_host_buttons() {
        let mut session = Session::new(setlist(), ClockSource::Internal).expect("loads");
        session.advance_internal(0.75); // beat 1.5

        assert!(session.on_osc(
            &osc("/owb/session/transport", vec![OscArg::I32(0)]),
            0.75,
            Quantise::Now
        ));
        assert!(!session.is_playing(0.75));
        assert_eq!(session.beat_now(0.75), None);

        assert!(session.on_osc(
            &osc("/owb/session/transport", vec![OscArg::I32(2)]),
            1.0,
            Quantise::Now
        ));
        assert!(session.is_playing(1.0));
        assert_close(session.beat_now(1.0).expect("playing"), 1.5);

        // A float code is an integer-valued code; Start rewinds to beat 0.
        assert!(session.on_osc(
            &osc("/owb/session/transport", vec![OscArg::F32(1.0)]),
            1.0,
            Quantise::Now
        ));
        assert_close(session.beat_now(1.0).expect("playing"), 0.0);

        // Codes outside 0..=2, a fractional code and a string are not transport verbs.
        for arg in [
            OscArg::I32(3),
            OscArg::I32(-1),
            OscArg::F32(1.5),
            OscArg::F32(f64::NAN),
            OscArg::Str("start".to_string()),
        ] {
            assert!(
                !session.on_osc(
                    &osc("/owb/session/transport", vec![arg.clone()]),
                    1.0,
                    Quantise::Now
                ),
                "{arg:?}"
            );
        }
        assert_close(session.beat_now(1.0).expect("playing"), 0.0);
        assert!(session.is_playing(1.0));

        // MIDI: the same codes reach the follower.
        let mut midi = Session::new(setlist(), ClockSource::Midi).expect("loads");
        assert!(midi.on_osc(
            &osc("/owb/session/transport", vec![OscArg::I32(1)]),
            0.0,
            Quantise::Now
        ));
        assert!(midi.is_playing(0.0), "Start plays");
        for k in 1..=24u32 {
            midi.on_midi(&MidiMsg::Clock, TICK_120 * f64::from(k), Quantise::Now);
        }
        assert!(
            midi.beat_now(24.0 * TICK_120).is_some(),
            "locked at 24 ticks"
        );

        assert!(midi.on_osc(
            &osc("/owb/session/transport", vec![OscArg::I32(0)]),
            24.0 * TICK_120,
            Quantise::Now
        ));
        assert!(!midi.is_playing(24.0 * TICK_120));
        assert!(midi.beat_now(24.0 * TICK_120).is_none());

        assert!(midi.on_osc(
            &osc("/owb/session/transport", vec![OscArg::I32(2)]),
            2.0,
            Quantise::Now
        ));
        assert!(midi.is_playing(2.0));
        assert!(midi.beat_now(2.0).is_some(), "Continue keeps the beat");
    }

    /// Collect the scene names a session's scene hook receives.
    fn scene_hook(session: &mut Session) -> Arc<Mutex<Vec<String>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        session.set_scene_hook(move |scene: &Scene| {
            sink.lock().expect("lock").push(scene.name.clone())
        });
        seen
    }

    #[test]
    fn session_osc_scene_path_matches_the_midi_scene_trigger() {
        // One session driven by `/owb/session/scene/<name>`, one by the MIDI rows a show
        // binds to the same scenes: note 70 → scene `intro` (table default NextBar), cc 25
        // → scene `wide` (`Now`).
        let mut via_osc = Session::new(trigger_setlist(), ClockSource::Internal).expect("loads");
        let mut via_midi = Session::new(trigger_setlist(), ClockSource::Internal).expect("loads");
        let osc_seen = scene_hook(&mut via_osc);
        let midi_seen = scene_hook(&mut via_midi);

        tick(&mut via_osc, &mut via_midi, 0.6); // beat 1.2
        assert_eq!(
            via_osc.try_on_osc(
                &osc_plain("/owb/session/scene/intro"),
                0.6,
                Quantise::NextBar
            ),
            Ok(true)
        );
        via_midi.on_midi(&hit(70), 0.6, Quantise::Now);
        same(&mut via_osc, &mut via_midi, 0.6);
        assert_eq!(via_osc.requested_scene(), None, "queued, not landed");
        assert_eq!(via_midi.requested_scene(), None);
        assert!(osc_seen.lock().expect("lock").is_empty());

        tick(&mut via_osc, &mut via_midi, 1.35); // beat 3.9, before the bar line
        same(&mut via_osc, &mut via_midi, 1.95);
        assert_eq!(via_osc.requested_scene(), None);
        assert_eq!(via_midi.requested_scene(), None);

        tick(&mut via_osc, &mut via_midi, 0.05); // beat 4.0: the bar line
        same(&mut via_osc, &mut via_midi, 2.0);
        assert_eq!(via_osc.requested_scene(), Some("intro"));
        assert_eq!(via_midi.requested_scene(), Some("intro"));
        assert_eq!(*osc_seen.lock().expect("lock"), ["intro".to_string()]);
        assert_eq!(*midi_seen.lock().expect("lock"), ["intro".to_string()]);

        // `Now`: the scene lands on the next beat query, through the same pending rail.
        assert_eq!(
            via_osc.try_on_osc(&osc_plain("/owb/session/scene/wide"), 2.0, Quantise::Now),
            Ok(true)
        );
        via_midi.on_midi(&control(25, 127), 2.0, Quantise::Now);
        same(&mut via_osc, &mut via_midi, 2.0);
        assert_eq!(via_osc.requested_scene(), Some("wide"));
        assert_eq!(via_midi.requested_scene(), Some("wide"));
        assert_eq!(
            *osc_seen.lock().expect("lock"),
            ["intro".to_string(), "wide".to_string()]
        );
        assert_eq!(
            *midi_seen.lock().expect("lock"),
            ["intro".to_string(), "wide".to_string()]
        );

        // The direct method is the same action, and a single call queues the scene once.
        let mut direct = Session::new(trigger_setlist(), ClockSource::Internal).expect("loads");
        let direct_seen = scene_hook(&mut direct);
        assert_eq!(direct.scene("intro", Quantise::Now), Ok(()));
        direct.beat_now(0.0);
        assert_eq!(direct.requested_scene(), Some("intro"));
        assert_eq!(*direct_seen.lock().expect("lock"), ["intro".to_string()]);
    }

    #[test]
    fn session_osc_scene_path_rejects_unknown_and_missing_names() {
        let mut session = Session::new(trigger_setlist(), ClockSource::Internal).expect("loads");
        let seen = scene_hook(&mut session);

        let cases = [
            (
                "/owb/session/scene/ghost",
                SessionRouteError::UnknownScene {
                    name: "ghost".to_string(),
                },
            ),
            ("/owb/session/scene", SessionRouteError::MissingSceneName),
            ("/owb/session/scene/", SessionRouteError::MissingSceneName),
        ];
        for (address, want) in &cases {
            assert_eq!(
                session.try_on_osc(&osc_plain(address), 0.0, Quantise::Now),
                Err(want.clone()),
                "{address}"
            );
            assert!(
                !session.on_osc(&osc_plain(address), 0.0, Quantise::Now),
                "{address}: the bool form reports the rejection as false"
            );
            // Also at a quantised grid point: nothing may be left armed.
            assert!(
                !session.on_osc(&osc_plain(address), 0.0, Quantise::NextBar),
                "{address}"
            );
        }
        assert_eq!(
            session.scene("ghost", Quantise::Now),
            Err(SessionRouteError::UnknownScene {
                name: "ghost".to_string()
            })
        );
        assert_eq!(
            SessionRouteError::UnknownScene {
                name: "ghost".to_string()
            }
            .to_string(),
            "unknown scene \"ghost\""
        );

        // No scene switch was queued, requested or handed to the hook, and the beat is
        // untouched.
        session.advance_internal(1.0); // beat 2.0
        assert_close(session.beat_now(1.0).expect("playing"), 2.0);
        assert_eq!(session.requested_scene(), None);
        assert!(seen.lock().expect("lock").is_empty());
        assert_eq!(session.override_cue(), None);
    }

    #[test]
    fn session_osc_each_jump_path_matches_its_midi_counterpart() {
        // long_setlist binds note 60 → next, note 61 → prev, cc 22 → hold, cc 23 → resume;
        // every `/owb/session/…` verb must take the very same action at the same moment.
        let mut via_osc = Session::new(long_setlist(), ClockSource::Internal).expect("loads");
        let mut via_midi = Session::new(long_setlist(), ClockSource::Internal).expect("loads");

        // next, bar-quantised.
        tick(&mut via_osc, &mut via_midi, 0.6); // beat 1.2
        assert_eq!(
            via_osc.try_on_osc(&osc_plain("/owb/session/next"), 0.6, Quantise::NextBar),
            Ok(true)
        );
        via_midi.on_midi(&hit(60), 0.6, Quantise::NextBar);
        same(&mut via_osc, &mut via_midi, 0.6);
        tick(&mut via_osc, &mut via_midi, 1.35); // beat 3.9
        same(&mut via_osc, &mut via_midi, 1.95);
        assert_eq!(via_osc.position(1.95).expect("playing").cue_index, 0);
        tick(&mut via_osc, &mut via_midi, 0.05); // beat 4.0, the bar line
        same(&mut via_osc, &mut via_midi, 2.0);
        assert_eq!(via_osc.override_cue(), Some(1));
        assert_eq!(via_osc.position(2.0).expect("playing").cue_index, 1);

        // prev, immediate, two beats into cue 1.
        tick(&mut via_osc, &mut via_midi, 1.0); // beat 18.0
        assert_eq!(
            via_osc.try_on_osc(&osc_plain("/owb/session/prev"), 3.0, Quantise::Now),
            Ok(true)
        );
        via_midi.on_midi(&hit(61), 3.0, Quantise::Now);
        same(&mut via_osc, &mut via_midi, 3.0);
        assert_close(via_osc.beat_now(3.0).expect("playing"), 16.0);
        assert_close(via_midi.beat_now(3.0).expect("playing"), 16.0);

        // hold freezes the rendered beat in both sessions while the clock runs on.
        assert_eq!(
            via_osc.try_on_osc(&osc_plain("/owb/session/hold"), 3.0, Quantise::Now),
            Ok(true)
        );
        via_midi.on_midi(&control(22, 127), 3.0, Quantise::Now);
        same(&mut via_osc, &mut via_midi, 3.0);
        assert!(via_osc.is_held());
        assert!(via_midi.is_held());
        tick(&mut via_osc, &mut via_midi, 1.0);
        same(&mut via_osc, &mut via_midi, 4.0);
        assert_close(via_osc.beat_now(4.0).expect("held"), 16.0);
        assert!(via_midi.is_held());

        // resume continues from the frozen beat in both.
        assert_eq!(
            via_osc.try_on_osc(&osc_plain("/owb/session/resume"), 4.0, Quantise::Now),
            Ok(true)
        );
        via_midi.on_midi(&control(23, 127), 4.0, Quantise::Now);
        same(&mut via_osc, &mut via_midi, 4.0);
        assert!(!via_osc.is_held());
        assert!(!via_midi.is_held());
        tick(&mut via_osc, &mut via_midi, 0.25);
        same(&mut via_osc, &mut via_midi, 4.25);
        assert_close(via_osc.beat_now(4.25).expect("playing"), 16.5);
        assert_close(via_midi.beat_now(4.25).expect("playing"), 16.5);
    }

    #[test]
    fn session_osc_rejects_a_garbage_timestamp() {
        let mut session = Session::new(setlist(), ClockSource::Internal).expect("loads");
        session.advance_internal(0.6); // beat 1.2

        for at in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(!session.on_osc(&osc_plain("/owb/session/next"), at, Quantise::Now));
            assert!(!session.on_osc(
                &osc("/owb/session/transport", vec![OscArg::I32(0)]),
                at,
                Quantise::Now
            ));
            assert!(!session.on_osc(
                &osc("/owb/session/tempo", vec![OscArg::F32(90.0)]),
                at,
                Quantise::Now
            ));
        }

        assert_close(session.beat_now(0.6).expect("playing"), 1.2);
        assert!(session.is_playing(0.6), "the transport was not stopped");
        assert_eq!(session.position(0.6).expect("playing").bpm, 120.0);
        assert_eq!(session.override_cue(), None);
    }

    // ---- tap modulators --------------------------------------------------------

    /// The thin wrappers delegate to the trigger engine's `Layer::Track` row, refuse
    /// unknown ids, and `clear_track_params` releases every modulated id back to the
    /// spec default (the engine's precedence order is asserted in `trigger.rs`).
    #[test]
    fn clear_track_params_releases_the_modulated_ids() {
        use owb_params::Layer;

        let mut session = Session::new(setlist(), ClockSource::Internal).expect("loads");
        // Defaults first: `warp.amount` default 0, `xform.sx` default 1.
        assert_eq!(
            session.trigger_engine().param_value("warp.amount"),
            Some(0.0)
        );
        assert_eq!(session.trigger_engine().param_value("xform.sx"), Some(1.0));

        session
            .set_track_param("warp.amount", 2.0)
            .expect("warp.amount is a registry id");
        session
            .set_track_param("xform.sx", -3.0)
            .expect("xform.sx is a registry id");
        assert_eq!(
            session.trigger_engine().param_value("warp.amount"),
            Some(2.0)
        );
        assert_eq!(session.trigger_engine().param_value("xform.sx"), Some(-3.0));
        assert_eq!(
            session
                .trigger_engine()
                .params()
                .stored(Layer::Track, "warp.amount"),
            Some(2.0),
            "the write lands in the Track row"
        );
        assert_eq!(
            session
                .trigger_engine()
                .params()
                .stored(Layer::Track, "xform.sx"),
            Some(-3.0)
        );

        // Unknown / blank ids are errors, not silent drops.
        assert!(session.set_track_param("nope.id", 1.0).is_err());
        assert!(session.set_track_param("", 1.0).is_err());

        session.clear_track_params();
        assert_eq!(
            session.trigger_engine().param_value("warp.amount"),
            Some(0.0),
            "the spec default shows again"
        );
        assert_eq!(
            session.trigger_engine().param_value("xform.sx"),
            Some(1.0),
            "the spec default shows again"
        );
        for id in ["warp.amount", "xform.sx"] {
            assert_eq!(
                session.trigger_engine().params().stored(Layer::Track, id),
                None,
                "{id}: the Track layer is released"
            );
            assert!(!session
                .trigger_engine()
                .params()
                .is_present(Layer::Track, id));
        }
        // Clearing an already-empty Track layer is a no-op, not an error.
        session.clear_track_params();
    }
    // ---- hand-fired trigger rows (issue #24) -------------------------------------------

    #[test]
    fn fire_row_lands_a_jump_on_the_callers_quantise() {
        let mut p = long_setlist();
        p.scenes = vec![Scene::new("none")];
        // Row 6's own quantise is next bar; a hand fire ignores it and uses the caller's.
        p.triggers.push(
            Trigger::new(TriggerOn::Note(70), TriggerAction::Scene("none".into()))
                .with_quantise(Quantise::NextBar),
        );
        let mut session = Session::new(p, ClockSource::Internal).expect("the setlist loads");

        // Row 2 is `goto cue 1`. Fired by hand on `Now`, it lands on the next beat query and
        // re-anchors the playhead on cue 1's start (16 beats in `long_setlist`).
        session.fire_row(2, Quantise::Now).expect("row 2 exists");
        assert_eq!(
            session.override_cue(),
            None,
            "nothing lands before a beat is asked for"
        );
        assert_eq!(
            session.beat_now(0.0),
            Some(16.0),
            "the jump re-anchored the playhead"
        );
        assert_eq!(
            session.override_cue(),
            Some(1),
            "the hand fire jumped to cue 1"
        );

        // The row's own `next bar` quantise is not consulted by a hand fire: on `Now` the
        // scene request is recorded on the very next beat query, not at the bar line.
        session.fire_row(6, Quantise::Now).expect("row 6 exists");
        session.advance_internal(0.5);
        let _ = session.beat_now(0.5);
        assert_eq!(
            session.requested_scene(),
            Some("none"),
            "the scene request is recorded for the hook"
        );

        // A row past the end names nothing and queues nothing.
        let before = session.override_cue();
        let err = session
            .fire_row(99, Quantise::Now)
            .expect_err("row 99 does not exist");
        assert!(err.contains("trigger row 99"), "{err}");
        assert_eq!(
            session.override_cue(),
            before,
            "a refused fire changes nothing"
        );
    }

    /// A one-oscillation project whose graph has a `fit` node: `fit.margin` (0..=0.5) has a
    /// graph slot, so a tap modulator or a `param` row on it changes the scanned frame.
    fn margin_project() -> Project {
        let mut p = Project::new("margin-test");
        p.bpm = 120.0;
        p.meter = [4, 4];
        p.oscillations = vec![Oscillation::new("a", graph("A"))];
        p.cues = vec![cue("a", 4.0)];
        p
    }

    #[test]
    fn session_installs_the_documents_tap_modulators_and_latches_them() {
        let mut p = margin_project();
        p.tap_modulators = vec![TapModulator {
            target: "fit.margin".into(),
            feature: TapFeature::Low,
            amount: 1.0,
            offset: 0.0,
        }];
        let mut session = Session::new(p, ClockSource::Internal).expect("the project loads");
        assert_eq!(
            session.tap_modulators().len(),
            1,
            "Session::new installs Project::tap_modulators"
        );

        // feature 1.0 -> the spec maximum, 0.0 -> the minimum (the modulated_value rule).
        assert_eq!(
            session.latch_tap(0.0, 1.0, 0.0, 0.0, 0.0).expect("latch"),
            1
        );
        assert_eq!(
            session.trigger_engine().param_value("fit.margin"),
            Some(0.5)
        );
        assert_eq!(
            session.latch_tap(0.0, 0.0, 0.0, 0.0, 0.0).expect("latch"),
            1
        );
        assert_eq!(
            session.trigger_engine().param_value("fit.margin"),
            Some(0.0)
        );

        // The list can be replaced (validated) and emptied; an empty list latches nothing.
        session
            .set_tap_modulators(Vec::new())
            .expect("an empty list is valid");
        assert_eq!(
            session.latch_tap(0.0, 1.0, 0.0, 0.0, 0.0).expect("no-op"),
            0
        );
        assert!(session
            .set_tap_modulators(vec![TapModulator {
                target: "nope.id".into(),
                feature: TapFeature::High,
                amount: 1.0,
                offset: 0.0,
            }])
            .is_err());
    }

    #[test]
    fn a_latched_tap_modulator_drives_the_rendered_frame_and_hands_it_back() {
        let mut p = margin_project();
        p.tap_modulators = vec![TapModulator {
            target: "fit.margin".into(),
            feature: TapFeature::Low,
            amount: 1.0,
            offset: 0.0,
        }];
        let mut session = Session::new(p, ClockSource::Internal).expect("the project loads");
        session.transport_start(0.0);

        // The document's own margin (0.08) is the frame before any tap frame is latched.
        let base = session
            .frame_now(0.0)
            .expect("the frame renders")
            .expect("the transport is playing");
        session.latch_tap(0.0, 1.0, 0.0, 0.0, 0.0).expect("latch");
        let driven = session
            .frame_now(0.0)
            .expect("the frame renders")
            .expect("the transport is playing");
        assert_ne!(
            base.xy, driven.xy,
            "a latched tap modulator changes the scanned picture"
        );
        assert_eq!(
            session.trigger_engine().param_value("fit.margin"),
            Some(0.5)
        );

        // Releasing the track layer hands the authored value back: the frame is the base
        // frame again, sample for sample.
        session.clear_track_params();
        let released = session
            .frame_now(0.0)
            .expect("the frame renders")
            .expect("the transport is playing");
        assert_eq!(
            base.xy, released.xy,
            "clearing the Track layer restores the graph's own parameter"
        );
    }

    #[test]
    fn a_param_trigger_row_drives_the_rendered_frame() {
        let mut p = margin_project();
        let mut action = ParamAction::new("fit.margin");
        action.value = Some(0.4);
        p.triggers = vec![trigger(TriggerOn::Note(70), TriggerAction::Param(action))];
        let mut session = Session::new(p, ClockSource::Internal).expect("the project loads");
        session.transport_start(0.0);
        let base = session.frame_now(0.0).expect("renders").expect("playing");

        // Now: the row lands on the next beat query and the frame follows it.
        session.on_midi(&note_on(70), 0.0, Quantise::Now);
        let driven = session.frame_now(0.0).expect("renders").expect("playing");
        assert_ne!(
            base.xy, driven.xy,
            "a param row changes the scanned picture"
        );
        assert_eq!(
            session.trigger_engine().param_value("fit.margin"),
            Some(0.4)
        );
    }

    /// Issue #33: `/owb/param/<group>/<name>` writes the registry id through the
    /// automation lane — clamped by the spec and applied on the next frame; the query form,
    /// an unknown id, a non-numeric argument and a wrong arity are ignored (`false`) and
    /// never fatal.
    #[test]
    fn osc_param_route_writes_the_automation_lane_and_drives_the_frame() {
        let p = margin_project();
        let mut session = Session::new(p, ClockSource::Internal).expect("the project loads");
        session.transport_start(0.0);
        let base = session.frame_now(0.0).expect("renders").expect("playing");

        // `/owb/param/fit/margin 0.25` -> `fit.margin` 0.25, applied on this frame.
        let msg = osc("/owb/param/fit/margin", vec![OscArg::F32(0.25)]);
        assert!(session.on_osc(&msg, 0.0, Quantise::Now));
        assert_eq!(
            session.trigger_engine().param_value("fit.margin"),
            Some(0.25),
            "fit.margin is in the registry and takes the write"
        );
        let driven = session.frame_now(0.0).expect("renders").expect("playing");
        assert_ne!(
            base.xy, driven.xy,
            "an OSC param write changes the scanned picture"
        );

        // Out of range clamps through the spec (fit.margin 0.0..=0.5).
        let high = osc("/owb/param/fit/margin", vec![OscArg::F32(99.0)]);
        assert!(session.on_osc(&high, 0.0, Quantise::Now));
        assert_eq!(
            session.trigger_engine().param_value("fit.margin"),
            Some(0.5)
        );
        let low = osc("/owb/param/fit/margin", vec![OscArg::F32(-3.0)]);
        assert!(session.on_osc(&low, 0.0, Quantise::Now));
        assert_eq!(
            session.trigger_engine().param_value("fit.margin"),
            Some(0.0)
        );

        // The dotted path of the same entry routes the same way, and the issue's
        // `/owb/param/xform/rz 0.25` write lands in the store as 0.25 (this minimal project
        // has no transform node, so the store is the assertion).
        let dotted = osc("/owb/param/fit.margin", vec![OscArg::F32(0.25)]);
        assert!(session.on_osc(&dotted, 0.0, Quantise::Now));
        assert_eq!(
            session.trigger_engine().param_value("fit.margin"),
            Some(0.25)
        );
        let rz = osc("/owb/param/xform/rz", vec![OscArg::F32(0.25)]);
        assert!(session.on_osc(&rz, 0.0, Quantise::Now));
        assert_eq!(session.trigger_engine().param_value("xform.rz"), Some(0.25));

        // Unknown id, non-numeric argument, wrong arity and the query form: ignored,
        // false, no panic, no state written.
        let before = session.live_param_overrides();
        let unknown = osc("/owb/param/xform/nope", vec![OscArg::F32(1.0)]);
        assert!(!session.on_osc(&unknown, 0.0, Quantise::Now));
        let text = osc("/owb/param/xform/tx", vec![OscArg::Str("hi".to_string())]);
        assert!(!session.on_osc(&text, 0.0, Quantise::Now));
        let two = osc(
            "/owb/param/xform/tx",
            vec![OscArg::F32(1.0), OscArg::F32(2.0)],
        );
        assert!(!session.on_osc(&two, 0.0, Quantise::Now));
        let query = osc_plain("/owb/param/xform/tx");
        assert!(!session.on_osc(&query, 0.0, Quantise::Now));
        assert_eq!(
            session.live_param_overrides(),
            before,
            "refusals change nothing"
        );

        // Release: the authored margin is back in the frame, sample for sample.
        session.clear_automation_params();
        let released = session.frame_now(0.0).expect("renders").expect("playing");
        assert_eq!(
            base.xy, released.xy,
            "clearing the Automation lane restores the document"
        );
    }
}
