//! The trigger engine: one table, one event path (`docs/live-design.md` §6.3).
//!
//! A project's `triggers` rows are compiled once into a [`TriggerEngine`]. Every control
//! event a session sees — a MIDI note or CC, an OSC message, an audio-tap reading — is
//! offered to the engine, which matches it against the table and answers with at most one
//! [`Fire`]: the action to run and the quantise it lands on. The session then queues that
//! action on its ordinary playhead rail, so a trigger row and a host button are literally
//! the same code path (one path, not two).
//!
//! # Sources
//!
//! | [`TriggerOn`] | fires when | lets go when |
//! |---|---|---|
//! | `Note(n)` | a note-on for `n` with velocity > 0 | a note-off, or a velocity-0 note-on, for `n` |
//! | `Cc(cc)` | a control-change for `cc` with value > 0 — any movement, the pre-engine rule | a control-change for `cc` with value 0 |
//! | `CcValue { cc, value }` | the controller **crosses** `value` upwards (`v / 127 ≥ value`) | it falls back below `value` |
//! | `Osc(path)` | a message whose address is `path` | never — an OSC message is an impulse |
//! | `Audio { kind, band, threshold }` | an onset reading at or above `threshold` (every onset); a level reading crossing it | the level falls back below `threshold` |
//!
//! The **first row that matches wins**: the table is a map, exactly as the pre-engine
//! session matched with `find`, and a duplicated source is resolved by document order, not
//! by "fire everything". A controller number (or note, or address) is therefore claimed by
//! its first row — bind a plain `cc` row and a `cc`-with-`value` row to different numbers.
//!
//! # Actions and quantise
//!
//! | action | lands on, when the row names no `quantise` |
//! |---|---|
//! | `next`, `prev`, `goto`, `hold`, `resume` | the session's desk default (the `quantise` argument of [`crate::session::Session::on_midi`] — the pre-engine behaviour, unchanged) |
//! | `scene` | [`Quantise::NextBar`], the VJ default of §3.2 |
//! | `param` | [`Quantise::Now`] — a value write, and a momentary sweep must stay continuous |
//!
//! A row that names its own `quantise` always wins. [`table_default`] is that table.
//!
//! # Params
//!
//! A `param` row writes a registry id through the shared [`ParamStore`]'s
//! [`Layer::Trigger`] row, the precedence slot §4 assigns to trigger writes: a higher layer
//! (a live GUI edit) still wins, and a released row hands the id back to the layer
//! underneath. The row's shape picks the mode ([`ParamMode`]):
//!
//! * `range` present — **momentary**: while the source is held, the parameter is the source
//! value (velocity / 127, CC / 127, an audio feature or an OSC argument, all `0..=1`)
//! mapped through `range`; letting go releases the id.
//! * `value` present (and no `range`) — **set**: every firing writes that absolute value;
//! nothing is released.
//! * neither — **toggle**: flips between the registry spec's `min` and `max` (for a stepped
//! selector, its first and last index).
//!
//! `curve` shapes a momentary sweep (only [`ParamCurve::Linear`] exists today). The sweep
//! continues while the source moves, but only the press and the release enter the control
//! log: those are the events a replay has to reproduce.
//!
//! # The scene hand-off
//!
//! A `scene` row resolves its name against [`Project::scenes`] and hands the resolved
//! [`Scene`] to the installed [`SceneHook`]. The engine owns no scene state beyond
//! [`TriggerEngine::requested_scene`] (the name it last switched to): resolving a scene
//! into parameter/look/motion state is the scene runtime's job (s2-02) and the show that
//! drives both is `ShowRuntime`'s (s2-04). Until a hook is installed the switch is recorded
//! and logged — the whole hand-off is that one method, so there is nothing to rewrite when
//! the runtime lands.
//!
//! # The control log
//!
//! Every accepted event — a firing row, and every momentary release — appends one
//! [`ControlEvent`]. The log is plain data in arrival order, with no time stamp (the engine
//! has no clock; [`crate::session::Session`] owns the clock) and `Serialize` so a harness can
//! write it as JSONL. The same event stream always yields the same log.
//!
//! # Rules
//!
//! Deterministic (no clock, no RNG, no I/O), total (any event, any hand-built project —
//! nothing panics, an unknown id or scene is inert), and allocation only on the control
//! path (one [`Fire`]/log line per accepted event, never per frame).

use std::collections::BTreeMap;
use std::fmt;

use owb_params::{Layer, ParamStore};
use serde::Serialize;

use crate::project::{
    AudioBand, AudioKind, CueRef, ParamAction, ParamCurve, Project, Scene, TriggerAction, TriggerOn,
};
use crate::session::Quantise;

/// Values closer than this to a gate/threshold line count as *on* it, so a controller
/// that lands mathematically on a threshold cannot flicker between armed and released.
const EDGE_EPS: f64 = 1e-9;

/// How a `param` row writes its registry id: the row's shape picks the mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParamMode {
    /// `value` present, no `range`: write the absolute value on every firing.
    Set(f64),
    /// `range` present: sweep `[min, max]` from the held source; release on let-go.
    Momentary { min: f64, max: f64 },
    /// Neither present: flip between the spec's `min` and `max`.
    Toggle,
}

impl ParamMode {
    /// The mode `action`'s shape selects: `range` ⇒ momentary, else `value` ⇒ set, else
    /// toggle.
    pub fn of(action: &ParamAction) -> Self {
        if let Some([min, max]) = action.range {
            Self::Momentary { min, max }
        } else if let Some(value) = action.value {
            Self::Set(value)
        } else {
            Self::Toggle
        }
    }
}

/// When an action lands, given the row's own `quantise` (if any) and the session's desk
/// default.
///
/// The pre-engine session quantised every row by its caller's argument; that stays true for
/// the five transport verbs, so a legacy row keeps its exact behaviour. The two new actions
/// have their own defaults: `scene` is §3.2's `NextBar`, `param` is `Now` (a value write).
pub fn table_default(action: &TriggerAction, desk: Quantise) -> Quantise {
    match action {
        TriggerAction::Scene(_) => Quantise::NextBar,
        TriggerAction::Param(_) => Quantise::Now,
        _ => desk,
    }
}

