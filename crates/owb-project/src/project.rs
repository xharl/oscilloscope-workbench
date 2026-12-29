//! `.owb` — one project: embedded oscillations, scenes, cues, transitions, MIDI triggers, timing.
//!
//! ```json
//! {
//! "format": "owb.project/1",
//! "name": "set-1",
//! "bpm": 120.0,
//! "meter": [4, 4],
//! "clock": "internal",
//! "loop": true,
//! "settings": { "resolution": 512, "preview_resolution": 256 },
//! "oscillations": [ { "..." : "Oscillation (the .osc body without format)" } ],
//! "scenes": [
//! { "name": "intro", "oscillation": "intro", "params": { "look.exposure": 0.6 },
//! "look": { "exposure": 2.4 }, "motion": { "mode": "sway" } }
//! ],
//! "cues": [
//! { "oscillation": "intro", "length_beats": 16.0, "transition": { "kind": "cut" } },
//! { "scene": "intro", "length_beats": 32.0,
//! "transition": { "kind": "morph", "beats": 4.0, "ease": "in_out" } }
//! ],
//! "triggers": [
//! { "on": { "note": 60 }, "action": "next" },
//! { "on": { "cc": 21 }, "action": "goto", "cue": 0 },
//! { "on": { "cc": 22, "value": 0.5 }, "action": "scene", "scene": "intro",
//! "quantise": "next_bar" },
//! { "on": { "osc": "/owb/session/next" }, "action": "param", "id": "warp.amount",
//! "range": [0.0, 1.0], "curve": "linear" },
//! { "on": { "audio": { "kind": "onset", "band": "low", "threshold": 0.6 } },
//! "action": "next" }
//! ]
//! }
//! ```
//!
//! # Scenes and triggers (additive)
//!
//! Every key below `format` except `name` is optional, and the scene/trigger additions
//! are additive: a file written before them parses to the same [`Project`] and renders
//! the same frames — a cue without `scene` behaves exactly as before, an absent
//! `quantise` leaves the table default to the trigger engine, and a project with no
//! `scenes` never serialises the key. `format` stays `"owb.project/1"`.
//!
//! A [`Scene`] is a named state: an optional oscillation, parameter overrides keyed by
//! **registry id** (`owb_params`), and optional `look` / `motion` overrides. A cue may
//! name a scene instead of (or as well as) an oscillation; a `scene` trigger switches to
//! one. Scene names are non-empty and unique, and every parameter id must name a registry
//! entry — validation errors name the scene and the id.
//!
//! # Timing
//!
//! Cues are contiguous: cue *i* starts at `Σ_{j<i} length_beats`. `loop: true` wraps from
//! the end of the last cue back to cue 0; `false` holds the last cue at its final beat.
//! A transition belongs to the **incoming** cue and runs over its first `beats` beats
//! (`cut` → zero). `ease` shapes the progress into the cross-fade amount.
//!
//! Defaults for absent optional fields: `bpm = 120`, `meter = [4, 4]`, `clock =
//! "internal"`, `loop = false`, `settings = {512, 256}`, no scenes, no triggers, no
//! trigger `quantise`. A missing `transition` is a `cut` (no transition).
//!
//! # Samples per frame
//!
//! The scan node owns `n`. A scan node with a positive `n` parameter fixes the budget; one
//! that leaves `n = 0` inherits the caller's budget, which a project fills from
//! `settings.resolution`. [`Project::samples_per_frame`] applies that rule to every
//! embedded oscillation and rejects a project whose oscillations disagree — `blend`
//! requires two frames of one length, so a mixed project cannot be played.

use std::collections::BTreeMap;

use owb_control::clock::{MAX_BPM, MIN_BPM};
use owb_graph::{Graph, Registry};
use serde::{Deserialize, Serialize};

use crate::motion::MotionSpec;
use crate::osc::{MixSource, OscLook, Oscillation};
use crate::session::Quantise;

/// Format tag written into every `.owb` file.
pub const PROJECT_FORMAT: &str = "owb.project/1";

fn default_bpm() -> f64 {
    120.0
}

fn default_meter() -> [u32; 2] {
    [4, 4]
}

fn default_clock() -> String {
    "internal".to_string()
}

fn default_resolution() -> u32 {
    512
}

fn default_preview_resolution() -> u32 {
    256
}

/// Project-wide render settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSettings {
    /// Samples per frame for oscillations whose scan node inherits the budget.
    #[serde(default = "default_resolution")]
    pub resolution: u32,
    /// The workbench's preview budget (one quarter of a 1024 raster, the editor default).
    #[serde(default = "default_preview_resolution")]
    pub preview_resolution: u32,
}

impl Default for ProjectSettings {
    fn default() -> Self {
        Self {
            resolution: default_resolution(),
            preview_resolution: default_preview_resolution(),
        }
    }
}

/// How a cue is joined to the previous one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransitionKind {
    /// Hard cut: no transition window (the default when `transition` is absent).
    #[default]
    Cut,
    /// Weighted sample selection over the two scanned frames.
    Blend,
    /// Geometry morph between the two pre-scan `Geo`s.
    Morph,
}

/// Easing applied to a transition's progress `t ∈ [0, 1]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ease {
    #[default]
    Linear,
    /// Quadratic ease-in (`t²`).
    In,
    /// Quadratic ease-out (`1 − (1−t)²`).
    Out,
    /// Quadratic ease-in-out.
    InOut,
}

impl Ease {
    /// Shape `t` (clamped to `[0, 1]`; NaN behaves like 0) into the cross-fade amount.
    pub fn apply(self, t: f64) -> f64 {
        let t = if t.is_nan() { 0.0 } else { t.clamp(0.0, 1.0) };
        match self {
            Self::Linear => t,
            Self::In => t * t,
            Self::Out => 1.0 - (1.0 - t) * (1.0 - t),
            Self::InOut => {
                if t < 0.5 {
                    2.0 * t * t
                } else {
                    1.0 - 2.0 * (1.0 - t) * (1.0 - t)
                }
            }
        }
    }
}

/// A cue's transition, stored on the incoming cue.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Transition {
    #[serde(default)]
    pub kind: TransitionKind,
    /// Length of the transition window, in beats (`cut` ignores it).
    #[serde(default)]
    pub beats: f64,
    #[serde(default)]
    pub ease: Ease,
}

impl Default for Transition {
    fn default() -> Self {
        Self {
            kind: TransitionKind::Cut,
            beats: 0.0,
            ease: Ease::Linear,
        }
    }
}

impl Transition {
    /// The implicit transition of a cue that names none.
    pub fn cut() -> Self {
        Self::default()
    }

    pub fn is_cut(&self) -> bool {
        matches!(self.kind, TransitionKind::Cut)
    }

    /// Beats the transition really spans: a `cut` spans zero whatever its stored `beats`.
    pub fn span_beats(&self) -> f64 {
        if self.is_cut() {
            0.0
        } else {
            self.beats
        }
    }
}

/// One named state of the show: an oscillation plus parameter / look / motion overrides.
///
/// Every field but `name` is optional. `oscillation` names an embedded [`Oscillation`] (a
/// cue naming this scene borrows it when the cue names none), `params` maps **registry
/// ids** (`owb_params`, e.g. `look.exposure`) to values, and `look` / `motion` override
/// the scene's oscillation. A scene is pure data here; resolving it into render state is
/// the scene runtime's job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    /// Unique inside a project, non-empty (validated).
    pub name: String,
    /// The oscillation this scene shows; a cue naming the scene may borrow it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oscillation: Option<String>,
    /// Parameter overrides keyed by registry id (`look.exposure`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, f64>,
    /// Tube override for the scene's oscillation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look: Option<OscLook>,
    /// Beat-driven motion override for the scene's oscillation ([`MotionSpec`]: a preset
    /// block, or `preset = custom` with the scene's own tracks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion: Option<MotionSpec>,
}

impl Scene {
    /// A scene called `name` with no overrides.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            oscillation: None,
            params: BTreeMap::new(),
            look: None,
            motion: None,
        }
    }
}

/// One entry of the setlist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cue {
    /// Name of an embedded [`Oscillation`]; empty when the cue names a scene instead.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub oscillation: String,
    /// Name of a [`Scene`] this cue shows; the scene supplies the oscillation when the
    /// cue names none itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<String>,
    /// Cue length in beats (`> 0`, validated).
    pub length_beats: f64,
    #[serde(default)]
    pub transition: Transition,
}

impl Cue {
    /// A cue of `length_beats` showing the embedded oscillation `oscillation`.
    pub fn new(oscillation: impl Into<String>, length_beats: f64, transition: Transition) -> Self {
        Self {
            oscillation: oscillation.into(),
            scene: None,
            length_beats,
            transition,
        }
    }

    /// The same cue, showing `scene` (which supplies the oscillation when the cue names
    /// none).
    pub fn with_scene(mut self, scene: impl Into<String>) -> Self {
        self.scene = Some(scene.into());
        self
    }

    /// The name a message about this cue should use: its oscillation, else its scene.
    pub(crate) fn label(&self) -> &str {
        if self.oscillation.is_empty() {
            self.scene.as_deref().unwrap_or("")
        } else {
            &self.oscillation
        }
    }
}

/// Which audio feature a trigger listens to (`docs/live-design.md` §7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioKind {
    /// A transient — spectral flux / onset — in the band.
    #[default]
    Onset,
    /// The band's level (energy) crossing the threshold.
    Level,
}

/// The band of the audio tap a trigger listens to; absent = the full band.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioBand {
    Low,
    Mid,
    High,
}

fn default_audio_threshold() -> f64 {
    0.5
}

/// An audio-tap trigger: `{"kind": "onset", "band": "low", "threshold": 0.6}`.
///
/// The tap itself is s6's; this item only carries the row. An absent `kind` is `onset`, an
/// absent `band` is the full band, and an absent `threshold` is `0.5` — all normalised to
/// `0..=1`, like every other trigger value.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioTrigger {
    /// The feature that fires the trigger.
    #[serde(default)]
    pub kind: AudioKind,
    /// The band; absent = the full band.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub band: Option<AudioBand>,
    /// The feature value that fires the trigger, in `0..=1` (validated).
    #[serde(default = "default_audio_threshold")]
    pub threshold: f64,
}

impl Default for AudioTrigger {
    fn default() -> Self {
        Self {
            kind: AudioKind::Onset,
            band: None,
            threshold: default_audio_threshold(),
        }
    }
}

/// What fires a trigger: `{"note": 60}`, `{"cc": 21}`, `{"cc": 21, "value": 0.5}`,
/// `{"osc": "/owb/session/next"}` or `{"audio": {...}}`.
///
/// The wire is a flat object with exactly one source key (`value` is the CC threshold's
/// sibling). The two original forms parse and serialise exactly as before; the new ones
/// are additive (`docs/live-design.md` §6.3).
#[derive(Debug, Clone, PartialEq)]
pub enum TriggerOn {
    /// A MIDI note, `0..=127`.
    Note(u8),
    /// A MIDI controller, on any movement.
    Cc(u8),
    /// A MIDI controller crossing a threshold in `0..=1` (`value / 127`).
    CcValue { cc: u8, value: f64 },
    /// An OSC address the session sees a message on, e.g. `/owb/session/next`.
    Osc(String),
    /// An audio-tap feature (§7).
    Audio(AudioTrigger),
}

/// The wire form of a [`TriggerOn`]: one source key plus a CC's optional `value`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OnWire {
    #[serde(default)]
    note: Option<u8>,
    #[serde(default)]
    cc: Option<u8>,
    #[serde(default)]
    value: Option<f64>,
    #[serde(default)]
    osc: Option<String>,
    #[serde(default)]
    audio: Option<AudioTrigger>,
}

impl Serialize for TriggerOn {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            Self::Note(note) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("note", note)?;
                map.end()
            }
            Self::Cc(cc) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("cc", cc)?;
                map.end()
            }
            Self::CcValue { cc, value } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("cc", cc)?;
                map.serialize_entry("value", value)?;
                map.end()
            }
            Self::Osc(path) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("osc", path)?;
                map.end()
            }
            Self::Audio(audio) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("audio", audio)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for TriggerOn {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let wire = OnWire::deserialize(deserializer)?;
        let sources = [
            wire.note.is_some(),
            wire.cc.is_some(),
            wire.osc.is_some(),
            wire.audio.is_some(),
        ];
        let named = sources.iter().filter(|named| **named).count();
        if named > 1 {
            return Err(D::Error::custom(
                "trigger source names more than one of note, cc, osc, audio",
            ));
        }
        if named == 0 {
            return Err(D::Error::custom(
                "trigger source: expected one of note, cc, osc, audio",
            ));
        }
        if wire.note.is_some() && wire.value.is_some() {
            return Err(D::Error::custom(
                "trigger source \"note\" does not take a value",
            ));
        }
        if (wire.osc.is_some() || wire.audio.is_some()) && wire.value.is_some() {
            return Err(D::Error::custom(
                "only a \"cc\" trigger source takes a value",
            ));
        }
        Ok(
            match (wire.note, wire.cc, wire.osc, wire.audio, wire.value) {
                (Some(note), ..) => Self::Note(note),
                (_, Some(cc), _, _, Some(value)) => Self::CcValue { cc, value },
                (_, Some(cc), _, _, None) => Self::Cc(cc),
                (_, None, Some(path), _, _) => Self::Osc(path),
                (_, None, None, Some(audio), _) => Self::Audio(audio),
                // `named >= 1` above guarantees one of the branches above matched.
                _ => {
                    return Err(D::Error::custom(
                        "trigger source: expected one of note, cc, osc, audio",
                    ))
                }
            },
        )
    }
}

/// Which cue a `goto` names: a 0-based index or an oscillation name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CueRef {
    Index(usize),
    Name(String),
}

/// The curve a `param` action maps its source through (`linear` today).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamCurve {
    /// `value = min + (max − min) · source`.
    #[default]
    Linear,
}

/// A `param` action: `{"action": "param", "id": "warp.amount", ...}`.
///
/// `id` is a registry id (`owb_params`). `value` sets the parameter when the trigger
/// fires; `range` sweeps it over `[min, max]` while the source is held; `curve` shapes that
/// sweep. Both are absent for a bare row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParamAction {
    /// The registry id the action writes (`warp.amount`); validated.
    pub id: String,
    /// The absolute value to set on firing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    /// `[min, max]` to sweep over while the source is held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<[f64; 2]>,
    /// The curve the source maps through.
    #[serde(default)]
    pub curve: ParamCurve,
}

impl ParamAction {
    /// A bare `param` row on `id`.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            value: None,
            range: None,
            curve: ParamCurve::Linear,
        }
    }
}

/// What a trigger does.
#[derive(Debug, Clone, PartialEq)]
pub enum TriggerAction {
    Next,
    Prev,
    Goto(CueRef),
    Hold,
    Resume,
    /// Switch to the [`Scene`] called … (`{"action": "scene", "scene": "intro"}`).
    Scene(String),
    /// Write a registry parameter (`{"action": "param", "id": "warp.amount"}`).
    Param(ParamAction),
}

impl TriggerAction {
    /// The `action` string this action is written as.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Next => "next",
            Self::Prev => "prev",
            Self::Goto(_) => "goto",
            Self::Hold => "hold",
            Self::Resume => "resume",
            Self::Scene(_) => "scene",
            Self::Param(_) => "param",
        }
    }
}

/// One row of the trigger map. JSON: `{"on": {"note": 60}, "action": "next"}`.
///
/// `goto` carries a sibling `"cue"` (index or name), `scene` a sibling `"scene"` (name),
/// `param` siblings `"id"`, `"value"`, `"range"` and `"curve"`, and any row may carry
/// `"quantise"` (`now | next_beat | next_bar`). An absent `quantise` is `None`: the
/// trigger engine applies the table default (§3.2) — the schema never guesses it.
#[derive(Debug, Clone, PartialEq)]
pub struct Trigger {
    pub on: TriggerOn,
    pub action: TriggerAction,
    /// When the action lands; absent = the table default.
    pub quantise: Option<Quantise>,
}

impl Trigger {
    /// A trigger with the default (absent) quantise.
    pub fn new(on: TriggerOn, action: TriggerAction) -> Self {
        Self {
            on,
            action,
            quantise: None,
        }
    }

    /// The same trigger, landing at `quantise`.
    pub fn with_quantise(mut self, quantise: Quantise) -> Self {
        self.quantise = Some(quantise);
        self
    }
}

/// The wire form of a [`Trigger`]: `action` is a string, the action's fields are siblings.
#[derive(Deserialize)]
struct TriggerWire {
    on: TriggerOn,
    action: String,
    #[serde(default)]
    cue: Option<CueRef>,
    #[serde(default)]
    scene: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    value: Option<f64>,
    #[serde(default)]
    range: Option<[f64; 2]>,
    #[serde(default)]
    curve: Option<ParamCurve>,
    #[serde(default)]
    quantise: Option<Quantise>,
}

/// `action {action:?} does not take {field:?}` — the one error for a sibling key an
/// action has no place for.
fn extraneous<E: serde::de::Error>(action: &str, field: &str) -> E {
    E::custom(format!("action {action:?} does not take {field:?}"))
}

impl Serialize for Trigger {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let extra = match &self.action {
            TriggerAction::Goto(_) | TriggerAction::Scene(_) => 1,
            // `id` and `curve` are always written; `value` and `range` only when set.
            TriggerAction::Param(param) => {
                2 + usize::from(param.value.is_some()) + usize::from(param.range.is_some())
            }
            _ => 0,
        };
        let mut map = serializer
            .serialize_struct("Trigger", 2 + extra + usize::from(self.quantise.is_some()))?;
        map.serialize_field("on", &self.on)?;
        map.serialize_field("action", self.action.name())?;
        match &self.action {
            TriggerAction::Goto(target) => map.serialize_field("cue", target)?,
            TriggerAction::Scene(name) => map.serialize_field("scene", name)?,
            TriggerAction::Param(param) => {
                map.serialize_field("id", &param.id)?;
                if let Some(value) = param.value {
                    map.serialize_field("value", &value)?;
                }
                if let Some(range) = &param.range {
                    map.serialize_field("range", range)?;
                }
                map.serialize_field("curve", &param.curve)?;
            }
            _ => {}
        }
        if let Some(quantise) = &self.quantise {
            map.serialize_field("quantise", quantise)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Trigger {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let wire = TriggerWire::deserialize(deserializer)?;
        let has_cue = wire.cue.is_some();
        let has_scene = wire.scene.is_some();
        let has_id = wire.id.is_some();
        let has_value = wire.value.is_some();
        let has_range = wire.range.is_some();
        let has_curve = wire.curve.is_some();
        // The transport verbs take nothing but `on`, `action` and `quantise`.
        let plain = |action: &str| -> Result<(), D::Error> {
            if has_cue {
                Err(D::Error::custom(format!(
                    "action {action:?} does not take a cue"
                )))
            } else if has_scene {
                Err(extraneous(action, "scene"))
            } else if has_id {
                Err(extraneous(action, "id"))
            } else if has_value {
                Err(extraneous(action, "value"))
            } else if has_range {
                Err(extraneous(action, "range"))
            } else if has_curve {
                Err(extraneous(action, "curve"))
            } else {
                Ok(())
            }
        };
        // Neither `goto`, `scene` nor `param` takes a param field but its own, so reject
        // them before the action is built: a stray key is a typo, not a default.
        let no_param_fields = |action: &str| -> Result<(), D::Error> {
            if has_value {
                Err(extraneous(action, "value"))
            } else if has_range {
                Err(extraneous(action, "range"))
            } else if has_curve {
                Err(extraneous(action, "curve"))
            } else {
                Ok(())
            }
        };
        let action = match wire.action.as_str() {
            "next" => {
                plain(&wire.action)?;
                TriggerAction::Next
            }
            "prev" => {
                plain(&wire.action)?;
                TriggerAction::Prev
            }
            "hold" => {
                plain(&wire.action)?;
                TriggerAction::Hold
            }
            "resume" => {
                plain(&wire.action)?;
                TriggerAction::Resume
            }
            "goto" => {
                if has_scene {
                    return Err(extraneous(&wire.action, "scene"));
                }
                if has_id {
                    return Err(extraneous(&wire.action, "id"));
                }
                no_param_fields(&wire.action)?;
                match wire.cue {
                    Some(target) => TriggerAction::Goto(target),
                    None => return Err(D::Error::missing_field("cue")),
                }
            }
            "scene" => {
                if has_cue {
                    return Err(D::Error::custom(format!(
                        "action {:?} does not take a cue",
                        wire.action
                    )));
                }
                if has_id {
                    return Err(extraneous(&wire.action, "id"));
                }
                no_param_fields(&wire.action)?;
                match wire.scene {
                    Some(name) => TriggerAction::Scene(name),
                    None => return Err(D::Error::missing_field("scene")),
                }
            }
            "param" => {
                if has_cue {
                    return Err(D::Error::custom(format!(
                        "action {:?} does not take a cue",
                        wire.action
                    )));
                }
                if has_scene {
                    return Err(extraneous(&wire.action, "scene"));
                }
                let Some(id) = wire.id else {
                    return Err(D::Error::missing_field("id"));
                };
                TriggerAction::Param(ParamAction {
                    id,
                    value: wire.value,
                    range: wire.range,
                    curve: wire.curve.unwrap_or_default(),
                })
            }
            other => {
                return Err(D::Error::custom(format!(
                    "unknown trigger action {other:?} (next, prev, goto, hold, resume, \
                     scene, param)"
                )))
            }
        };
        Ok(Self {
            on: wire.on,
            action,
            quantise: wire.quantise,
        })
    }
}

/// Where a beat falls in the timeline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CuePos {
    /// Index of the cue covering the beat (the incoming cue).
    pub cue_index: usize,
    /// Beats since that cue's start.
    pub beat_in_cue: f64,
    /// Raw progress through the transition window, `0..1`; `1` when no transition runs.
    pub transition_progress: f64,
    /// The cue being faded in (always equal to `cue_index`; kept as an explicit side).
    pub incoming: usize,
    /// The cue being faded out, while a `blend`/`morph` window is running and a previous
    /// cue exists (at a loop wrap this is the last cue).
    pub outgoing: Option<usize>,
}

impl CuePos {
    /// The eased cross-fade amount `a = ease(progress)`.
    pub fn amount(&self, ease: Ease) -> f64 {
        ease.apply(self.transition_progress)
    }
}

/// Sample rate of the document's automation grid (`Project::automation`).
///
/// Recorded moves are stamped with a **sample**, not a beat, so a take keeps the timing it
/// was performed at even if the document's tempo is changed later. The grid is the live
/// transport's frame rate (96 kHz — `LIVE_FS` in the workbench, the `owb project play`
/// stream), and [`automation_sample`] maps a beat position onto it, so the frame a live
/// take recorded lands on the same sample an offline render evaluates.
pub const AUTOMATION_FS: f64 = 96_000.0;

/// The automation sample a beat position falls on: `round(beat · 60/bpm · AUTOMATION_FS)`.
///
/// A non-finite or negative beat, and a non-positive tempo, resolve to sample 0 (the top of
/// the track) instead of panicking or wrapping a float.
pub fn automation_sample(beat: f64, bpm: f64) -> u64 {
    if !(beat.is_finite() && bpm.is_finite()) || bpm <= 0.0 || beat <= 0.0 {
        return 0;
    }
    let raw = (beat * 60.0 / bpm * AUTOMATION_FS).round();
    if !raw.is_finite() || raw <= 0.0 {
        0
    } else if raw >= u64::MAX as f64 {
        u64::MAX
    } else {
        raw as u64
    }
}

/// One recorded control move: a registry parameter written at a sample of the show grid.
///
/// A move is *sample-and-hold* — it stays in force until the next move of the same id — so
/// a recorded CC sweep is the sequence of values it passed through, and
/// [`Project::automation_at`] resolves the whole set in force at one sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoMove {
    /// Position on the [`AUTOMATION_FS`] grid.
    pub sample: u64,
    /// Registry id the move writes (`warp.amount`, …).
    pub id: String,
    /// The written value; clamped through the registry spec when it reaches a frame.
    pub value: f64,
}

impl AutoMove {
    /// A move of `id` to `value` at `sample`.
    pub fn new(sample: u64, id: impl Into<String>, value: f64) -> Self {
        Self {
            sample,
            id: id.into(),
            value,
        }
    }
}

/// One project: a self-contained setlist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub name: String,
    #[serde(default = "default_bpm")]
    pub bpm: f64,
    /// `[beats per bar, beat unit]` — 4/4 is `[4, 4]`.
    #[serde(default = "default_meter")]
    pub meter: [u32; 2],
    /// Clock source name: `"internal"` today, `"midi"` next. Not interpreted here.
    #[serde(default = "default_clock")]
    pub clock: String,
    /// Wrap from the end of the last cue back to cue 0.
    #[serde(rename = "loop", default)]
    pub looping: bool,
    #[serde(default)]
    pub settings: ProjectSettings,
    #[serde(default)]
    pub oscillations: Vec<Oscillation>,
    /// Named states a cue or a `scene` trigger can name (`docs/live-design.md` §6.1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scenes: Vec<Scene>,
    #[serde(default)]
    pub cues: Vec<Cue>,
    #[serde(default)]
    pub triggers: Vec<Trigger>,
    /// Recorded control moves — the take a live performance wrote into the document, in
    /// sample order on the [`AUTOMATION_FS`] grid. Absent (and never serialised) when empty,
    /// so a document without a take is byte-identical to one written before automation
    /// existed. See [`Project::automation_at`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automation: Vec<AutoMove>,
    /// Audio-tap modulators of the live show (`docs/live.md` §tap, [`crate::tap_mod`]):
    /// registry parameters driven by the live music tap, one `{ target, feature, amount,
    /// offset }` row each. They live in the `.owb` document so a designed mapping survives
    /// save/load, and the live runs (CLI `owb project play`, the GUI live session,
    /// `owb show`) install them on the session and latch them once per tap frame onto the
    /// registry's `Layer::Track`. An absent or empty list writes no key, so existing
    /// projects round-trip byte-identical.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tap_modulators: Vec<crate::tap_mod::TapModulator>,
}