/// One accepted trigger action, ready for the session to queue.
#[derive(Debug, Clone, PartialEq)]
pub struct Fire {
    /// Index of the row in [`Project::triggers`].
    pub row: usize,
    /// What to do.
    pub action: TriggerAction,
    /// When it lands: the row's own quantise, else [`table_default`].
    pub quantise: Quantise,
    /// The source value that fired it, `0..=1` where the source carries one
    /// (velocity / 127, CC / 127, an audio feature, an OSC argument). A momentary `param`
    /// starts its sweep from it; other actions ignore it.
    pub source: Option<f64>,
}

/// One line of the deterministic control log.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ControlEvent {
    /// The trigger row that accepted the event.
    pub row: usize,
    /// The source kind: `note`, `cc`, `osc` or `audio`.
    pub source: &'static str,
    /// The source's address: the note or CC number, the OSC path, or `kind/band`.
    pub address: String,
    /// The source value, `0..=1`, when the source carries one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    /// The action name: `next`, `prev`, `goto`, `hold`, `resume`, `scene` or `param`.
    pub action: &'static str,
    /// The quantise it landed on, in wire spelling (`now`, `next_beat`, `next_bar`).
    pub quantise: &'static str,
    /// `goto`'s cue, a `scene` row's scene name, or a `param` row's registry id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// `true` for a momentary release rather than a firing.
    #[serde(skip_serializing_if = "is_false")]
    pub released: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One reading from the audio tap (`docs/live-design.md` §7).
///
/// S6 wires the live tap; until then a host (or a test) supplies the reading directly. A
/// row matches when its `kind` and `band` are equal — `band: None` is the full-band reading,
/// not "any band".
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioEvent {
    /// The feature measured.
    pub kind: AudioKind,
    /// The band it was measured in (`None` = full band).
    pub band: Option<AudioBand>,
    /// The feature value, `0..=1`.
    pub value: f64,
}

/// The scene runtime's side of a `scene` trigger row.
///
/// The engine resolves the row's name against [`Project::scenes`] and calls
/// [`SceneHook::scene_switch`] with the resolved [`Scene`]. A blanket impl covers a plain
/// closure, which is how a host (or a test) installs one; the runtime itself (s2-02/s2-04)
/// implements this with its scene state.
pub trait SceneHook: Send {
    /// Take the scene the engine just switched to.
    fn scene_switch(&mut self, scene: &Scene);
}

impl<F: FnMut(&Scene) + Send> SceneHook for F {
    fn scene_switch(&mut self, scene: &Scene) {
        self(scene);
    }
}

/// One compiled trigger row: the wire row plus the mode its shape implies.
#[derive(Debug, Clone, PartialEq)]
struct Row {
    on: TriggerOn,
    action: TriggerAction,
    quantise: Option<Quantise>,
    /// The mode of a `param` action; `None` for every other action.
    param: Option<ParamMode>,
}

/// A project's trigger table, compiled: matching, parameter values and the scene hand-off.
pub struct TriggerEngine {
    rows: Vec<Row>,
    /// The project's scenes, so a `scene` row hands over a resolved [`Scene`].
    scenes: Vec<Scene>,
    params: ParamStore,
    /// The raw source value a momentary row is holding, per row index.
    held: Vec<Option<f64>>,
    /// The last normalised value seen per controller, for `CcValue` edge detection.
    cc_last: BTreeMap<u8, f64>,
    /// Whether an audio `level` row was above its threshold on the previous reading.
    audio_above: Vec<bool>,
    /// The scene the last `scene` action switched to.
    requested: Option<String>,
    hook: Option<Box<dyn SceneHook + Send>>,
    log: Vec<ControlEvent>,
}

impl TriggerEngine {
    /// Compile `project`'s trigger table.
    ///
    /// Every row is copied out of the project (the engine outlives it), and the parameter
    /// store starts from the registry's defaults. A project that `Project::validate`
    /// accepts always has resolvable scenes and parameter ids; a hand-built one is still
    /// total — an unknown id or scene is simply inert.
    pub fn new(project: &Project) -> Self {
        let rows: Vec<Row> = project
            .triggers
            .iter()
            .map(|trigger| Row {
                on: trigger.on.clone(),
                action: trigger.action.clone(),
                quantise: trigger.quantise,
                param: match &trigger.action {
                    TriggerAction::Param(param) => Some(ParamMode::of(param)),
                    _ => None,
                },
            })
            .collect();
        let rows_len = rows.len();
        Self {
            rows,
            scenes: project.scenes.clone(),
            params: ParamStore::new(&owb_params::table::registry()),
            held: vec![None; rows_len],
            cc_last: BTreeMap::new(),
            audio_above: vec![false; rows_len],
            requested: None,
            hook: None,
            log: Vec::new(),
        }
    }

    /// Number of trigger rows.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// `true` when the project has no trigger rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The deterministic control log, in arrival order.
    pub fn log(&self) -> &[ControlEvent] {
        &self.log
    }

    /// Drop the control log (the state — parameter values, scene request — is kept).
    pub fn clear_log(&mut self) {
        self.log.clear();
    }

    /// The scene the last `scene` action switched to, if any.
    pub fn requested_scene(&self) -> Option<&str> {
        self.requested.as_deref()
    }

    /// The layered parameter store a `param` row writes into.
    pub fn params(&self) -> &ParamStore {
        &self.params
    }

    /// The resolved value of `id` — the spec default when nothing holds it — or `None`
    /// when the id is not in the registry.
    pub fn param_value(&self, id: &str) -> Option<f64> {
        self.params.try_resolved(id)
    }

    /// The raw value a `param` row currently holds for `id`, or `None` when no trigger
    /// write is present (unknown id included).
    pub fn param_written(&self, id: &str) -> Option<f64> {
        self.params.stored(Layer::Trigger, id)
    }