impl Project {
    /// An empty defaulted project around `name`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            bpm: default_bpm(),
            meter: default_meter(),
            clock: default_clock(),
            looping: false,
            settings: ProjectSettings::default(),
            oscillations: Vec::new(),
            scenes: Vec::new(),
            cues: Vec::new(),
            triggers: Vec::new(),
            automation: Vec::new(),
            tap_modulators: Vec::new(),
        }
    }

    /// The embedded oscillation called `name`.
    pub fn oscillation(&self, name: &str) -> Option<&Oscillation> {
        self.oscillations.iter().find(|osc| osc.name == name)
    }

    /// The document mixer notes, one line per oscillation in document order.
    ///
    /// A `stream` channel-B source is Rack-only, so project/offline consumers render
    /// channel A only and say so once (`project: oscillation "intro" mix source "stream"
    /// is Rack-only — channel B silent`); a `mute` silences the output everywhere (`note:
    /// oscillation "intro" mix mute on — output silent`). Consumers print these once per
    /// project, never per frame; the engine keeps the same list for its callers
    /// ([`crate::ProjectEngine::mix_notes`]).
    pub fn mix_notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        for osc in &self.oscillations {
            let Some(mix) = &osc.mix else {
                continue;
            };
            if mix.source == MixSource::Stream {
                notes.push(format!(
                    "project: oscillation {:?} mix source \"stream\" is Rack-only — channel B silent",
                    osc.name
                ));
            }
            if mix.mute {
                notes.push(format!(
                    "note: oscillation {:?} mix mute on — output silent",
                    osc.name
                ));
            }
        }
        notes
    }

    /// The scene called `name`.
    pub fn scene(&self, name: &str) -> Option<&Scene> {
        self.scenes.iter().find(|scene| scene.name == name)
    }

    /// The oscillation a cue shows: its own name, or the one its scene supplies.
    pub fn cue_oscillation(&self, cue: &Cue) -> Option<&Oscillation> {
        let name = if cue.oscillation.is_empty() {
            cue.scene
                .as_deref()
                .and_then(|scene| self.scene(scene))
                .and_then(|scene| scene.oscillation.as_deref())?
        } else {
            cue.oscillation.as_str()
        };
        self.oscillation(name)
    }

    /// The tube look and oscillation a beat belongs to, for screen-class consumers.
    ///
    /// [`Project::locate`] picks the cue that owns the beat — the incoming cue during a
    /// transition. The first element is that cue's scene `look` override when the cue names
    /// a scene and the scene sets one (`None` when the cue has no scene, or when its scene
    /// leaves `look` to the oscillation; the caller then reads the oscillation's own look).
    /// The second is the name of the oscillation the cue resolves to: the cue's own, or the
    /// one its scene supplies when the cue names none (`""` for a project with no cue, or
    /// a cue that resolves to nothing). The engine never composites the look — it is
    /// screen-class — so this getter is how a preview or a CLI render reads it.
    pub fn appearance_at(&self, beat: f64) -> (Option<&OscLook>, &str) {
        let pos = self.locate(beat);
        let Some(cue) = self.cues.get(pos.cue_index) else {
            return (None, "");
        };
        let scene = cue.scene.as_deref().and_then(|name| self.scene(name));
        let look = scene.and_then(|scene| scene.look.as_ref());
        let oscillation = if cue.oscillation.is_empty() {
            scene
                .and_then(|scene| scene.oscillation.as_deref())
                .unwrap_or("")
        } else {
            cue.oscillation.as_str()
        };
        (look, oscillation)
    }

    /// Resolve a [`CueRef`] to a cue index.
    pub fn resolve_cue(&self, target: &CueRef) -> Option<usize> {
        match target {
            CueRef::Index(index) => (*index < self.cues.len()).then_some(*index),
            CueRef::Name(name) => self.cues.iter().position(|cue| &cue.oscillation == name),
        }
    }

    /// Check every rule of docs/project.md §2. Errors name the offending cue, oscillation
    /// or trigger; nothing is normalised or silently repaired.
    pub fn validate(&self) -> Result<(), String> {
        self.validate_rules(true)
    }

    /// The in-memory draft rule (the workbench's untitled SEQ document): every check
    /// [`Project::validate`] makes except "a project needs at least one cue", so an
    /// empty document exists until the first oscillation/cue is added. A `.owb` on disk
    /// is still written through [`to_project_json`], which validates strictly — an empty
    /// project cannot be saved, and [`ProjectEngine::frame_at`] refuses it with a
    /// message instead of indexing a cue that is not there.
    ///
    /// [`ProjectEngine::frame_at`]: crate::engine::ProjectEngine::frame_at
    pub fn validate_draft(&self) -> Result<(), String> {
        self.validate_rules(false)
    }

    fn validate_rules(&self, require_cues: bool) -> Result<(), String> {
        // The band is owb_control's, so a `.owb` file, a `--bpm` and an OSC tempo message
        // all accept exactly the same tempos.
        if !(self.bpm.is_finite() && (MIN_BPM..=MAX_BPM).contains(&self.bpm)) {
            return Err(format!(
                "bpm must be finite and within 20..=300, got {}",
                self.bpm
            ));
        }
        if self.meter[0] == 0 || self.meter[1] == 0 {
            return Err(format!(
                "meter must be [beats, unit] with both > 0, got [{}, {}]",
                self.meter[0], self.meter[1]
            ));
        }
        if self.settings.resolution == 0 {
            return Err("settings.resolution must be > 0".to_string());
        }
        if self.settings.preview_resolution == 0 {
            return Err("settings.preview_resolution must be > 0".to_string());
        }
        if self.clock.trim().is_empty() {
            return Err("clock must name a source (e.g. \"internal\")".to_string());
        }
        crate::tap_mod::validate_tap_modulators(
            &owb_params::table::registry(),
            &self.tap_modulators,
        )
        .map_err(|err| format!("project {:?}: {err}", self.name))?;

        for (i, osc) in self.oscillations.iter().enumerate() {
            osc.validate()?;
            if let Some(j) = self.oscillations[..i]
                .iter()
                .position(|other| other.name == osc.name)
            {
                return Err(format!(
                    "oscillation {i}: duplicate name {:?} (oscillation {j} has it too)",
                    osc.name
                ));
            }
            // An oscillation-local morph may reuse another oscillation's pre-scan geometry
            // as shape B; the name must exist in this project's table and must not be the
            // oscillation itself. A standalone `.osc` has no table, so this lives here.
            if let Some(morph) = &osc.morph {
                if let crate::osc::OscMorphTarget::Oscillation { name } = &morph.target {
                    if name == &osc.name {
                        return Err(format!(
                            "oscillation {i} ({:?}): morph target must not name the \
                             oscillation itself",
                            osc.name
                        ));
                    }
                    if self.oscillation(name).is_none() {
                        return Err(format!(
                            "oscillation {i} ({:?}): morph target names unknown oscillation {:?}",
                            osc.name, name
                        ));
                    }
                }
            }
        }

        // Scenes come before cues: a cue may borrow its oscillation from one, and a
        // `scene` trigger may name one.
        for (i, scene) in self.scenes.iter().enumerate() {
            if scene.name.trim().is_empty() {
                return Err(format!("scene {i}: name must not be empty"));
            }
            if let Some(j) = self.scenes[..i]
                .iter()
                .position(|other| other.name == scene.name)
            {
                return Err(format!(
                    "scene {i}: duplicate name {:?} (scene {j} has it too)",
                    scene.name
                ));
            }
            let who = format!("scene {i} ({:?})", scene.name);
            if let Some(name) = &scene.oscillation {
                if self.oscillation(name).is_none() {
                    return Err(format!("{who}: unknown oscillation {name:?}"));
                }
            }
            if let Some(look) = &scene.look {
                look.validate(&who)?;
            }
            if let Some(motion) = &scene.motion {
                motion.validate(&who)?;
            }
            if !scene.params.is_empty() {
                // The registry is the one source of truth for what an id may name
                // (`docs/live-design.md` §4); an unknown id is a document error, not a
                // silently dropped override.
                let registry = owb_params::table::registry();
                for (id, value) in &scene.params {
                    let Some(spec) = registry.get(id) else {
                        return Err(format!("{who}: unknown parameter id {id:?}"));
                    };
                    if spec.class == owb_params::ParamClass::Verb {
                        return Err(format!(
                            "{who}: parameter {id:?} is a host verb, not a value parameter"
                        ));
                    }
                    if !value.is_finite() {
                        return Err(format!(
                            "{who}: parameter {id:?} must be finite, got {value}"
                        ));
                    }
                }
            }
        }

        if require_cues && self.cues.is_empty() {
            return Err(format!("project {:?} has no cues", self.name));
        }

        for (i, cue) in self.cues.iter().enumerate() {
            if !(cue.length_beats.is_finite() && cue.length_beats > 0.0) {
                return Err(format!(
                    "cue {i} ({:?}): length_beats must be finite and > 0, got {}",
                    cue.label(),
                    cue.length_beats
                ));
            }
            // A cue must resolve to an oscillation: its own, or the one its scene names.
            // The scene itself must exist either way.
            let scene_oscillation = match &cue.scene {
                Some(name) => match self.scene(name) {
                    Some(scene) => scene.oscillation.as_deref(),
                    None => return Err(format!("cue {i}: unknown scene {name:?}")),
                },
                None => None,
            };
            match (cue.oscillation.is_empty(), scene_oscillation) {
                (false, _) => {
                    if self.oscillation(&cue.oscillation).is_none() {
                        return Err(format!(
                            "cue {i}: unknown oscillation {:?}",
                            cue.oscillation
                        ));
                    }
                }
                (true, Some(name)) => {
                    if self.oscillation(name).is_none() {
                        return Err(format!(
                            "cue {i}: scene {:?} names unknown oscillation {name:?}",
                            cue.label()
                        ));
                    }
                }
                (true, None) => {
                    return Err(match &cue.scene {
                        Some(name) => format!(
                            "cue {i}: scene {name:?} names no oscillation and the cue names \
                             none either"
                        ),
                        None => format!("cue {i}: names no oscillation and no scene"),
                    })
                }
            }
            let beats = cue.transition.beats;
            if !beats.is_finite() || beats < 0.0 {
                return Err(format!(
                    "cue {i} ({:?}): transition beats must be finite and >= 0, got {beats}",
                    cue.label()
                ));
            }
            if beats > cue.length_beats {
                return Err(format!(
                    "cue {i} ({:?}): transition beats {beats} exceed length_beats {}",
                    cue.label(),
                    cue.length_beats
                ));
            }
        }

        for (i, trigger) in self.triggers.iter().enumerate() {
            match &trigger.on {
                TriggerOn::Note(note) if *note > 127 => {
                    return Err(format!("trigger {i} (note {note}): MIDI notes are 0..=127"))
                }
                TriggerOn::Cc(cc) if *cc > 127 => {
                    return Err(format!(
                        "trigger {i} (cc {cc}): MIDI controllers are 0..=127"
                    ))
                }
                TriggerOn::CcValue { cc, .. } if *cc > 127 => {
                    return Err(format!(
                        "trigger {i} (cc {cc}): MIDI controllers are 0..=127"
                    ))
                }
                TriggerOn::CcValue { cc, value } => {
                    if !value.is_finite() || !(0.0..=1.0).contains(value) {
                        return Err(format!(
                            "trigger {i} (cc {cc}): value must be finite and within 0..=1, \
                             got {value}"
                        ));
                    }
                }
                TriggerOn::Osc(path) => {
                    if !path.starts_with('/') {
                        return Err(format!(
                            "trigger {i} (osc {path:?}): an OSC address starts with '/'"
                        ));
                    }
                }
                TriggerOn::Audio(audio) => {
                    if !audio.threshold.is_finite() || !(0.0..=1.0).contains(&audio.threshold) {
                        return Err(format!(
                            "trigger {i} (audio): threshold must be finite and within 0..=1, \
                             got {}",
                            audio.threshold
                        ));
                    }
                }
                _ => {}
            }
            match &trigger.action {
                TriggerAction::Goto(target) => {
                    if self.resolve_cue(target).is_none() {
                        return Err(format!(
                            "trigger {i} (goto {}): target does not name a cue of this project",
                            describe_cue_ref(target)
                        ));
                    }
                }
                TriggerAction::Scene(name) => {
                    if self.scene(name).is_none() {
                        return Err(format!(
                            "trigger {i} (scene {name:?}): unknown scene of this project"
                        ));
                    }
                }
                TriggerAction::Param(param) => {
                    let registry = owb_params::table::registry();
                    let Some(spec) = registry.get(&param.id) else {
                        return Err(format!(
                            "trigger {i} (param {:?}): unknown parameter id",
                            param.id
                        ));
                    };
                    if spec.class == owb_params::ParamClass::Verb {
                        return Err(format!(
                            "trigger {i} (param {:?}): a host verb, not a value parameter",
                            param.id
                        ));
                    }
                    if let Some(value) = param.value {
                        if !value.is_finite() {
                            return Err(format!(
                                "trigger {i} (param {:?}): value must be finite, got {value}",
                                param.id
                            ));
                        }
                    }
                    if let Some([min, max]) = param.range {
                        if !(min.is_finite() && max.is_finite()) {
                            return Err(format!(
                                "trigger {i} (param {:?}): range must be finite, got [{min}, \
                                 {max}]",
                                param.id
                            ));
                        }
                        if min > max {
                            return Err(format!(
                                "trigger {i} (param {:?}): range [{min}, {max}] is empty",
                                param.id
                            ));
                        }
                    }
                }
                TriggerAction::Next
                | TriggerAction::Prev
                | TriggerAction::Hold
                | TriggerAction::Resume => {}
            }
        }
        // A recorded take is part of the document, so it is validated like one: ids that
        // name nothing, values the frame cannot use and an out-of-order track are errors the
        // writer names, never a silently dropped move.
        self.validate_automation()?;
        Ok(())
    }

    /// Every recorded move in force at `sample`: the last move of each id at or before it.
    ///
    /// Sample-and-hold, so a take's value is the one the performer last wrote — the same
    /// rule a CC drives. The walk runs from the end of the track down, so the first move it
    /// meets for an id is that id's latest one; a move past `sample` is skipped, which makes
    /// the read cost the tail rather than the whole take on a growing recording.
    pub fn automation_at(&self, sample: u64) -> BTreeMap<String, f64> {
        let mut values: BTreeMap<String, f64> = BTreeMap::new();
        for mv in self.automation.iter().rev() {
            if mv.sample > sample {
                continue;
            }
            values.entry(mv.id.clone()).or_insert(mv.value);
        }
        values
    }

    /// Replace the recorded track with `moves`, sorted into sample order (stable: equal
    /// samples keep the order they were handed over in) and validated like the document
    /// itself — an unknown id, a non-finite value or a verb id is refused and leaves the
    /// track untouched.
    pub fn replace_automation(&mut self, mut moves: Vec<AutoMove>) -> Result<(), String> {
        moves.sort_by_key(|mv| mv.sample);
        let previous = std::mem::replace(&mut self.automation, moves);
        match self.validate_automation() {
            Ok(()) => Ok(()),
            Err(err) => {
                self.automation = previous;
                Err(err)
            }
        }
    }

    /// The rules a recorded track must satisfy (`validate_rules` runs this too).
    fn validate_automation(&self) -> Result<(), String> {
        let registry = owb_params::table::registry();
        for (i, mv) in self.automation.iter().enumerate() {
            let Some(spec) = registry.get(&mv.id) else {
                return Err(format!(
                    "automation move {i}: unknown parameter id {:?}",
                    mv.id
                ));
            };
            if spec.class == owb_params::ParamClass::Verb {
                return Err(format!(
                    "automation move {i}: parameter {:?} is a host verb, not a value parameter",
                    mv.id
                ));
            }
            if !mv.value.is_finite() {
                return Err(format!(
                    "automation move {i} ({:?}): value must be finite, got {}",
                    mv.id, mv.value
                ));
            }
            if let Some(previous) = self.automation[..i].last() {
                if mv.sample < previous.sample {
                    return Err(format!(
                        "automation move {i} ({:?}): sample {} is before the previous move's \
                         {} — a recorded track is written in sample order",
                        mv.id, mv.sample, previous.sample
                    ));
                }
            }
        }
        Ok(())
    }

    /// Beats before cue `index` (`index` past the end gives the total).
    pub fn cue_start_beats(&self, index: usize) -> f64 {
        self.cues
            .iter()
            .take(index.min(self.cues.len()))
            .map(|cue| cue.length_beats)
            .sum()
    }

    /// Sum of every cue length.
    pub fn total_beats(&self) -> f64 {
        self.cues.iter().map(|cue| cue.length_beats).sum()
    }

    /// The render-grid beat a cue's first **settled** frame is taken at (issue #22): the
    /// midpoint of the frame containing `startBeat + transitionBeats`.
    ///
    /// A cue's transition window is its first beats ([`Project::locate`] keeps `outgoing`
    /// while `beat_in_cue < span`), so a `blend` / `morph` cue's literal first frame is the
    /// outgoing cue at amount 0; the first frame that shows the cue itself is the settled
    /// one. A `cut` cue's span is zero, so its settled beat is its start beat.
    ///
    /// The arithmetic mirrors `owb project render --out --beat`: the grid runs at
    /// `n / fs · bpm / 60` beats per frame, the target beat belongs to
    /// `floor(target / bpf)` (clamped to the last frame of [`total_beats`](Self::total_beats),
    /// with the CLI's whole-frame snap), and a frame is rendered at the midpoint of its
    /// span — so the result is the beat `plan.beat_of(plan.frame_of(start + span))` gives.
    /// A transition spanning the whole cue (`transitionBeats == lengthBeats`) has no
    /// settled beat inside it: the target is held half a frame inside the cue's end.
    pub fn cue_settled_beat(
        &self,
        cue_index: usize,
        n: u32,
        fs: f64,
        bpm: f64,
    ) -> Result<f64, String> {
        let cue = self
            .cues
            .get(cue_index)
            .ok_or_else(|| format!("project has no cue {cue_index}"))?;
        let bpf = f64::from(n) / fs * (bpm / 60.0);
        if !(bpf.is_finite() && bpf > 0.0) {
            return Err(format!("cue {cue_index}: beats per frame is {bpf}"));
        }
        let total = self.total_beats();
        if !(total.is_finite() && total > 0.0) {
            return Err(format!("project {:?} has no beats", self.name));
        }
        let start = self.cue_start_beats(cue_index);
        let end = start + cue.length_beats;
        let span = cue.transition.span_beats().max(0.0);
        let mut target = start + span;
        if target >= end {
            target = (end - 0.5 * bpf).max(start);
        }
        // The grid's frame count, with the CLI's whole-frame snap (`whole_frames`).
        let ratio = total / bpf;
        let nearest = ratio.round();
        let frames = if (ratio - nearest).abs() <= 1e-9 * ratio.max(1.0) {
            nearest as u64
        } else {
            ratio.ceil() as u64
        }
        .max(1);
        let raw = (target / bpf).floor();
        let frame = if !raw.is_finite() || raw <= 0.0 {
            0
        } else {
            (raw as u64).min(frames - 1)
        };
        let f0 = frame as f64 * bpf;
        let f1 = ((frame + 1) as f64 * bpf).min(total);
        Ok(if f1 > f0 { 0.5 * (f0 + f1) } else { f0 })
    }

    /// Where `beat` falls, wrapping when `loop` is on and holding the last cue otherwise.
    ///
    /// Local beats are measured from the **wrapped** timeline, so `frame_at(b + total)` is
    /// the same pose as `frame_at(b)` and a loop seam cannot jump. A negative beat clamps
    /// to 0. A cue's transition window is active while `beat_in_cue < transition beats`;
    /// at the exact end the progress is `1` and no outgoing cue is reported.
    pub fn locate(&self, beat: f64) -> CuePos {
        let count = self.cues.len();
        if count == 0 {
            return CuePos {
                cue_index: 0,
                beat_in_cue: 0.0,
                transition_progress: 1.0,
                incoming: 0,
                outgoing: None,
            };
        }
        let beat = if beat.is_nan() { 0.0 } else { beat.max(0.0) };
        let total = self.total_beats();
        let wraps = self.looping && total.is_finite() && total > 0.0;
        if !wraps && beat >= total {
            let last = count - 1;
            return CuePos {
                cue_index: last,
                beat_in_cue: self.cues[last].length_beats.max(0.0),
                transition_progress: 1.0,
                incoming: last,
                outgoing: None,
            };
        }
        let local = if wraps { beat.rem_euclid(total) } else { beat };
        let mut index = count - 1;
        let mut start = 0.0;
        for (i, cue) in self.cues.iter().enumerate() {
            if local < start + cue.length_beats {
                index = i;
                break;
            }
            start += cue.length_beats;
        }
        let cue = &self.cues[index];
        let start_i = self.cue_start_beats(index);
        let beat_in_cue = (local - start_i).max(0.0);
        let span = cue.transition.span_beats();
        let outgoing = if span > 0.0 && beat_in_cue < span {
            if index > 0 {
                Some(index - 1)
            } else if self.looping && count > 1 {
                Some(count - 1)
            } else {
                None
            }
        } else {
            None
        };
        let transition_progress = outgoing.map_or(1.0, |_| (beat_in_cue / span).clamp(0.0, 1.0));
        CuePos {
            cue_index: index,
            beat_in_cue,
            transition_progress,
            incoming: index,
            outgoing,
        }
    }

    /// The one frame budget every embedded oscillation scans to.
    ///
    /// A scan node's positive `n` parameter fixes its budget; `n = 0` (inherit the context)
    /// takes `settings.resolution`. Two oscillations that disagree cannot be blended, so
    /// that is a load error naming both.
    pub fn samples_per_frame(&self, registry: &Registry) -> Result<u32, String> {
        let mut common: Option<(u32, &str)> = None;
        for osc in &self.oscillations {
            let n = oscillation_samples_per_frame(osc, registry, self.settings.resolution)?;
            match common {
                None => common = Some((n, osc.name.as_str())),
                Some((first, first_name)) if first != n => {
                    return Err(format!(
                        "oscillation {:?} scans {n} samples per frame but oscillation \
                         {first_name:?} scans {first}; every oscillation in a project \
                         must share one frame length",
                        osc.name
                    ))
                }
                Some(_) => {}
            }
        }
        Ok(common.map_or(self.settings.resolution.max(1), |(n, _)| n))
    }
}