    /// Write `value` into the shared store's [`Layer::Track`] row for `id` — the
    /// modulator / animation-track slot a latched tap modulator drives.
    ///
    /// The id is checked against the registry first, the same guard the trigger-row
    /// writes use (`registry().get(&id)`), and the raw value is stored unclamped — the
    /// resolver clamps and filters at read time (`ParamStore::resolved`).
    ///
    /// [`Layer::Track`] sits above [`Layer::Base`] and below [`Layer::Automation`] /
    /// [`Layer::Trigger`] / [`Layer::Manual`] in the resolver precedence (`Base < Track <
    /// Automation < Trigger < Manual`; the highest present layer wins), so a higher layer
    /// shadows a modulator write and a release hands the id back to it.
    ///
    /// # Errors
    ///
    /// `Err` when `id` is not in the registry.
    pub fn set_track_param(&mut self, id: &str, value: f64) -> Result<(), String> {
        if self.params.registry().get(id).is_none() {
            return Err(format!("unknown parameter id {id:?}"));
        }
        self.params.set(Layer::Track, id, value)
    }

    /// Release every [`Layer::Track`] write at once (all latched modulator values); the
    /// next lower layer resolves for each id again.
    pub fn clear_track_params(&mut self) {
        self.params.reset_layer(Layer::Track);
    }

    /// Write `value` into the shared store's [`Layer::Automation`] row for `id` — the
    /// host automation / CC / OSC live stream lane.
    ///
    /// The id is checked against the registry first, the same guard
    /// [`TriggerEngine::set_track_param`] uses; the raw value is stored unclamped — the
    /// resolver clamps and filters at read time (`ParamStore::resolved`), so a
    /// non-finite write resolves to the spec default without touching a lower layer.
    ///
    /// [`Layer::Automation`] sits above [`Layer::Track`] and below [`Layer::Trigger`] /
    /// [`Layer::Manual`] (`Base < Track < Automation < Trigger < Manual`), so an OSC
    /// write outranks a latched modulator and a trigger row or manual edit outranks it.
    ///
    /// # Errors
    ///
    /// `Err` when `id` is not in the registry.
    pub fn set_automation_param(&mut self, id: &str, value: f64) -> Result<(), String> {
        if self.params.registry().get(id).is_none() {
            return Err(format!("unknown parameter id {id:?}"));
        }
        self.params.set(Layer::Automation, id, value)
    }

    /// Release every [`Layer::Automation`] write at once (the CC / OSC live lane); the
    /// next lower layer resolves for each id again.
    pub fn clear_automation_params(&mut self) {
        self.params.reset_layer(Layer::Automation);
    }

    /// Install the handler a `scene` row hands its resolved scene to.
    pub fn set_scene_hook(&mut self, hook: impl SceneHook + Send + 'static) {
        self.hook = Some(Box::new(hook));
    }

    /// Offer one note event: `velocity == 0` is a release (a note-off or a velocity-0
    /// note-on), anything else a press.
    pub fn on_note(&mut self, note: u8, velocity: u8, desk: Quantise) -> Option<Fire> {
        let index = self
            .rows
            .iter()
            .position(|row| matches!(&row.on, TriggerOn::Note(bound) if *bound == note))?;
        let address = note.to_string();
        if velocity == 0 {
            self.release(index, "note", &address);
            return None;
        }
        let source = f64::from(velocity) / 127.0;
        self.fire(index, "note", &address, Some(source), desk)
    }

    /// Offer one control-change event. A plain `cc` row fires on any movement (`value > 0`)
    /// and lets go at 0; a `cc`-with-`value` row fires on the upward threshold crossing,
    /// sweeps while it stays above, and lets go when it falls back.
    pub fn on_cc(&mut self, cc: u8, value: u8, desk: Quantise) -> Option<Fire> {
        let normal = f64::from(value) / 127.0;
        let previous = self.cc_last.insert(cc, normal);
        let index = self.rows.iter().position(|row| match &row.on {
            TriggerOn::Cc(bound) | TriggerOn::CcValue { cc: bound, .. } => *bound == cc,
            _ => false,
        })?;
        let address = cc.to_string();
        match &self.rows[index].on {
            TriggerOn::Cc(_) => {
                if value == 0 {
                    self.release(index, "cc", &address);
                    None
                } else {
                    self.fire(index, "cc", &address, Some(normal), desk)
                }
            }
            TriggerOn::CcValue {
                value: threshold, ..
            } => {
                let threshold = *threshold;
                let above = normal + EDGE_EPS >= threshold;
                let was = previous.is_some_and(|previous| previous + EDGE_EPS >= threshold);
                if above && !was {
                    self.fire(index, "cc", &address, Some(normal), desk)
                } else if above {
                    self.sweep(index, normal);
                    None
                } else {
                    if was {
                        self.release(index, "cc", &address);
                    }
                    None
                }
            }
            // The position filter above only matches the two controllers' shapes.
            _ => None,
        }
    }

    /// Offer one OSC message: a row bound to `address` fires with `value` as its source
    /// (`0..=1`, when the message carries a number).
    pub fn on_osc(&mut self, address: &str, value: Option<f64>, desk: Quantise) -> Option<Fire> {
        let index = self
            .rows
            .iter()
            .position(|row| matches!(&row.on, TriggerOn::Osc(bound) if bound == address))?;
        let source = value.map(|value| value.clamp(0.0, 1.0));
        self.fire(index, "osc", address, source, desk)
    }

    /// Offer one audio-tap reading. An `onset` row fires on every reading at or above its
    /// threshold; a `level` row is a gate, firing when the level crosses the threshold and
    /// releasing a momentary param when it falls back.
    pub fn on_audio(&mut self, event: AudioEvent, desk: Quantise) -> Option<Fire> {
        if !event.value.is_finite() {
            return None;
        }
        let index = self.rows.iter().position(|row| match &row.on {
            TriggerOn::Audio(audio) => audio.kind == event.kind && audio.band == event.band,
            _ => false,
        })?;
        let value = event.value.clamp(0.0, 1.0);
        let above = {
            let TriggerOn::Audio(audio) = &self.rows[index].on else {
                return None;
            };
            value + EDGE_EPS >= audio.threshold
        };
        let address = audio_address(event.kind, event.band);
        match event.kind {
            AudioKind::Onset => {
                if above {
                    self.fire(index, "audio", &address, Some(value), desk)
                } else {
                    None
                }
            }
            AudioKind::Level => {
                let was = self.audio_above[index];
                self.audio_above[index] = above;
                if above && !was {
                    self.fire(index, "audio", &address, Some(value), desk)
                } else if above {
                    self.sweep(index, value);
                    None
                } else {
                    if was {
                        self.release(index, "audio", &address);
                    }
                    None
                }
            }
        }
    }

    // ---- the session's side of the hand-off ---------------------------------------------

    /// Land a `scene` action: record the request and hand the resolved scene to the hook.
    pub(crate) fn apply_scene(&mut self, name: &str) {
        self.requested = Some(name.to_string());
        if let Some(scene) = self.scenes.iter().find(|scene| scene.name == name) {
            if let Some(hook) = &mut self.hook {
                hook.scene_switch(scene);
            }
        }
    }

    /// Land a `param` action: write the id in the trigger layer.
    ///
    /// A momentary row writes the value its source is holding *now* (the sweep may have
    /// moved since the press); a press released before its quantise point holds nothing and
    /// writes nothing.
    pub(crate) fn apply_param(&mut self, row: usize, param: &ParamAction) {
        let Some(mode) = self.rows.get(row).and_then(|row| row.param) else {
            return;
        };
        match mode {
            ParamMode::Set(value) => {
                let _ = self.params.set(Layer::Trigger, &param.id, value);
            }
            ParamMode::Toggle => {
                let Some(spec) = self.params.registry().get(&param.id) else {
                    return;
                };
                let current = self.params.resolved(&param.id);
                let mid = (spec.min + spec.max) / 2.0;
                let value = if current <= mid { spec.max } else { spec.min };
                let _ = self.params.set(Layer::Trigger, &param.id, value);
            }
            ParamMode::Momentary { min, max } => {
                let Some(source) = self.held.get(row).copied().flatten() else {
                    return;
                };
                let t = apply_curve(param.curve, source.clamp(0.0, 1.0));
                let _ = self
                    .params
                    .set(Layer::Trigger, &param.id, min + (max - min) * t);
            }
        }
    }

    /// The raw source value a momentary row is holding, if it is held.
    pub fn held(&self, row: usize) -> Option<f64> {
        self.held.get(row).copied().flatten()
    }

    /// Release every held momentary write — called when the session rewinds (`Start`): a
    /// new song from the top starts with no trigger still holding a parameter. The scene
    /// request is left alone; scene state belongs to the show runtime.
    pub(crate) fn reset(&mut self) {
        self.held.fill(None);
        self.params.reset_layer(Layer::Trigger);
    }

    // ---- internals ---------------------------------------------------------------------

    /// Accept `row`'s action: arm a momentary hold, log the event, return the fire.
    fn fire(
        &mut self,
        row: usize,
        source: &'static str,
        address: &str,
        value: Option<f64>,
        desk: Quantise,
    ) -> Option<Fire> {
        let (action, quantise) = {
            let row = self.rows.get(row)?;
            let quantise = row
                .quantise
                .unwrap_or_else(|| table_default(&row.action, desk));
            (row.action.clone(), quantise)
        };
        if matches!(self.rows[row].param, Some(ParamMode::Momentary { .. })) {
            // A momentary row is held from the press on, so a later release (even before
            // the action's quantise point) can clear it and the action writes nothing. A
            // source with no value (an OSC address with no argument) presses fully on.
            self.held[row] = Some(value.unwrap_or(1.0));
        }
        self.log.push(ControlEvent {
            row,
            source,
            address: address.to_string(),
            value,
            action: action.name(),
            quantise: quantise.name(),
            target: action_target(&action),
            released: false,
        });
        Some(Fire {
            row,
            action,
            quantise,
            source: value,
        })
    }

    /// Let `row` go: release its momentary write (if it holds one) and log it.
    fn release(&mut self, row: usize, source: &'static str, address: &str) {
        let Some(row_state) = self.rows.get(row) else {
            return;
        };
        if self.held[row].take().is_none() {
            return;
        }
        let (action_name, target) = (row_state.action.name(), action_target(&row_state.action));
        if let TriggerAction::Param(param) = &row_state.action {
            if row_state.param.is_some() {
                self.params.release(Layer::Trigger, &param.id);
            }
        }
        self.log.push(ControlEvent {
            row,
            source,
            address: address.to_string(),
            value: None,
            action: action_name,
            quantise: Quantise::Now.name(),
            target,
            released: true,
        });
    }

    /// Let the held source of `row` move (a CC sweep or a level reading); no log line.
    fn sweep(&mut self, row: usize, value: f64) {
        if self.held.get(row).copied().flatten().is_some() {
            self.held[row] = Some(value);
        }
    }
}

impl fmt::Debug for TriggerEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TriggerEngine")
            .field("rows", &self.rows.len())
            .field("requested_scene", &self.requested)
            .field("log", &self.log.len())
            .finish_non_exhaustive()
    }
}

/// The target a row names, for the control log: a cue, a scene or a parameter id.
fn action_target(action: &TriggerAction) -> Option<String> {
    match action {
        TriggerAction::Goto(target) => Some(match target {
            CueRef::Index(index) => index.to_string(),
            CueRef::Name(name) => name.clone(),
        }),
        TriggerAction::Scene(name) => Some(name.clone()),
        TriggerAction::Param(param) => Some(param.id.clone()),
        _ => None,
    }
}

/// Apply a param curve to a `0..=1` source value.
fn apply_curve(curve: ParamCurve, t: f64) -> f64 {
    match curve {
        ParamCurve::Linear => t,
    }
}