fn describe_cue_ref(target: &CueRef) -> String {
    match target {
        CueRef::Index(index) => format!("cue {index}"),
        CueRef::Name(name) => format!("cue {name:?}"),
    }
}

/// The scan node a graph would play, or the reason it cannot be played.
///
/// The played sink is the last node without an outgoing edge — the rule
/// [`Graph::compile`] uses — and it must be a `scan`.
fn scan_sink_index(graph: &Graph) -> Result<usize, String> {
    if graph.nodes.is_empty() {
        return Err("graph has no nodes".to_string());
    }
    let mut has_out = vec![false; graph.nodes.len()];
    for edge in &graph.edges {
        if edge.from.0 < has_out.len() {
            has_out[edge.from.0] = true;
        }
    }
    let sink = (0..graph.nodes.len())
        .rev()
        .find(|&i| !has_out[i])
        .unwrap_or(graph.nodes.len() - 1);
    let node = &graph.nodes[sink];
    if node.kind != "scan" {
        return Err(format!(
            "graph sink {:?} is a {:?} node, not a scan node",
            node.id, node.kind
        ));
    }
    Ok(sink)
}

/// Samples per frame one oscillation's scan node will emit.
///
/// `fallback` is the caller's budget for a scan node whose `n` parameter is 0 (the
/// `FrameCtx` budget). Errors name the oscillation and say why it cannot be played.
pub fn oscillation_samples_per_frame(
    osc: &Oscillation,
    registry: &Registry,
    fallback: u32,
) -> Result<u32, String> {
    let sink = scan_sink_index(&osc.graph).map_err(|err| {
        format!(
            "oscillation {:?}: {err}; the oscillation cannot be played",
            osc.name
        )
    })?;
    let node = &osc.graph.nodes[sink];
    let desc = registry.describe("scan").ok_or_else(|| {
        format!(
            "oscillation {:?}: the registry provides no `scan` module",
            osc.name
        )
    })?;
    let raw = node.params.first().copied();
    let parameter = desc.params.first().map_or(0.0, |spec| spec.resolve(raw));
    Ok(if parameter >= 1.0 {
        (parameter.round() as u32).max(1)
    } else {
        fallback.max(1)
    })
}

/// The on-disk wrapper: `format` plus a flattened [`Project`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectFile {
    pub format: String,
    #[serde(flatten)]
    pub project: Project,
}

/// Parse a `.owb` document (format check, then [`Project::validate`]).
pub fn parse_project(src: &str) -> Result<Project, String> {
    let file: ProjectFile =
        serde_json::from_str(src).map_err(|err| format!("project: cannot parse JSON: {err}"))?;
    if file.format != PROJECT_FORMAT {
        return Err(format!(
            "project: format {:?} is not {PROJECT_FORMAT:?}",
            file.format
        ));
    }
    file.project.validate()?;
    Ok(file.project)
}