/// The log's address for an audio row: `onset/low`, `level/full`.
fn audio_address(kind: AudioKind, band: Option<AudioBand>) -> String {
    let kind = match kind {
        AudioKind::Onset => "onset",
        AudioKind::Level => "level",
    };
    let band = match band {
        None => "full",
        Some(AudioBand::Low) => "low",
        Some(AudioBand::Mid) => "mid",
        Some(AudioBand::High) => "high",
    };
    format!("{kind}/{band}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osc::Oscillation;
    use crate::project::{Cue, Transition, Trigger};
    use owb_graph::{Graph, Node};
    use std::sync::{Arc, Mutex};

    fn graph(text: &str) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit"));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![64.0]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));
        g
    }

    fn project(triggers: Vec<Trigger>) -> Project {
        let mut p = Project::new("trigger-test");
        p.bpm = 120.0;
        p.meter = [4, 4];
        p.oscillations = vec![
            Oscillation::new("a", graph("A")),
            Oscillation::new("b", graph("B")),
        ];
        p.scenes = vec![Scene::new("intro"), Scene::new("wide")];
        p.cues = vec![
            Cue::new("a", 8.0, Transition::cut()),
            Cue::new("b", 8.0, Transition::cut()),
        ];
        p.triggers = triggers;
        p
    }

    fn set(id: &str, value: f64) -> ParamAction {
        ParamAction {
            id: id.to_string(),
            value: Some(value),
            range: None,
            curve: ParamCurve::Linear,
        }
    }

    fn momentary(id: &str, min: f64, max: f64) -> ParamAction {
        ParamAction {
            id: id.to_string(),
            value: None,
            range: Some([min, max]),
            curve: ParamCurve::Linear,
        }
    }

    /// Every action × every quantise: the row's own quantise always wins and the fire
    /// names exactly the row's action.
    #[test]
    fn trigger_every_action_lands_on_its_rows_quantise() {
        let actions = [
            TriggerAction::Next,
            TriggerAction::Prev,
            TriggerAction::Goto(CueRef::Index(1)),
            TriggerAction::Hold,
            TriggerAction::Resume,
            TriggerAction::Scene("intro".into()),
            TriggerAction::Param(set("warp.amount", 0.5)),
        ];
        for action in actions {
            for quantise in [Quantise::Now, Quantise::NextBeat, Quantise::NextBar] {
                let p = project(vec![
                    Trigger::new(TriggerOn::Note(60), action.clone()).with_quantise(quantise)
                ]);
                let mut engine = TriggerEngine::new(&p);
                let fire = engine
                    .on_note(60, 100, Quantise::Now)
                    .unwrap_or_else(|| panic!("{action:?} at {quantise:?} must fire"));
                assert_eq!(fire.action, action, "{quantise:?}");
                assert_eq!(fire.quantise, quantise, "{action:?}");
                assert_eq!(fire.row, 0);
            }
        }
    }

    /// A row with no `quantise` gets the table default: the desk default for the transport
    /// verbs (the pre-engine rule), `NextBar` for a scene, `Now` for a param.
    #[test]
    fn trigger_absent_quantise_uses_the_table_default() {
        let cases = [
            (TriggerAction::Next, Quantise::NextBeat, Quantise::NextBeat),
            (TriggerAction::Prev, Quantise::NextBar, Quantise::NextBar),
            (TriggerAction::Hold, Quantise::Now, Quantise::Now),
            (TriggerAction::Resume, Quantise::Now, Quantise::Now),
            (
                TriggerAction::Goto(CueRef::Index(0)),
                Quantise::NextBeat,
                Quantise::NextBeat,
            ),
            (
                TriggerAction::Scene("intro".into()),
                Quantise::Now,
                Quantise::NextBar,
            ),
            (
                TriggerAction::Param(set("warp.amount", 0.5)),
                Quantise::NextBar,
                Quantise::Now,
            ),
        ];
        for (action, desk, want) in cases {
            let mut engine = TriggerEngine::new(&project(vec![Trigger::new(
                TriggerOn::Note(60),
                action.clone(),
            )]));
            let fire = engine.on_note(60, 100, desk).expect("the row fires");
            assert_eq!(fire.quantise, want, "{action:?}");
        }

        // A row's own quantise beats the desk default for every action.
        for action in [
            TriggerAction::Next,
            TriggerAction::Scene("intro".into()),
            TriggerAction::Param(set("warp.amount", 0.5)),
        ] {
            let mut engine = TriggerEngine::new(&project(vec![Trigger::new(
                TriggerOn::Note(60),
                action.clone(),
            )
            .with_quantise(Quantise::NextBeat)]));
            let fire = engine.on_note(60, 100, Quantise::NextBar).expect("fires");
            assert_eq!(fire.quantise, Quantise::NextBeat, "{action:?}");
        }
    }

    /// The table is a map: the first matching row wins, unbound sources and non-finite
    /// audio are inert, and nothing touches the playhead state.
    #[test]
    fn trigger_first_row_wins_and_unbound_sources_do_nothing() {
        let mut engine = TriggerEngine::new(&project(vec![
            Trigger::new(TriggerOn::Note(60), TriggerAction::Next),
            Trigger::new(TriggerOn::Note(60), TriggerAction::Prev),
        ]));
        let fire = engine
            .on_note(60, 100, Quantise::Now)
            .expect("the first row wins");
        assert_eq!(fire.row, 0);
        assert_eq!(fire.action, TriggerAction::Next);
        assert!(engine.on_note(61, 100, Quantise::Now).is_none());
        assert!(engine.on_cc(21, 127, Quantise::Now).is_none());
        assert!(engine
            .on_osc("/owb/session/next", None, Quantise::Now)
            .is_none());
        assert!(engine
            .on_audio(
                AudioEvent {
                    kind: AudioKind::Onset,
                    band: None,
                    value: f64::NAN,
                },
                Quantise::Now
            )
            .is_none());
        assert_eq!(engine.log().len(), 1);
    }

    /// A note's release lets a momentary param go; moving the source while held keeps the
    /// value following it.
    #[test]
    fn trigger_momentary_param_releases_when_the_note_lets_go() {
        let param = momentary("xform.sx", 0.0, 8.0);
        let mut engine = TriggerEngine::new(&project(vec![Trigger::new(
            TriggerOn::Note(60),
            TriggerAction::Param(param.clone()),
        )]));

        let fire = engine.on_note(60, 127, Quantise::Now).expect("note on");
        assert_eq!(fire.source, Some(1.0));
        assert_eq!(engine.held(0), Some(1.0));
        engine.apply_param(0, &param);
        assert_eq!(engine.param_written("xform.sx"), Some(8.0));
        assert_eq!(engine.param_value("xform.sx"), Some(8.0));

        // A second press while the note is still down moves the sweep (velocity 64).
        engine.on_note(60, 64, Quantise::Now).expect("still down");
        engine.apply_param(0, &param);
        let mid = engine
            .param_written("xform.sx")
            .expect("the sweep is present");
        assert!((mid - 64.0 / 127.0 * 8.0).abs() < 1e-12, "{mid}");

        // Letting go releases the trigger layer: the spec default shows again, and the
        // release is logged.
        assert!(engine.on_note(60, 0, Quantise::Now).is_none());
        assert_eq!(engine.param_written("xform.sx"), None);
        assert_eq!(
            engine.param_value("xform.sx"),
            Some(1.0),
            "xform.sx default"
        );
        let last = engine.log().last().expect("a log line");
        assert!(last.released);
        assert_eq!(last.action, "param");
        assert_eq!(last.target.as_deref(), Some("xform.sx"));
    }

    /// A momentary press released before its quantise point writes nothing when the action
    /// finally lands; an OSC press with no argument presses fully on.
    #[test]
    fn trigger_momentary_press_released_before_the_grid_writes_nothing() {
        let param = momentary("xform.sx", 0.0, 8.0);
        let mut engine = TriggerEngine::new(&project(vec![Trigger::new(
            TriggerOn::Note(60),
            TriggerAction::Param(param.clone()),
        )
        .with_quantise(Quantise::NextBar)]));
        assert!(engine.on_note(60, 64, Quantise::Now).is_some());
        assert!(engine.on_note(60, 0, Quantise::Now).is_none());
        engine.apply_param(0, &param);
        assert_eq!(
            engine.param_written("xform.sx"),
            None,
            "released before the bar: nothing to write"
        );

        let mut osc = TriggerEngine::new(&project(vec![Trigger::new(
            TriggerOn::Osc("/owb/scene/gain".into()),
            TriggerAction::Param(param.clone()),
        )]));
        assert!(osc.on_osc("/owb/scene/gain", None, Quantise::Now).is_some());
        osc.apply_param(0, &param);
        assert_eq!(osc.param_written("xform.sx"), Some(8.0));
    }

    /// Plain CC rows fire on movement and let go at zero; a CC-with-value row fires once
    /// per upward threshold crossing.
    #[test]
    fn trigger_cc_plain_and_threshold_rows() {
        let mut engine = TriggerEngine::new(&project(vec![
            Trigger::new(TriggerOn::Cc(21), TriggerAction::Next),
            Trigger::new(
                TriggerOn::CcValue { cc: 22, value: 0.5 },
                TriggerAction::Scene("intro".into()),
            ),
        ]));

        assert!(
            engine.on_cc(21, 0, Quantise::Now).is_none(),
            "a released CC is not a trigger"
        );
        let fire = engine
            .on_cc(21, 1, Quantise::Now)
            .expect("any movement fires");
        assert_eq!(fire.action, TriggerAction::Next);
        assert_eq!(fire.source, Some(1.0 / 127.0));

        // 63/127 is below the 0.5 threshold, 64/127 is above it.
        assert!(engine.on_cc(22, 63, Quantise::Now).is_none());
        let fire = engine
            .on_cc(22, 64, Quantise::Now)
            .expect("the threshold is crossed");
        assert_eq!(fire.action, TriggerAction::Scene("intro".into()));
        assert!(
            engine.on_cc(22, 100, Quantise::Now).is_none(),
            "already above: no refire"
        );
        assert!(
            engine.on_cc(22, 0, Quantise::Now).is_none(),
            "the gate closes"
        );
        assert!(
            engine.on_cc(22, 127, Quantise::Now).is_some(),
            "a new crossing fires again"
        );
    }

    /// OSC rows match their exact address and audio rows their kind and band.
    #[test]
    fn trigger_osc_and_audio_sources() {
        let mut engine = TriggerEngine::new(&project(vec![
            Trigger::new(
                TriggerOn::Osc("/owb/scene/intro".into()),
                TriggerAction::Scene("intro".into()),
            ),
            Trigger::new(
                TriggerOn::Audio(crate::project::AudioTrigger {
                    kind: AudioKind::Onset,
                    band: Some(AudioBand::Low),
                    threshold: 0.6,
                }),
                TriggerAction::Next,
            ),
            Trigger::new(
                TriggerOn::Audio(crate::project::AudioTrigger {
                    kind: AudioKind::Level,
                    band: None,
                    threshold: 0.5,
                }),
                TriggerAction::Hold,
            ),
        ]));

        assert!(engine
            .on_osc("/owb/scene/wide", Some(1.0), Quantise::Now)
            .is_none());
        let fire = engine
            .on_osc("/owb/scene/intro", Some(0.5), Quantise::Now)
            .expect("the address matches");
        assert_eq!(fire.action, TriggerAction::Scene("intro".into()));
        assert_eq!(fire.source, Some(0.5));

        let onset = |value| AudioEvent {
            kind: AudioKind::Onset,
            band: Some(AudioBand::Low),
            value,
        };
        assert!(
            engine.on_audio(onset(0.5), Quantise::Now).is_none(),
            "below threshold"
        );
        assert!(
            engine.on_audio(onset(0.8), Quantise::Now).is_some(),
            "every onset fires"
        );
        assert!(engine.on_audio(onset(0.7), Quantise::Now).is_some());
        let wrong_band = AudioEvent {
            band: Some(AudioBand::High),
            ..onset(0.9)
        };
        assert!(
            engine.on_audio(wrong_band, Quantise::Now).is_none(),
            "band must match"
        );

        let level = |value| AudioEvent {
            kind: AudioKind::Level,
            band: None,
            value,
        };
        assert!(engine.on_audio(level(0.4), Quantise::Now).is_none());
        assert!(
            engine.on_audio(level(0.6), Quantise::Now).is_some(),
            "rising crossing"
        );
        assert!(
            engine.on_audio(level(0.9), Quantise::Now).is_none(),
            "still above"
        );
        assert!(
            engine.on_audio(level(0.1), Quantise::Now).is_none(),
            "gate closes"
        );
        assert!(
            engine.on_audio(level(0.7), Quantise::Now).is_some(),
            "a new crossing fires"
        );
    }

    /// A `scene` row resolves the project scene and hands it to the installed hook when
    /// the action lands (not when it fires).
    #[test]
    fn trigger_scene_action_hands_the_scene_to_the_hook() {
        let mut engine = TriggerEngine::new(&project(vec![Trigger::new(
            TriggerOn::Note(36),
            TriggerAction::Scene("intro".into()),
        )]));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        engine.set_scene_hook(move |scene: &Scene| {
            sink.lock().expect("lock").push(scene.name.clone())
        });

        let fire = engine
            .on_note(36, 100, Quantise::Now)
            .expect("the scene row fires");
        assert!(
            seen.lock().expect("lock").is_empty(),
            "the hook runs when the action lands"
        );
        engine.apply_scene(match &fire.action {
            TriggerAction::Scene(name) => name,
            other => panic!("expected a scene action, got {other:?}"),
        });
        assert_eq!(engine.requested_scene(), Some("intro"));
        assert_eq!(*seen.lock().expect("lock"), ["intro".to_string()]);
        assert_eq!(
            engine.log().last().expect("a log line").target.as_deref(),
            Some("intro")
        );

        // An unknown scene is inert (a hand-built project; validation rejects it first).
        engine.apply_scene("ghost");
        assert_eq!(engine.requested_scene(), Some("ghost"));
        assert_eq!(seen.lock().expect("lock").len(), 1, "nothing to hand over");
    }

    /// `param` set / toggle / momentary, through the trigger layer.
    #[test]
    fn trigger_param_set_toggle_and_momentary_modes() {
        // set
        let param = set("warp.amount", 0.25);
        let mut engine = TriggerEngine::new(&project(vec![Trigger::new(
            TriggerOn::Note(60),
            TriggerAction::Param(param.clone()),
        )]));
        let fire = engine.on_note(60, 100, Quantise::Now).expect("fires");
        assert_eq!(fire.action, TriggerAction::Param(param.clone()));
        engine.apply_param(0, &param);
        assert_eq!(engine.param_written("warp.amount"), Some(0.25));
        assert_eq!(engine.param_value("warp.amount"), Some(0.25));

        // toggle: warp.amount is -4..=4, default 0 — first press goes to the top.
        let toggle = ParamAction::new("warp.amount");
        let mut engine = TriggerEngine::new(&project(vec![Trigger::new(
            TriggerOn::Note(61),
            TriggerAction::Param(toggle.clone()),
        )]));
        for expected in [4.0, -4.0, 4.0] {
            assert!(engine.on_note(61, 100, Quantise::Now).is_some());
            engine.apply_param(0, &toggle);
            assert_eq!(engine.param_value("warp.amount"), Some(expected));
        }

        // toggle on a stepped selector flips first ↔ last index.
        let preset = ParamAction::new("motion.preset");
        let mut engine = TriggerEngine::new(&project(vec![Trigger::new(
            TriggerOn::Note(62),
            TriggerAction::Param(preset.clone()),
        )]));
        assert!(engine.on_note(62, 100, Quantise::Now).is_some());
        engine.apply_param(0, &preset);
        assert_eq!(engine.param_value("motion.preset"), Some(13.0));
        assert!(engine.on_note(62, 100, Quantise::Now).is_some());
        engine.apply_param(0, &preset);
        assert_eq!(engine.param_value("motion.preset"), Some(0.0));

        // momentary: the source maps through `range`, and release falls back.
        let sweep = momentary("xform.sx", -1.0, 1.0);
        let mut engine = TriggerEngine::new(&project(vec![Trigger::new(
            TriggerOn::CcValue { cc: 24, value: 0.1 },
            TriggerAction::Param(sweep.clone()),
        )]));
        assert!(engine.on_cc(24, 64, Quantise::Now).is_some());
        engine.apply_param(0, &sweep);
        let value = engine.param_value("xform.sx").expect("a value");
        assert!((value - 0.007_874_015_748_031_496).abs() < 1e-12, "{value}");
        assert!(
            engine.on_cc(24, 127, Quantise::Now).is_none(),
            "a sweep update is not a fire"
        );
        engine.apply_param(0, &sweep);
        assert_eq!(engine.param_value("xform.sx"), Some(1.0));
        assert!(engine.on_cc(24, 0, Quantise::Now).is_none());
        assert_eq!(
            engine.param_written("xform.sx"),
            None,
            "release drops the trigger layer"
        );
    }

    /// The log is deterministic and JSONL-able: the same events produce the same lines.
    #[test]
    fn trigger_control_log_is_deterministic_and_serialisable() {
        fn run() -> (Vec<ControlEvent>, String) {
            let mut engine = TriggerEngine::new(&project(vec![
                Trigger::new(TriggerOn::Note(60), TriggerAction::Next),
                Trigger::new(TriggerOn::Cc(21), TriggerAction::Scene("intro".into())),
                Trigger::new(
                    TriggerOn::Note(61),
                    TriggerAction::Param(momentary("xform.sx", 0.0, 8.0)),
                ),
            ]));
            let _ = engine.on_note(60, 100, Quantise::NextBeat);
            let _ = engine.on_cc(21, 127, Quantise::Now);
            let _ = engine.on_note(61, 127, Quantise::Now);
            let _ = engine.on_note(61, 0, Quantise::Now);
            assert_eq!(engine.log().len(), 4);
            let lines: Vec<String> = engine
                .log()
                .iter()
                .map(|event| serde_json::to_string(event).expect("a log line serialises"))
                .collect();
            (engine.log().to_vec(), lines.join("\n"))
        }
        let (a, text_a) = run();
        let (b, text_b) = run();
        assert_eq!(a, b);
        assert_eq!(text_a, text_b);
        assert_eq!(a.len(), 4);
        assert!(text_a.contains(r#""source":"note""#), "{text_a}");
        assert!(text_a.contains(r#""quantise":"next_beat""#), "{text_a}");
        assert!(text_a.contains(r#""released":true"#), "{text_a}");
    }

    /// An unknown registry id or scene in a hand-built project is inert, not a panic.
    #[test]
    fn trigger_unknown_ids_stay_inert() {
        let mut engine = TriggerEngine::new(&project(vec![
            Trigger::new(
                TriggerOn::Note(60),
                TriggerAction::Param(ParamAction::new("nope.id")),
            ),
            Trigger::new(TriggerOn::Cc(21), TriggerAction::Scene("ghost".into())),
        ]));
        let fire = engine
            .on_note(60, 100, Quantise::Now)
            .expect("the row still fires");
        engine.apply_param(
            0,
            match &fire.action {
                TriggerAction::Param(param) => param,
                other => panic!("expected a param action, got {other:?}"),
            },
        );
        assert_eq!(engine.param_value("nope.id"), None);
        assert_eq!(engine.param_written("nope.id"), None);

        let seen = Arc::new(Mutex::new(0usize));
        let sink = seen.clone();
        engine.set_scene_hook(move |_scene: &Scene| *sink.lock().expect("lock") += 1);
        assert!(engine.on_cc(21, 127, Quantise::Now).is_some());
        engine.apply_scene("ghost");
        assert_eq!(*seen.lock().expect("lock"), 0);

        // The project's own validation is the front line for both (s2-01's tests cover
        // the messages); a validated project can never reach the inert paths above.
        let p = project(vec![Trigger::new(
            TriggerOn::Note(62),
            TriggerAction::Scene("ghost".into()),
        )]);
        let err = p
            .validate()
            .expect_err("an unknown scene is a document error");
        assert!(err.contains("ghost"), "{err}");
    }

    /// The verified resolver precedence (`crates/owb-params/src/resolve.rs`):
    /// `Base < Track < Automation < Trigger < Manual` — the highest present layer wins.
    /// A `Layer::Track` modulator write sits under `Automation` / `Trigger` / `Manual`:
    /// a `Trigger` `param` write on the same id shadows it while held and the track value
    /// shows again on release (the Track value itself is never touched).
    #[test]
    fn track_layer_yields_to_the_layers_above_it() {
        // The store's own order, checked layer by layer.
        let registry = owb_params::table::registry();
        let mut store = ParamStore::new(&registry);
        store.set(Layer::Base, "warp.amount", -1.0).expect("base");
        store.set(Layer::Track, "warp.amount", 2.0).expect("track");
        assert_eq!(store.resolved("warp.amount"), 2.0);
        store
            .set(Layer::Automation, "warp.amount", 3.0)
            .expect("automation");
        assert_eq!(store.resolved("warp.amount"), 3.0, "automation beats track");
        store
            .set(Layer::Trigger, "warp.amount", 1.0)
            .expect("trigger");
        assert_eq!(
            store.resolved("warp.amount"),
            1.0,
            "trigger beats automation"
        );
        store
            .set(Layer::Manual, "warp.amount", -2.0)
            .expect("manual");
        assert_eq!(store.resolved("warp.amount"), -2.0, "manual beats trigger");
        store.release(Layer::Manual, "warp.amount");
        assert_eq!(store.resolved("warp.amount"), 1.0);
        store.release(Layer::Trigger, "warp.amount");
        assert_eq!(store.resolved("warp.amount"), 3.0);
        store.release(Layer::Automation, "warp.amount");
        assert_eq!(
            store.resolved("warp.amount"),
            2.0,
            "track shows once the layers above release"
        );
        store.release(Layer::Track, "warp.amount");
        assert_eq!(store.resolved("warp.amount"), -1.0);

        // Through the engine: a Track write is shadowed by a held momentary Trigger row
        // on the same id and resumes when the row lets go.
        let param = momentary("warp.amount", -1.0, 1.0);
        let mut engine = TriggerEngine::new(&project(vec![Trigger::new(
            TriggerOn::Note(60),
            TriggerAction::Param(param.clone()),
        )]));
        engine
            .set_track_param("warp.amount", 2.0)
            .expect("a registry id writes");
        assert_eq!(engine.param_value("warp.amount"), Some(2.0));
        assert_eq!(
            engine.params().stored(Layer::Track, "warp.amount"),
            Some(2.0)
        );

        assert!(engine.on_note(60, 127, Quantise::Now).is_some());
        engine.apply_param(0, &param); // source 1.0 -> range max 1.0
        assert_eq!(
            engine.param_value("warp.amount"),
            Some(1.0),
            "Trigger beats Track"
        );
        assert_eq!(
            engine.params().stored(Layer::Track, "warp.amount"),
            Some(2.0),
            "the Track value underneath is untouched"
        );

        assert!(engine.on_note(60, 0, Quantise::Now).is_none());
        assert_eq!(
            engine.param_value("warp.amount"),
            Some(2.0),
            "releasing the Trigger row reveals the modulator value"
        );

        // Unknown / blank ids are refused, not silently dropped.
        assert!(engine.set_track_param("nope.id", 1.0).is_err());
        assert!(engine.set_track_param("", 1.0).is_err());
    }
}