/// Serialise a project as a `.owb` document (indented, validated first).
pub fn to_project_json(project: &Project) -> Result<String, String> {
    project.validate()?;
    let file = ProjectFile {
        format: PROJECT_FORMAT.to_string(),
        project: project.clone(),
    };
    serde_json::to_string_pretty(&file).map_err(|err| format!("project: cannot serialise: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ProjectEngine;
    use crate::motion::{MotionPreset, MotionSpec};
    use crate::osc::{MotionMode, OscMotion};
    use owb_graph::Node;

    fn graph(text: &str, n: f64) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit"));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![n]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));
        g
    }

    fn osc(name: &str) -> Oscillation {
        Oscillation::new(name, graph(name, 128.0))
    }

    #[test]
    fn cue_settled_beat_follows_the_render_grid() {
        // 1600 samples at 96 kHz, 120 bpm: one frame is 1/30 beat.
        let mut p = Project::new("settled");
        p.oscillations = vec![osc("a"), osc("b"), osc("c")];
        p.cues = vec![
            cue("a", 4.0, Transition::cut()),
            cue("b", 8.0, blend(2.0)),
            cue("c", 4.0, morph(4.0)),
        ];
        let n = 1600;
        let fs = 96_000.0;
        let bpm = 120.0;
        let bpf = 1.0 / 30.0;
        // A cut cue's settled beat is its start beat: frame 0's midpoint.
        let a = p.cue_settled_beat(0, n, fs, bpm).expect("cue 0");
        assert!((a - 0.5 * bpf).abs() < 1e-12, "cut settled beat {a}");
        // A blend cue: start 4 + span 2 = beat 6 -> frame 180 -> its midpoint.
        let b = p.cue_settled_beat(1, n, fs, bpm).expect("cue 1");
        assert!((b - 180.5 * bpf).abs() < 1e-12, "blend settled beat {b}");
        // A transition spanning the whole cue holds the target inside the cue: the last
        // frame of the set (frame 479) at beat 16.
        let c = p.cue_settled_beat(2, n, fs, bpm).expect("cue 2");
        assert!((c - 479.5 * bpf).abs() < 1e-12, "full-span beat {c}");
        assert_eq!(
            p.locate(c).cue_index,
            2,
            "the settled beat stays inside its own cue"
        );
        // A non-grid transition span still lands on the frame containing it.
        let mut q = p.clone();
        q.cues[1] = cue("b", 8.0, blend(2.02));
        let q1 = q.cue_settled_beat(1, n, fs, bpm).expect("cue 1");
        assert!((q1 - 180.5 * bpf).abs() < 1e-12, "off-grid span beat {q1}");
        assert!((q1 - 6.0).abs() < 0.02, "the frame containing 6.02: {q1}");
        // Past the last cue is an error, not a panic.
        assert!(p.cue_settled_beat(3, n, fs, bpm).is_err());
        assert!(p.cue_settled_beat(0, n, 0.0, bpm).is_err());
    }

    fn cue(name: &str, len: f64, transition: Transition) -> Cue {
        Cue::new(name, len, transition)
    }

    fn blend(beats: f64) -> Transition {
        Transition {
            kind: TransitionKind::Blend,
            beats,
            ease: Ease::Linear,
        }
    }

    fn morph(beats: f64) -> Transition {
        Transition {
            kind: TransitionKind::Morph,
            beats,
            ease: Ease::InOut,
        }
    }

    fn demo() -> Project {
        let mut p = Project::new("set-1");
        p.bpm = 128.0;
        p.looping = true;
        p.oscillations = vec![osc("intro"), osc("verse")];
        p.cues = vec![
            cue("intro", 16.0, Transition::cut()),
            cue("verse", 32.0, morph(4.0)),
        ];
        p.triggers = vec![
            Trigger::new(TriggerOn::Note(60), TriggerAction::Next),
            Trigger::new(TriggerOn::Cc(21), TriggerAction::Goto(CueRef::Index(0))),
            Trigger::new(
                TriggerOn::Note(61),
                TriggerAction::Goto(CueRef::Name("verse".into())),
            ),
            Trigger::new(TriggerOn::Cc(22), TriggerAction::Hold),
            Trigger::new(TriggerOn::Cc(23), TriggerAction::Resume),
        ];
        p
    }

    #[test]
    fn project_round_trips_through_json() {
        let project = demo();
        let json = to_project_json(&project).expect("the project serialises");
        assert!(json.contains("\"format\": \"owb.project/1\""));
        assert!(json.contains("\"action\": \"goto\""), "{json}");
        assert!(
            json.contains("\"cue\": 0"),
            "goto index stays a number: {json}"
        );
        assert!(
            json.contains("\"cue\": \"verse\""),
            "goto name stays a string: {json}"
        );
        let back = parse_project(&json).expect("to_project_json's own output parses");
        assert_eq!(back, project);
        assert_eq!(to_project_json(&back).unwrap(), json);
    }

    #[test]
    fn project_tap_modulators_round_trip_and_validate() {
        use crate::tap_mod::{TapFeature, TapModulator};

        let mut p = demo();
        p.tap_modulators = vec![
            TapModulator {
                target: "fit.margin".into(),
                feature: TapFeature::Low,
                amount: 0.5,
                offset: 0.25,
            },
            TapModulator {
                target: "xform.sx".into(),
                feature: TapFeature::Flux,
                amount: 1.0,
                offset: 0.0,
            },
        ];
        let json = to_project_json(&p).expect("the project serialises");
        assert!(json.contains("\"tap_modulators\""), "{json}");
        assert!(json.contains("\"feature\": \"low\""), "{json}");
        assert!(json.contains("\"feature\": \"flux\""), "{json}");
        let back = parse_project(&json).expect("the document parses back");
        assert_eq!(back, p, "the modulator list survives save/load");
        assert_eq!(to_project_json(&back).unwrap(), json);

        // An empty list writes no key: existing projects round-trip byte-identically.
        let json = to_project_json(&demo()).unwrap();
        assert!(!json.contains("tap_modulators"), "{json}");

        // An unknown target is a document error naming the project and the row.
        let mut bad = demo();
        bad.tap_modulators = vec![TapModulator {
            target: "nope.id".into(),
            feature: TapFeature::High,
            amount: 1.0,
            offset: 0.0,
        }];
        let err = bad.validate().expect_err("an unknown target is refused");
        assert!(err.contains("unknown parameter id \"nope.id\""), "{err}");
        assert!(err.contains("project \"set-1\""), "{err}");

        // A non-finite amount is refused too.
        let mut bad = demo();
        bad.tap_modulators = vec![TapModulator {
            target: "fit.margin".into(),
            feature: TapFeature::Low,
            amount: f64::NAN,
            offset: 0.0,
        }];
        assert!(bad.validate().is_err());
    }

    #[test]
    fn project_parses_the_design_document_example() {
        let src = r#"{
            "format": "owb.project/1",
            "name": "set-1",
            "bpm": 120.0,
            "meter": [4, 4],
            "clock": "internal",
            "loop": true,
            "settings": { "resolution": 512, "preview_resolution": 256 },
            "oscillations": [
                { "name": "intro", "graph": {
                    "nodes": [{"id": "t", "kind": "text", "params": [], "text": "A"},
                              {"id": "s", "kind": "scan", "params": []}],
                    "edges": [{"from": [0, 0], "to": [1, 0]}] } },
                { "name": "verse", "graph": {
                    "nodes": [{"id": "t", "kind": "text", "params": [], "text": "B"},
                              {"id": "s", "kind": "scan", "params": []}],
                    "edges": [{"from": [0, 0], "to": [1, 0]}] } }
            ],
            "cues": [
                { "oscillation": "intro", "length_beats": 16.0,
                  "transition": { "kind": "cut" } },
                { "oscillation": "verse", "length_beats": 32.0,
                  "transition": { "kind": "morph", "beats": 4.0, "ease": "in_out" } },
                { "oscillation": "intro", "length_beats": 16.0,
                  "transition": { "kind": "blend", "beats": 2.0, "ease": "linear" } }
            ],
            "triggers": [
                { "on": { "note": 60 }, "action": "next" },
                { "on": { "cc": 21 }, "action": "goto", "cue": 0 }
            ]
        }"#;
        let project = parse_project(src).expect("the documented example loads");
        assert_eq!(project.name, "set-1");
        assert!(project.looping);
        assert_eq!(project.cues.len(), 3);
        assert_eq!(project.cues[1].transition.kind, TransitionKind::Morph);
        assert_eq!(project.cues[1].transition.ease, Ease::InOut);
        assert_eq!(project.cues[2].transition.kind, TransitionKind::Blend);
        assert!(matches!(project.triggers[0].action, TriggerAction::Next));
        assert_eq!(
            project.triggers[1].action,
            TriggerAction::Goto(CueRef::Index(0))
        );
    }

    #[test]
    fn project_missing_optional_fields_take_documented_defaults() {
        let src = r#"{
            "format": "owb.project/1",
            "name": "bare",
            "oscillations": [
                { "name": "a", "graph": {
                    "nodes": [{"id": "t", "kind": "text", "params": [], "text": "A"},
                              {"id": "s", "kind": "scan", "params": []}],
                    "edges": [{"from": [0, 0], "to": [1, 0]}] } }
            ],
            "cues": [ { "oscillation": "a", "length_beats": 4.0 } ]
        }"#;
        let project = parse_project(src).expect("defaults fill in");
        assert_eq!(project.bpm, 120.0);
        assert_eq!(project.meter, [4, 4]);
        assert_eq!(project.clock, "internal");
        assert!(!project.looping);
        assert_eq!(project.settings, ProjectSettings::default());
        assert_eq!(project.settings.resolution, 512);
        assert_eq!(project.settings.preview_resolution, 256);
        assert_eq!(project.cues[0].transition, Transition::cut());
        assert!(project.cues[0].transition.is_cut());
        assert_eq!(project.triggers.len(), 0);
        assert_eq!(project.oscillations[0].motion, MotionSpec::default());
    }

    #[test]
    fn project_validation_errors_name_the_offending_item() {
        let mut p = demo();
        p.bpm = 400.0;
        assert!(p.validate().unwrap_err().contains("bpm"));
        p.bpm = f64::NAN;
        assert!(p.validate().unwrap_err().contains("bpm"));

        let mut p = demo();
        p.meter = [4, 0];
        assert!(p.validate().unwrap_err().contains("meter"));

        let mut p = demo();
        p.settings.resolution = 0;
        assert!(p.validate().unwrap_err().contains("settings.resolution"));

        let mut p = demo();
        p.settings.preview_resolution = 0;
        assert!(p
            .validate()
            .unwrap_err()
            .contains("settings.preview_resolution"));

        let mut p = demo();
        p.oscillations.push(osc("intro"));
        let err = p.validate().unwrap_err();
        assert!(err.contains("duplicate name"), "{err}");
        assert!(err.contains("intro"), "{err}");

        let mut p = demo();
        p.cues[0].length_beats = 0.0;
        let err = p.validate().unwrap_err();
        assert!(
            err.contains("cue 0") && err.contains("length_beats"),
            "{err}"
        );

        let mut p = demo();
        p.cues[1].oscillation = "chorus".into();
        let err = p.validate().unwrap_err();
        assert!(err.contains("cue 1") && err.contains("chorus"), "{err}");

        let mut p = demo();
        p.cues[1].transition.beats = -1.0;
        let err = p.validate().unwrap_err();
        assert!(err.contains("cue 1") && err.contains("beats"), "{err}");

        let mut p = demo();
        p.cues[1].transition.beats = 40.0;
        let err = p.validate().unwrap_err();
        assert!(err.contains("cue 1") && err.contains("exceed"), "{err}");

        // Even a cut's stored beats must stay inside the cue (the document rule; a
        // cut's window is zero regardless).
        let mut p = demo();
        p.cues[0].transition.beats = 100.0;
        let err = p.validate().unwrap_err();
        assert!(err.contains("cue 0") && err.contains("exceed"), "{err}");

        let mut p = demo();
        p.triggers[1].action = TriggerAction::Goto(CueRef::Index(9));
        let err = p.validate().unwrap_err();
        assert!(err.contains("trigger 1") && err.contains("cue 9"), "{err}");

        let mut p = demo();
        p.triggers[2].action = TriggerAction::Goto(CueRef::Name("chorus".into()));
        let err = p.validate().unwrap_err();
        assert!(err.contains("trigger 2") && err.contains("chorus"), "{err}");

        let mut p = demo();
        p.triggers[0].on = TriggerOn::Note(200);
        let err = p.validate().unwrap_err();
        assert!(err.contains("trigger 0") && err.contains("200"), "{err}");

        let mut p = demo();
        p.triggers[0].on = TriggerOn::Cc(128);
        assert!(p.validate().unwrap_err().contains("128"));

        let mut p = demo();
        p.cues.clear();
        assert!(p.validate().unwrap_err().contains("no cues"));

        // An embedded oscillation is validated through the same message.
        let mut p = demo();
        p.oscillations[0].profile = "nope".into();
        let err = p.validate().unwrap_err();
        assert!(err.contains("intro") && err.contains("nope"), "{err}");

        // The demo itself is valid.
        assert!(demo().validate().is_ok());
    }

    /// The in-memory draft (`project_new`): an empty project passes `validate_draft` and
    /// `ProjectEngine::new_draft` builds, while `validate`, `to_project_json` and
    /// `ProjectEngine::new` still refuse it — a `.owb` on disk needs a cue. The first
    /// cue builds through the edit API (the draft rule holds until a cue exists), and
    /// `frame_at` refuses an empty draft with a message instead of panicking.
    #[test]
    fn empty_project_is_a_draft_never_a_document() {
        let empty = Project::new("untitled");
        assert!(empty.validate().unwrap_err().contains("no cues"));
        empty.validate_draft().expect("an empty draft validates");
        assert!(to_project_json(&empty).unwrap_err().contains("no cues"));
        assert!(ProjectEngine::new(&empty).unwrap_err().contains("no cues"));
        let mut draft = ProjectEngine::new_draft(&empty).expect("the draft engine builds");
        let err = draft.frame_at(0.0).unwrap_err();
        assert!(err.contains("no cues"), "{err}");

        // The `+ OSC` batch on the draft: add the oscillation, then the cue that plays it.
        let mut p = Project::new("untitled");
        p.add_oscillation(osc("a"))
            .expect("an oscillation lands on the empty draft");
        let index = p
            .add_cue(None, cue("a", 4.0, Transition::cut()))
            .expect("the first cue appends to the empty draft");
        assert_eq!(index, 0);
        assert_eq!(p.total_beats(), 4.0);
        p.validate()
            .expect("a draft with one cue is a valid document");
        let mut engine = ProjectEngine::new(&p).expect("the filled draft compiles strictly");
        engine.frame_at(1.0).expect("the first cue renders");

        // A cue naming an oscillation the draft does not hold is still refused, and the
        // draft is left empty (nothing half-applied).
        let mut bad = Project::new("untitled");
        let err = bad
            .add_cue(None, cue("nope", 4.0, Transition::cut()))
            .unwrap_err();
        assert!(err.contains("nope"), "{err}");
        assert!(bad.cues.is_empty(), "a refused edit changes nothing");
    }

    /// SEQ → Rack → SEQ: `set_oscillation` replaces an oscillation in place under the
    /// same name — the cue keeps pointing at it and the slot order is unchanged. An
    /// unknown name and an invalid oscillation are refused and change nothing.
    #[test]
    fn set_oscillation_replaces_in_place_and_refuses_unknown_names() {
        let mut p = demo();
        let before: Vec<String> = p.oscillations.iter().map(|o| o.name.clone()).collect();
        let name = p.oscillations[0].name.clone();
        let cue_count = p.cues.len();
        let mut next = p.oscillations[0].clone();
        next.look.exposure = 5.5;
        let index = p
            .set_oscillation(next)
            .expect("an existing name is replaced in place");
        assert_eq!(index, 0);
        assert_eq!(p.oscillations[0].name, name);
        assert!((p.oscillations[0].look.exposure - 5.5).abs() < 1e-12);
        assert_eq!(
            p.oscillations
                .iter()
                .map(|o| o.name.clone())
                .collect::<Vec<_>>(),
            before,
            "slot order and names are unchanged"
        );
        assert_eq!(p.cues.len(), cue_count);
        p.validate().expect("the replaced document still validates");

        // Unknown name: refused, nothing changes.
        let mut stranger = p.oscillations[0].clone();
        stranger.name = "ghost".into();
        let err = p.set_oscillation(stranger).unwrap_err();
        assert!(err.contains("ghost"), "{err}");
        assert_eq!(p.oscillations.len(), before.len());
        assert!(!p.oscillations.iter().any(|o| o.name == "ghost"));

        // An invalid oscillation (unknown profile) is refused and the old one stays.
        let mut bad = p.oscillations[0].clone();
        bad.profile = "nope".into();
        let keep = p.oscillations[0].look.exposure;
        let err = p.set_oscillation(bad).unwrap_err();
        assert!(err.contains("nope"), "{err}");
        assert!((p.oscillations[0].look.exposure - keep).abs() < 1e-12);
    }

    #[test]
    fn project_trigger_json_rejects_unknown_actions_and_bad_shapes() {
        let base = r#"{"format":"owb.project/1","name":"p","cues":[{"oscillation":"a","length_beats":1.0}],"oscillations":[{"name":"a","graph":{"nodes":[{"id":"s","kind":"scan","params":[]}],"edges":[]}}],"triggers":[TRIGGER]}"#;
        let cases = [
            (
                r#"{"on":{"note":1},"action":"explode"}"#,
                "unknown trigger action",
            ),
            (r#"{"on":{"note":1},"action":"goto"}"#, "cue"),
            (
                r#"{"on":{"note":1},"action":"next","cue":0}"#,
                "does not take a cue",
            ),
            (r#"{"on":{"note":300},"action":"next"}"#, "300"),
        ];
        for (trigger, needle) in cases {
            let src = base.replace("TRIGGER", trigger);
            let err = parse_project(&src).expect_err("the trigger must be rejected");
            assert!(
                err.to_lowercase().contains(needle),
                "{trigger}: expected {needle:?} in {err}"
            );
        }
    }

    #[test]
    fn project_malformed_json_and_format_are_errors() {
        for src in ["", "{", "[]", "null", r#"{"format":"owb.project/1"}"#] {
            assert!(parse_project(src).is_err(), "{src:?} must fail");
        }
        let good = to_project_json(&demo()).unwrap();
        let err = parse_project(&good.replace("owb.project/1", "owb.project/2")).unwrap_err();
        assert!(
            err.contains("owb.project/2") && err.contains("owb.project/1"),
            "{err}"
        );
        let err = parse_project(&good.replace("\"format\": \"owb.project/1\",", "")).unwrap_err();
        assert!(err.contains("format"), "{err}");
        let err = parse_project(&good.replace("\"name\": \"set-1\",", "")).unwrap_err();
        assert!(err.contains("name"), "{err}");

        // Unknown enum values fail cleanly and name the offending token.
        let err =
            parse_project(&good.replace("\"kind\": \"morph\"", "\"kind\": \"wipe\"")).unwrap_err();
        assert!(err.contains("wipe"), "{err}");
        let err = parse_project(&good.replace("\"note\": 60", "\"pad\": 60")).unwrap_err();
        assert!(err.contains("pad"), "{err}");
    }

    /// Lengths 4, 8, 4: starts 0, 4, 12, total 16. Cue 0 blends in from the last cue when
    /// the project loops (a wrap), cue 1 blends over 2 beats, cue 2 morphs over 1.
    fn timing_project(looping: bool) -> Project {
        let mut p = Project::new("timing");
        p.looping = looping;
        p.oscillations = vec![osc("a"), osc("b")];
        p.cues = vec![
            cue("a", 4.0, blend(2.0)),
            cue("b", 8.0, blend(2.0)),
            cue("a", 4.0, morph(1.0)),
        ];
        p
    }

    #[test]
    fn project_timing_helpers_report_cue_starts_and_totals() {
        let p = timing_project(true);
        assert_eq!(p.cue_start_beats(0), 0.0);
        assert_eq!(p.cue_start_beats(1), 4.0);
        assert_eq!(p.cue_start_beats(2), 12.0);
        assert_eq!(p.cue_start_beats(3), 16.0);
        assert_eq!(p.cue_start_beats(99), 16.0);
        assert_eq!(p.total_beats(), 16.0);
    }

    #[test]
    fn project_locate_inside_a_cue_and_inside_a_transition() {
        let p = timing_project(false);

        let pos = p.locate(0.0);
        assert_eq!((pos.cue_index, pos.incoming), (0, 0));
        assert_eq!(pos.beat_in_cue, 0.0);
        // Cue 0 at the very start has no previous cue: its transition cannot run.
        assert_eq!(pos.transition_progress, 1.0);
        assert_eq!(pos.outgoing, None);

        let pos = p.locate(2.5);
        assert_eq!(pos.cue_index, 0);
        assert_eq!(pos.beat_in_cue, 2.5);
        assert_eq!(pos.transition_progress, 1.0);

        // Cue 1 starts at 4 with a 2-beat blend: 4.5 is a quarter of the way in.
        let pos = p.locate(4.5);
        assert_eq!(pos.cue_index, 1);
        assert_eq!(pos.beat_in_cue, 0.5);
        assert_eq!(pos.transition_progress, 0.25);
        assert_eq!(pos.outgoing, Some(0));
        assert!((pos.amount(Ease::Linear) - 0.25).abs() < 1e-12);

        // At the exact end of the window the transition is over.
        let pos = p.locate(6.0);
        assert_eq!(pos.cue_index, 1);
        assert_eq!(pos.transition_progress, 1.0);
        assert_eq!(pos.outgoing, None);

        // Cue 2 starts at 12 with a 1-beat morph using in_out easing.
        let pos = p.locate(12.5);
        assert_eq!(pos.cue_index, 2);
        assert_eq!(pos.outgoing, Some(1));
        assert!((pos.transition_progress - 0.5).abs() < 1e-12);
        assert!((pos.amount(Ease::InOut) - 0.5).abs() < 1e-12);
        let early = p.locate(12.1);
        assert!(early.amount(Ease::InOut) < 0.25, "ease-in must start slow");
    }

    #[test]
    fn project_locate_wraps_with_loop_and_holds_without() {
        let looping = timing_project(true);
        // Past the end wraps to cue 0 at the same phase as beat 0.
        let a = looping.locate(2.5);
        let b = looping.locate(18.5);
        assert_eq!(b.cue_index, 0);
        assert!((b.beat_in_cue - 2.5).abs() < 1e-12);
        assert_eq!(a, b);
        // The wrap into cue 0 applies cue 0's transition, with the last cue outgoing.
        let pos = looping.locate(16.5);
        assert_eq!(pos.cue_index, 0);
        assert_eq!(pos.outgoing, Some(2));
        assert!((pos.transition_progress - 0.25).abs() < 1e-12);

        let held = timing_project(false);
        let pos = held.locate(20.0);
        assert_eq!(pos.cue_index, 2);
        assert_eq!(pos.beat_in_cue, 4.0, "held last cue sits at its final beat");
        assert_eq!(pos.transition_progress, 1.0);
        assert_eq!(pos.outgoing, None);
        // Negative beats clamp to the start.
        let pos = held.locate(-3.0);
        assert_eq!((pos.cue_index, pos.beat_in_cue), (0, 0.0));
    }

    #[test]
    fn project_samples_per_frame_reads_the_scan_node() {
        let registry = Registry::builtin();
        // The demo's two oscillations both use scan n = 128.
        assert_eq!(demo().samples_per_frame(&registry).unwrap(), 128);

        // A scan with n = 0 inherits settings.resolution.
        let mut p = demo();
        p.settings.resolution = 400;
        for osc in &mut p.oscillations {
            osc.graph.nodes[2].params = vec![];
        }
        assert_eq!(p.samples_per_frame(&registry).unwrap(), 400);

        // Mixed budgets cannot be blended: the error names both oscillations.
        let mut p = demo();
        p.oscillations[1].graph.nodes[2].params = vec![256.0];
        let err = p.samples_per_frame(&registry).unwrap_err();
        assert!(err.contains("intro") && err.contains("verse"), "{err}");
        assert!(err.contains("128") && err.contains("256"), "{err}");

        // A graph whose sink is not a scan cannot be played, and the error says so.
        let mut p = demo();
        let mut g = Graph::new();
        let text = g.add_node(Node::new("t", "text").with_text("A"));
        let fit = g.add_node(Node::new("fit", "fit"));
        g.connect((text, 0), (fit, 0));
        p.oscillations[0].graph = g;
        let err = p.samples_per_frame(&registry).unwrap_err();
        assert!(
            err.contains("intro") && err.contains("not a scan node"),
            "{err}"
        );
    }

    // ------------------------------------------------------- scenes and triggers

    /// `demo()` plus two scenes, a cue that shows one, and a `scene` trigger.
    fn scene_project() -> Project {
        let mut p = demo();
        let mut intro = Scene::new("intro");
        intro.oscillation = Some("intro".into());
        intro.params.insert("look.exposure".into(), 0.6);
        intro.params.insert("warp.amount".into(), 0.25);
        intro.look = Some(OscLook {
            exposure: 2.0,
            ..OscLook::default()
        });
        intro.motion = Some(MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 3.0,
            amp: 0.2,
            phase: 0.0,
        }));
        p.scenes = vec![intro, Scene::new("silent")];
        p.cues[1] = cue("verse", 32.0, morph(4.0)).with_scene("intro");
        p.triggers.push(Trigger::new(
            TriggerOn::Cc(24),
            TriggerAction::Scene("intro".into()),
        ));
        p
    }

    #[test]
    fn project_scene_round_trips_through_json() {
        let project = scene_project();
        let json = to_project_json(&project).expect("the project serialises");
        assert!(json.contains("\"scenes\""), "{json}");
        assert!(json.contains("\"name\": \"intro\""), "{json}");
        assert!(json.contains("\"look.exposure\": 0.6"), "{json}");
        assert!(json.contains("\"scene\": \"intro\""), "{json}");
        assert!(json.contains("\"action\": \"scene\""), "{json}");
        let back = parse_project(&json).expect("to_project_json's own output parses");
        assert_eq!(back, project);
        assert_eq!(to_project_json(&back).unwrap(), json);

        // A scene with nothing but a name keeps every override absent, and the params map
        // keeps its (sorted) registry ids.
        let silent = &back.scenes[1];
        assert_eq!(silent, &Scene::new("silent"));
        let intro = &back.scenes[0];
        assert_eq!(intro.oscillation.as_deref(), Some("intro"));
        let ids: Vec<&str> = intro.params.keys().map(String::as_str).collect();
        assert_eq!(ids, ["look.exposure", "warp.amount"]);
        assert_eq!(intro.look.unwrap().exposure, 2.0);
        assert_eq!(intro.look.unwrap().bloom, OscLook::default().bloom);
        assert_eq!(intro.motion.clone().unwrap().preset, MotionPreset::Sway);
    }

    #[test]
    fn project_cue_scene_supplies_the_oscillation() {
        // A cue with no oscillation of its own takes the scene's.
        let mut p = demo();
        p.scenes = vec![{
            let mut scene = Scene::new("logo");
            scene.oscillation = Some("intro".into());
            scene
        }];
        p.cues[1] = Cue::new("", 32.0, morph(4.0)).with_scene("logo");
        // demo()'s goto-by-name trigger points at the "verse" cue we just replaced; drop it
        // so validation exercises the scene path under test and nothing else.
        p.triggers.retain(
            |t| !matches!(&t.action, TriggerAction::Goto(CueRef::Name(name)) if name == "verse"),
        );
        assert!(p.validate().is_ok(), "{:?}", p.validate());
        assert_eq!(
            p.cue_oscillation(&p.cues[1]).map(|osc| osc.name.as_str()),
            Some("intro")
        );
        // The same cue written with both keys keeps its own oscillation.
        p.cues[1].oscillation = "verse".into();
        assert_eq!(
            p.cue_oscillation(&p.cues[1]).map(|osc| osc.name.as_str()),
            Some("verse")
        );

        // A cue pointing at a scene that does not exist is an error naming both.
        let mut p = demo();
        p.cues[0].scene = Some("nope".into());
        let err = p.validate().unwrap_err();
        assert!(err.contains("cue 0") && err.contains("nope"), "{err}");

        // A scene whose own oscillation does not exist is caught first, naming the scene.
        let mut p = demo();
        let mut scene = Scene::new("intro");
        scene.oscillation = Some("ghost".into());
        p.scenes = vec![scene];
        let err = p.validate().unwrap_err();
        assert!(err.contains("scene 0") && err.contains("ghost"), "{err}");

        // A cue with neither key has nothing to show.
        let mut p = demo();
        p.cues[1].oscillation = String::new();
        let err = p.validate().unwrap_err();
        assert!(
            err.contains("cue 1") && err.contains("no oscillation"),
            "{err}"
        );

        // A scene that names no oscillation cannot rescue such a cue.
        let mut p = demo();
        p.scenes = vec![Scene::new("silent")];
        p.cues[1] = Cue::new("", 32.0, morph(4.0)).with_scene("silent");
        let err = p.validate().unwrap_err();
        assert!(
            err.contains("cue 1") && err.contains("silent") && err.contains("names no oscillation"),
            "{err}"
        );
    }

    #[test]
    fn project_scene_validation_errors_name_the_scene_and_id() {
        assert!(scene_project().validate().is_ok());

        let mut p = scene_project();
        p.scenes[0].name = "  ".into();
        let err = p.validate().unwrap_err();
        assert!(err.contains("scene 0") && err.contains("name"), "{err}");

        let mut p = scene_project();
        p.scenes[1].name = "intro".into(); // already scene 0's name
        let err = p.validate().unwrap_err();
        assert!(
            err.contains("duplicate name") && err.contains("intro"),
            "{err}"
        );

        // An unknown registry id is a document error naming the scene and the id.
        let mut p = scene_project();
        p.scenes[0].params.insert("nope.id".into(), 1.0);
        let err = p.validate().unwrap_err();
        assert!(err.contains("scene 0") && err.contains("nope.id"), "{err}");
        assert!(err.contains("unknown parameter id"), "{err}");

        let mut p = scene_project();
        p.scenes[0].params.insert("look.exposure".into(), f64::NAN);
        let err = p.validate().unwrap_err();
        assert!(
            err.contains("look.exposure") && err.contains("finite"),
            "{err}"
        );

        // A host verb is a registry id but not a value a scene may set.
        let mut p = scene_project();
        p.scenes[0].params.insert("show.next".into(), 1.0);
        let err = p.validate().unwrap_err();
        assert!(err.contains("show.next") && err.contains("verb"), "{err}");

        let mut p = scene_project();
        p.scenes[0].look = Some(OscLook {
            exposure: f64::INFINITY,
            ..OscLook::default()
        });
        let err = p.validate().unwrap_err();
        assert!(
            err.contains("scene 0") && err.contains("look.exposure"),
            "{err}"
        );

        let mut p = scene_project();
        p.scenes[0].motion = Some(MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 0.0,
            amp: 0.1,
            phase: 0.0,
        }));
        let err = p.validate().unwrap_err();
        assert!(
            err.contains("scene 0") && err.contains("period_beats"),
            "{err}"
        );
    }

    #[test]
    fn trigger_source_wire_forms_are_flat_and_additive() {
        for (on, wire) in [
            (TriggerOn::Note(60), r#"{"note":60}"#),
            (TriggerOn::Cc(21), r#"{"cc":21}"#),
            (
                TriggerOn::CcValue { cc: 21, value: 0.5 },
                r#"{"cc":21,"value":0.5}"#,
            ),
            (
                TriggerOn::Osc("/owb/session/next".into()),
                r#"{"osc":"/owb/session/next"}"#,
            ),
            (
                TriggerOn::Audio(AudioTrigger {
                    kind: AudioKind::Onset,
                    band: Some(AudioBand::Low),
                    threshold: 0.6,
                }),
                r#"{"audio":{"kind":"onset","band":"low","threshold":0.6}}"#,
            ),
        ] {
            let json = serde_json::to_string(&on).expect("a trigger source serialises");
            assert_eq!(json, wire);
            let back: TriggerOn = serde_json::from_str(&json).expect("the wire form parses back");
            assert_eq!(back, on);
        }

        // The absent audio parts take their documented defaults.
        let bare: TriggerOn = serde_json::from_str(r#"{"audio":{}}"#).unwrap();
        assert_eq!(bare, TriggerOn::Audio(AudioTrigger::default()));
        assert_eq!(AudioTrigger::default().kind, AudioKind::Onset);
        assert_eq!(AudioTrigger::default().band, None);
        assert_eq!(AudioTrigger::default().threshold, 0.5);
    }

    #[test]
    fn trigger_action_wire_forms_round_trip() {
        let scene = Trigger::new(TriggerOn::Note(36), TriggerAction::Scene("intro".into()))
            .with_quantise(Quantise::NextBar);
        assert_eq!(
            serde_json::to_string(&scene).unwrap(),
            r#"{"on":{"note":36},"action":"scene","scene":"intro","quantise":"next_bar"}"#
        );

        let param = Trigger::new(
            TriggerOn::CcValue { cc: 21, value: 0.5 },
            TriggerAction::Param(ParamAction {
                id: "warp.amount".into(),
                value: Some(0.25),
                range: Some([0.0, 1.0]),
                curve: ParamCurve::Linear,
            }),
        );
        assert_eq!(
            serde_json::to_string(&param).unwrap(),
            concat!(
                r#"{"on":{"cc":21,"value":0.5},"action":"param","id":"warp.amount","#,
                r#""value":0.25,"range":[0.0,1.0],"curve":"linear"}"#
            )
        );

        // A bare param row writes its id and curve and nothing else.
        let bare = Trigger::new(
            TriggerOn::Osc("/owb/param/xform.sx".into()),
            TriggerAction::Param(ParamAction::new("xform.sx")),
        );
        assert_eq!(
            serde_json::to_string(&bare).unwrap(),
            r#"{"on":{"osc":"/owb/param/xform.sx"},"action":"param","id":"xform.sx","curve":"linear"}"#
        );

        // The old rows are byte-for-byte what they always were: no quantise, no nulls.
        assert_eq!(
            serde_json::to_string(&Trigger::new(TriggerOn::Note(60), TriggerAction::Next)).unwrap(),
            r#"{"on":{"note":60},"action":"next"}"#
        );
        assert_eq!(
            serde_json::to_string(&Trigger::new(
                TriggerOn::Cc(21),
                TriggerAction::Goto(CueRef::Index(0))
            ))
            .unwrap(),
            r#"{"on":{"cc":21},"action":"goto","cue":0}"#
        );

        // Every action × quantise survives a full project round trip.
        let mut p = demo();
        p.scenes = vec![Scene::new("intro")];
        p.triggers = vec![
            scene,
            param,
            bare,
            Trigger::new(TriggerOn::Note(62), TriggerAction::Prev)
                .with_quantise(Quantise::NextBeat),
            Trigger::new(TriggerOn::Note(63), TriggerAction::Hold).with_quantise(Quantise::Now),
            Trigger::new(TriggerOn::Note(64), TriggerAction::Resume),
        ];
        let json = to_project_json(&p).expect("the project serialises");
        assert!(json.contains("\"quantise\": \"next_bar\""), "{json}");
        assert!(json.contains("\"quantise\": \"next_beat\""), "{json}");
        assert!(json.contains("\"quantise\": \"now\""), "{json}");
        let back = parse_project(&json).expect("the document parses");
        assert_eq!(back, p);
        assert_eq!(to_project_json(&back).unwrap(), json);
        assert_eq!(back.triggers[0].quantise, Some(Quantise::NextBar));
        assert_eq!(back.triggers[5].quantise, None);
    }

    #[test]
    fn trigger_action_validation_names_the_trigger() {
        // An unknown scene is an error naming the trigger and the scene.
        let mut p = demo();
        p.triggers.push(Trigger::new(
            TriggerOn::Note(70),
            TriggerAction::Scene("ghost".into()),
        ));
        let err = p.validate().unwrap_err();
        assert!(err.contains("trigger 5") && err.contains("ghost"), "{err}");

        // An unknown parameter id, a non-finite value, an empty range and a verb id.
        let mut p = demo();
        p.triggers.push(Trigger::new(
            TriggerOn::Note(70),
            TriggerAction::Param(ParamAction::new("nope.id")),
        ));
        let err = p.validate().unwrap_err();
        assert!(
            err.contains("trigger 5") && err.contains("nope.id"),
            "{err}"
        );

        let mut p = demo();
        p.triggers.push(Trigger::new(
            TriggerOn::Note(70),
            TriggerAction::Param(ParamAction {
                id: "warp.amount".into(),
                value: Some(f64::NAN),
                range: None,
                curve: ParamCurve::Linear,
            }),
        ));
        let err = p.validate().unwrap_err();
        assert!(
            err.contains("warp.amount") && err.contains("finite"),
            "{err}"
        );

        let mut p = demo();
        p.triggers.push(Trigger::new(
            TriggerOn::Note(70),
            TriggerAction::Param(ParamAction {
                id: "warp.amount".into(),
                value: None,
                range: Some([2.0, 1.0]),
                curve: ParamCurve::Linear,
            }),
        ));
        let err = p.validate().unwrap_err();
        assert!(err.contains("range") && err.contains("empty"), "{err}");

        let mut p = demo();
        p.triggers.push(Trigger::new(
            TriggerOn::Note(70),
            TriggerAction::Param(ParamAction::new("show.scene")),
        ));
        let err = p.validate().unwrap_err();
        assert!(err.contains("show.scene") && err.contains("verb"), "{err}");

        // A source's own numbers are checked: CC thresholds, OSC addresses, audio limits.
        let mut p = demo();
        p.triggers[0].on = TriggerOn::CcValue { cc: 22, value: 1.5 };
        let err = p.validate().unwrap_err();
        assert!(err.contains("trigger 0") && err.contains("0..=1"), "{err}");

        let mut p = demo();
        p.triggers[0].on = TriggerOn::CcValue {
            cc: 200,
            value: 0.5,
        };
        let err = p.validate().unwrap_err();
        assert!(err.contains("200"), "{err}");

        let mut p = demo();
        p.triggers[0].on = TriggerOn::Osc("owb/session/next".into());
        let err = p.validate().unwrap_err();
        assert!(err.contains("trigger 0") && err.contains("'/'"), "{err}");

        let mut p = demo();
        p.triggers[0].on = TriggerOn::Audio(AudioTrigger {
            kind: AudioKind::Level,
            band: Some(AudioBand::High),
            threshold: -0.1,
        });
        let err = p.validate().unwrap_err();
        assert!(
            err.contains("trigger 0") && err.contains("threshold"),
            "{err}"
        );
    }

    #[test]
    fn project_trigger_json_rejects_bad_new_shapes() {
        let base = r#"{"format":"owb.project/1","name":"p","cues":[{"oscillation":"a","length_beats":1.0}],"oscillations":[{"name":"a","graph":{"nodes":[{"id":"s","kind":"scan","params":[]}],"edges":[]}}],"triggers":[TRIGGER]}"#;
        let cases = [
            (
                r#"{"on":{"note":1},"action":"scene"}"#,
                "missing field `scene`",
            ),
            (
                r#"{"on":{"note":1},"action":"param"}"#,
                "missing field `id`",
            ),
            (
                r#"{"on":{"note":1},"action":"scene","scene":"a","id":"x"}"#,
                r#"does not take "id""#,
            ),
            (
                r#"{"on":{"note":1},"action":"next","id":"x"}"#,
                r#"does not take "id""#,
            ),
            (
                r#"{"on":{"note":1},"action":"next","quantise":"soon"}"#,
                "soon",
            ),
            (
                r#"{"on":{"note":1},"action":"param","id":"warp.amount","range":[0.0]}"#,
                "array of length 2",
            ),
            (
                r#"{"on":{"note":1,"cc":2},"action":"next"}"#,
                "more than one",
            ),
            (r#"{"on":{},"action":"next"}"#, "expected one of"),
            (
                r#"{"on":{"note":1,"value":0.5},"action":"next"}"#,
                "does not take a value",
            ),
            (
                r#"{"on":{"audio":{"kind":"boom"}},"action":"next"}"#,
                "boom",
            ),
            (r#"{"on":{"pad":60},"action":"next"}"#, "pad"),
        ];
        for (trigger, needle) in cases {
            let src = base.replace("TRIGGER", trigger);
            let err = parse_project(&src).expect_err("the trigger must be rejected");
            assert!(
                err.to_lowercase().contains(needle),
                "{trigger}: expected {needle:?} in {err}"
            );
        }
    }

    /// An `.owb` written before scenes and the extended trigger table: it parses to the
    /// project it always did, re-serialises with no new key, and renders the same frame
    /// bits — the backwards-compatibility gate for this item.
    const OLD_OWB: &str = r#"{
        "format": "owb.project/1",
        "name": "old-set",
        "bpm": 126.0,
        "meter": [4, 4],
        "clock": "internal",
        "loop": false,
        "settings": { "resolution": 256, "preview_resolution": 128 },
        "oscillations": [
            { "name": "a", "graph": {
                "nodes": [{"id": "t", "kind": "text", "params": [], "text": "A"},
                          {"id": "f", "kind": "fit", "params": []},
                          {"id": "s", "kind": "scan", "params": []}],
                "edges": [{"from": [0, 0], "to": [1, 0]}, {"from": [1, 0], "to": [2, 0]}] } },
            { "name": "b", "graph": {
                "nodes": [{"id": "t", "kind": "text", "params": [], "text": "B"},
                          {"id": "f", "kind": "fit", "params": []},
                          {"id": "s", "kind": "scan", "params": []}],
                "edges": [{"from": [0, 0], "to": [1, 0]}, {"from": [1, 0], "to": [2, 0]}] } }
        ],
        "cues": [
            { "oscillation": "a", "length_beats": 4.0, "transition": { "kind": "cut" } },
            { "oscillation": "b", "length_beats": 4.0,
              "transition": { "kind": "blend", "beats": 1.0, "ease": "linear" } }
        ],
        "triggers": [
            { "on": { "note": 60 }, "action": "next" },
            { "on": { "cc": 21 }, "action": "goto", "cue": 0 }
        ]
    }"#;

    #[test]
    fn project_old_document_parses_and_renders_byte_identically() {
        let project = parse_project(OLD_OWB).expect("an old document still parses");
        assert!(project.scenes.is_empty());
        assert!(project.cues.iter().all(|cue| cue.scene.is_none()));
        assert!(project
            .triggers
            .iter()
            .all(|trigger| trigger.quantise.is_none()));
        assert_eq!(project.triggers[0].on, TriggerOn::Note(60));
        assert_eq!(project.triggers[0].action, TriggerAction::Next);
        assert_eq!(project.triggers[1].on, TriggerOn::Cc(21));
        assert_eq!(
            project.triggers[1].action,
            TriggerAction::Goto(CueRef::Index(0))
        );

        // Saving an old project adds nothing: no `scenes`, no `scene`, no `quantise`, and
        // no `null` standing in for an absent optional field.
        let json = to_project_json(&project).expect("the old project serialises");
        for absent in [
            "scenes",
            "\"scene\"",
            "quantise",
            "null",
            "audio",
            "\"osc\"",
        ] {
            assert!(!json.contains(absent), "{absent:?} leaked into {json}");
        }
        let back = parse_project(&json).expect("the saved document parses");
        assert_eq!(back, project);

        // Rendering is byte-identical: the engine answers the same f64 bits before and
        // after the save/load cycle, transitions included.
        let mut before = ProjectEngine::new(&project).expect("the old project compiles");
        let mut after = ProjectEngine::new(&back).expect("the re-read project compiles");
        for beat in [0.0, 1.5, 4.5, 6.0, 7.999] {
            let a = before.frame_at(beat).expect("the engine answers any beat");
            let b = after.frame_at(beat).expect("the engine answers any beat");
            assert_eq!(a.xy.len(), b.xy.len(), "beat {beat}");
            for (x, y) in a.xy.iter().zip(&b.xy) {
                assert_eq!(x.to_bits(), y.to_bits(), "beat {beat}: frame bits differ");
            }
            let (za, zb) = (a.z.as_ref(), b.z.as_ref());
            assert_eq!(
                za.is_some(),
                zb.is_some(),
                "beat {beat}: z channel presence"
            );
            if let (Some(za), Some(zb)) = (za, zb) {
                for (x, y) in za.iter().zip(zb) {
                    assert_eq!(x.to_bits(), y.to_bits(), "beat {beat}: z bits differ");
                }
            }
        }

        // The new keys are inert: spelled out empty / null, the same document is the same
        // project and renders the same frames.
        let spelled_out = OLD_OWB
            .replace("\"cues\": [", "\"scenes\": [],\n        \"cues\": [")
            .replace(
                "{ \"oscillation\": \"b\", \"length_beats\": 4.0,",
                "{ \"oscillation\": \"b\", \"scene\": null, \"length_beats\": 4.0,",
            )
            .replace(
                "{ \"on\": { \"cc\": 21 }, \"action\": \"goto\", \"cue\": 0 }",
                "{ \"on\": { \"cc\": 21 }, \"action\": \"goto\", \"cue\": 0, \"quantise\": null }",
            );
        let explicit = parse_project(&spelled_out).expect("empty new keys parse");
        assert_eq!(explicit, project);
        let mut third = ProjectEngine::new(&explicit).expect("the explicit project compiles");
        for beat in [0.0, 4.5, 7.999] {
            let a = before.frame_at(beat).unwrap();
            let c = third.frame_at(beat).unwrap();
            for (x, y) in a.xy.iter().zip(&c.xy) {
                assert_eq!(
                    x.to_bits(),
                    y.to_bits(),
                    "beat {beat}: empty keys changed the frame"
                );
            }
        }
    }

    #[test]
    fn project_inline_oscillations_carry_the_mix_block() {
        use crate::osc::{MixLaw, OscMix};

        // No mix: the project serialises without any `mix` key.
        let project = demo();
        let json = to_project_json(&project).expect("the project serialises");
        assert!(
            !json.contains("\"mix\""),
            "a project without mixer blocks writes no mix key: {json}"
        );
        assert_eq!(
            to_project_json(&parse_project(&json).unwrap()).unwrap(),
            json
        );

        // An inline oscillation carries the same block as a standalone `.osc`.
        let mut project = demo();
        project.oscillations[0].mix = Some(OscMix {
            source: MixSource::File,
            path: Some("bed.wav".into()),
            law: MixLaw::EqualPower,
            gain_a: 0.0,
            gain_b: -1.9,
            xfade: 0.25,
            mute: true,
            ..OscMix::default()
        });
        let json = to_project_json(&project).expect("the mixed project serialises");
        assert!(json.contains("\"mix\""), "{json}");
        assert!(json.contains("\"source\": \"file\""), "{json}");
        assert!(json.contains("\"path\": \"bed.wav\""), "{json}");
        assert!(json.contains("\"law\": \"equal_power\""), "{json}");
        assert!(json.contains("\"mute\": true"), "{json}");
        let back = parse_project(&json).expect("the mixed project parses");
        assert_eq!(back.oscillations[0].mix, project.oscillations[0].mix);
        assert_eq!(back, project);
        assert_eq!(to_project_json(&back).unwrap(), json);

        // Validation reaches the inline block and names the oscillation.
        let mut bad = project.clone();
        bad.oscillations[0].mix.as_mut().unwrap().xfade = 1.5;
        let err = bad.validate().expect_err("an out-of-range xfade must fail");
        assert!(
            err.contains(&format!("oscillation {:?}", bad.oscillations[0].name)),
            "{err}"
        );
        assert!(err.contains("mix.xfade"), "{err}");

        // The notes: one stream line and one mute line per oscillation, in document order.
        let mut notes = bad.clone();
        notes.oscillations[0].mix.as_mut().unwrap().xfade = 0.25;
        notes.oscillations[0].mix.as_mut().unwrap().source = MixSource::Stream;
        notes.oscillations[0].mix.as_mut().unwrap().path = None;
        let lines = notes.mix_notes();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].starts_with("project: oscillation \"")
                && lines[0].ends_with("mix source \"stream\" is Rack-only — channel B silent"),
            "{lines:?}"
        );
        assert_eq!(
            lines[1],
            format!(
                "note: oscillation {:?} mix mute on — output silent",
                notes.oscillations[0].name
            )
        );
        assert!(
            demo().mix_notes().is_empty(),
            "an unmixed project has no notes"
        );
    }

    #[test]
    fn project_appearance_at_returns_the_scene_look_of_the_cue_that_owns_the_beat() {
        // `scene_project()`: cue 0 is `intro` (16 beats, cut, no scene); cue 1 is `verse`
        // (32 beats, 4-beat morph in) carrying scene `intro`, whose look sets exposure 2.0
        // and whose oscillation is `intro` (the cue's own `verse` wins).
        let p = scene_project();
        let intro_look = p.scenes[0].look.expect("the fixture scene sets a look");

        // Cue 0 has no scene: no override, the cue's own oscillation.
        let (look, osc) = p.appearance_at(0.0);
        assert!(look.is_none());
        assert_eq!(osc, "intro");
        let (look, osc) = p.appearance_at(15.9);
        assert!(look.is_none());
        assert_eq!(osc, "intro");

        // Cue 1 owns beats 16..48, including its 4-beat morph window (incoming cue).
        for beat in [16.0, 17.0, 18.0, 47.999] {
            let (look, osc) = p.appearance_at(beat);
            assert_eq!(
                look.map(|l| l.exposure),
                Some(intro_look.exposure),
                "{beat}"
            );
            assert_eq!(osc, "verse", "beat {beat}: the cue's own oscillation wins");
        }
        // A beat past the end (loop off) holds the last cue.
        let mut held = scene_project();
        held.looping = false;
        let (look, osc) = held.appearance_at(100.0);
        assert_eq!(look.map(|l| l.exposure), Some(intro_look.exposure));
        assert_eq!(osc, "verse");
        // A garbage beat clamps to the start like `locate`.
        let (look, osc) = p.appearance_at(f64::NAN);
        assert!(look.is_none());
        assert_eq!(osc, "intro");
        let (look, osc) = p.appearance_at(-4.0);
        assert!(look.is_none());
        assert_eq!(osc, "intro");

        // A cue that names only a scene takes the scene's oscillation and look.
        let mut p = scene_project();
        p.cues[1] = Cue::new("", 32.0, morph(4.0)).with_scene("intro");
        p.triggers.retain(
            |t| !matches!(&t.action, TriggerAction::Goto(CueRef::Name(name)) if name == "verse"),
        );
        assert!(p.validate().is_ok(), "{:?}", p.validate());
        let (look, osc) = p.appearance_at(20.0);
        assert_eq!(look.map(|l| l.exposure), Some(intro_look.exposure));
        assert_eq!(osc, "intro", "the scene supplies the oscillation");

        // A scene with no look (and a cue with no scene at all) answer `None`.
        let mut p = scene_project();
        p.scenes[0].look = None;
        let (look, osc) = p.appearance_at(20.0);
        assert!(look.is_none());
        assert_eq!(osc, "verse");
        let demo = demo();
        let (look, osc) = demo.appearance_at(1.0);
        assert!(look.is_none());
        assert_eq!(osc, "intro");
        let (look, osc) = demo.appearance_at(20.0);
        assert!(look.is_none());
        assert_eq!(osc, "verse");

        // A project with no cues is total: (None, "").
        let mut empty = Project::new("empty");
        empty.cues.clear();
        assert_eq!(empty.appearance_at(0.0), (None, ""));
    }

    #[test]
    fn project_inline_oscillations_carry_cc_bindings() {
        use crate::cc::CcBinding;

        // No bindings: the project serialises without any `cc_bindings` key.
        let project = demo();
        let json = to_project_json(&project).expect("the project serialises");
        assert!(
            !json.contains("\"cc_bindings\""),
            "a project without CC bindings writes no key: {json}"
        );
        assert_eq!(
            to_project_json(&parse_project(&json).unwrap()).unwrap(),
            json
        );

        // An inline oscillation carries the same binding array as a standalone `.osc`.
        let mut project = demo();
        project.oscillations[0].cc_bindings = vec![
            CcBinding::new(74, "xform.tx"),
            CcBinding::new(1, "mix.xfade"),
        ];
        let json = to_project_json(&project).expect("the bound project serialises");
        assert!(json.contains("\"cc_bindings\""), "{json}");
        assert!(json.contains("\"cc\": 74"), "{json}");
        assert!(json.contains("\"param_id\": \"xform.tx\""), "{json}");
        let back = parse_project(&json).expect("its own output parses");
        assert_eq!(
            back.oscillations[0].cc_bindings,
            project.oscillations[0].cc_bindings
        );
        assert_eq!(back, project);
        assert_eq!(to_project_json(&back).unwrap(), json);

        // Validation reaches the inline bindings and names the oscillation.
        let mut bad = project.clone();
        bad.oscillations[0]
            .cc_bindings
            .push(CcBinding::new(21, "xform.ty"));
        let err = bad
            .validate()
            .expect_err("a mixer-reserved CC must fail project validation");
        assert!(
            err.contains(&format!("oscillation {:?}", bad.oscillations[0].name)),
            "{err}"
        );
        assert!(err.contains("reserved"), "{err}");
        assert!(err.contains("mixer"), "{err}");
    }
    // ---- recorded control track (issue #24) -------------------------------------------

    #[test]
    fn automation_sample_maps_a_beat_onto_the_show_grid() {
        // The grid is the live transport's 96 kHz stream: at 120 bpm one beat is 0.5 s, so
        // 48 000 samples, and a 128-sample frame of the engine tests is 0.4 ms.
        assert_eq!(automation_sample(1.0, 120.0), 48_000);
        assert_eq!(automation_sample(1.0, 60.0), 96_000);
        assert_eq!(automation_sample(0.5, 120.0), 24_000);
        // A degenerate position resolves to the top of the track instead of panicking.
        assert_eq!(automation_sample(0.0, 120.0), 0);
        assert_eq!(automation_sample(-1.0, 120.0), 0);
        assert_eq!(automation_sample(f64::NAN, 120.0), 0);
        assert_eq!(automation_sample(f64::INFINITY, 120.0), 0);
        assert_eq!(automation_sample(1.0, 0.0), 0);
        assert_eq!(automation_sample(1.0, f64::NAN), 0);
    }

    #[test]
    fn a_recorded_take_is_sample_and_hold_per_id() {
        let mut p = demo();
        p.automation = vec![
            AutoMove::new(0, "warp.amount", 0.0),
            AutoMove::new(4_800, "warp.amount", 0.5),
            AutoMove::new(4_800, "xform.tx", 0.25),
            AutoMove::new(9_600, "warp.amount", 1.0),
        ];
        p.validate().expect("a sorted take is valid");

        let at = |sample| p.automation_at(sample);
        assert!(at(0).is_empty() || at(0).get("warp.amount") == Some(&0.0));
        // The walk is inclusive and last-wins: at its own sample a move is already in force.
        assert_eq!(
            at(0).get("warp.amount").copied(),
            Some(0.0),
            "a move at sample 0 is in force at 0"
        );
        assert_eq!(at(4_799).get("warp.amount").copied(), Some(0.0), "held");
        assert_eq!(at(4_800).get("warp.amount").copied(), Some(0.5));
        assert_eq!(at(4_800).get("xform.tx").copied(), Some(0.25));
        assert_eq!(at(9_600).get("warp.amount").copied(), Some(1.0));
        assert_eq!(at(u64::MAX).get("xform.tx").copied(), Some(0.25), "held");
        assert_eq!(at(200).len(), 1, "only ids the take has touched");
    }

    #[test]
    fn a_take_round_trips_and_an_empty_one_writes_no_key() {
        let project = demo();
        let json = to_project_json(&project).expect("serialises");
        assert!(
            !json.contains("automation"),
            "a project with no take is byte-identical to one written before the field: {json}"
        );

        let mut with_take = project.clone();
        with_take.automation = vec![
            AutoMove::new(0, "warp.amount", 0.25),
            AutoMove::new(48_000, "xform.tx", -0.4),
        ];
        let json = to_project_json(&with_take).expect("serialises");
        assert!(json.contains("\"automation\""), "{json}");
        let back = parse_project(&json).expect("its own output parses");
        assert_eq!(back.automation, with_take.automation);
        assert_eq!(back, with_take);
        assert_eq!(
            to_project_json(&back).unwrap(),
            json,
            "the round trip is stable"
        );

        // An older document (no key at all) still parses, with an empty track.
        let legacy = json.replace("\"automation\"", "\"automation_retired\"");
        let back = parse_project(&legacy).expect("an older document still parses");
        assert!(back.automation.is_empty());
    }

    #[test]
    fn replace_automation_sorts_the_take_and_refuses_a_bad_move() {
        let mut p = demo();
        p.replace_automation(vec![
            AutoMove::new(96, "warp.amount", 1.0),
            AutoMove::new(48, "warp.amount", 0.5),
        ])
        .expect("an out-of-order take is sorted, not refused");
        let samples: Vec<u64> = p.automation.iter().map(|mv| mv.sample).collect();
        assert_eq!(samples, vec![48, 96], "the write path sorts by sample");

        let err = p
            .replace_automation(vec![AutoMove::new(0, "nope.nope", 1.0)])
            .expect_err("an unknown id is a document error");
        assert!(err.contains("unknown parameter id"), "{err}");
        assert_eq!(
            p.automation.len(),
            2,
            "a refused take leaves the track untouched"
        );

        let err = p
            .replace_automation(vec![AutoMove::new(0, "warp.amount", f64::NAN)])
            .expect_err("a non-finite value is a document error");
        assert!(err.contains("must be finite"), "{err}");

        let err = p
            .replace_automation(vec![AutoMove::new(0, "show.next", 1.0)])
            .expect_err("a host verb is not a value a take can hold");
        assert!(err.contains("host verb"), "{err}");

        // The document rules reach the track too: a hand-built unsorted vector is refused.
        let mut bad = demo();
        bad.automation = vec![
            AutoMove::new(96, "warp.amount", 1.0),
            AutoMove::new(48, "warp.amount", 0.5),
        ];
        let err = bad
            .validate()
            .expect_err("an unsorted take fails validation");
        assert!(err.contains("sample order"), "{err}");
    }
}
