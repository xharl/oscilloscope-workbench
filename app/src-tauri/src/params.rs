//! Registry-backed parameter values for the GUI.
//!
//! The GUI never carries its own copy of a parameter's range or default: it asks the
//! backend for the table ([`registry_views`] — the `param_registry` Tauri command) and
//! reads and writes values by id (`get_params` / `set_param`). `owb-params` stays
//! GUI-free: this module derives the serde view the webview needs ([`ParamView`])
//! around the crate's `&'static` [`ParamSpec`]s and keeps the value store.
//!
//! # What is wired today
//!
//! [`ParamValues`] holds one resolved value per registry id, seeded from the spec
//! defaults, so `get_params` is total before anything was written. Every id is a live
//! value: the Rack's `rack_graph` builder reads the whole map, and `set_param` /
//! `reset_params` round-trip through the store. The five 2D transform ids (`xform.tx`,
//! `xform.ty`, `xform.rz`, `xform.sx`, `xform.sy`) also name a slot of the compiled
//! graph's `transform` node ([`XFORM_SLOTS`]), so writing one reaches the live document
//! through `Engine::set_param`.

use std::collections::HashMap;

use serde::Serialize;

use owb_params::{ParamSpec, Registry};

/// One registry entry, shaped for the webview (`param_registry`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ParamView {
    /// Stable id, `<group>.<name>`.
    pub id: &'static str,
    /// UI label, e.g. `"Samples"`.
    pub label: &'static str,
    /// Unit suffix, e.g. `"smp"`; empty when unitless.
    pub unit: &'static str,
    /// Lower bound (inclusive).
    pub min: f64,
    /// Upper bound (inclusive).
    pub max: f64,
    /// Default value, inside `[min, max]`; for a stepped param an integral index.
    pub default: f64,
    /// UI increment (`> 0`); stepped params use `1` (index steps).
    pub step: f64,
    /// `"signal"`, `"screen"` or `"verb"` (`ParamClass::name`).
    pub class: &'static str,
    /// Whether a host (DAW automation / CC-learn) may drive it — signal entries only.
    pub automatable: bool,
    /// Stepped selectors: the ordered value names, indexed by the value. `null` for a
    /// continuous parameter.
    pub discrete: Option<Vec<&'static str>>,
}

impl ParamView {
    /// The webview view of one static spec (all fields are `Copy`/static data).
    fn of(spec: &'static ParamSpec) -> Self {
        Self {
            id: spec.id,
            label: spec.label,
            unit: spec.unit,
            min: spec.min,
            max: spec.max,
            default: spec.default,
            step: spec.step,
            class: spec.class.name(),
            automatable: spec.automatable,
            discrete: spec.discrete.map(|values| values.to_vec()),
        }
    }
}

/// The validated parameter table — the one source of truth for every numeric
/// parameter (`owb_params::table::registry`).
pub fn table() -> Registry {
    owb_params::table::registry()
}

/// The whole registry in table order — the `param_registry` command's payload.
pub fn registry_views() -> Vec<ParamView> {
    table().iter().map(ParamView::of).collect()
}

/// One spec by id, or `None` for an id the registry does not know.
pub fn spec(id: &str) -> Option<&'static ParamSpec> {
    table().get(id)
}

/// A raw value resolved through the registry spec: clamped to the spec range, with
/// non-finite input falling back to the spec default. Mirrors the `rack_graph` rule
/// (`owb_project::rack`'s `registry_value`) so a value the engine evaluates per frame
/// is clamped exactly like the one baked into the graph.
pub fn resolve(id: &str, raw: f64) -> f64 {
    match spec(id) {
        Some(spec) => owb_params::resolve(spec, raw),
        None => raw,
    }
}

/// The label of a stepped selector's `index`-th value, or `None` when the id is not a
/// stepped registry entry or the index is out of range. The index is rounded and
/// clamped into the list, matching `owb_project::rack`'s `discrete_index`.
pub fn discrete_label(id: &str, value: f64) -> Option<&'static str> {
    let spec = spec(id)?;
    let values = spec.discrete?;
    if values.is_empty() {
        return None;
    }
    let v = if value.is_finite() {
        value
    } else {
        spec.default
    };
    let idx = v.round().clamp(0.0, (values.len() - 1) as f64) as usize;
    values.get(idx).copied()
}

/// Every registry id at its spec default (the store's initial state).
pub fn default_values() -> HashMap<String, f64> {
    table()
        .iter()
        .map(|spec| (spec.id.to_string(), spec.default))
        .collect()
}

/// The registry ids that name a slot of the graph `transform` node's 2D parameter
/// set, with the node's `params` order: `tx, ty, rot_deg, sx, sy` (`owb_graph`'s
/// `TRANSFORM_PARAMS`). `xform.rz` is the node's legacy `rot_deg`.
pub const XFORM_SLOTS: [(&str, usize); 5] = [
    ("xform.tx", 0),
    ("xform.ty", 1),
    ("xform.rz", 2),
    ("xform.sx", 3),
    ("xform.sy", 4),
];

/// The `transform` node slot a registry id names, or `None`.
pub fn xform_slot(id: &str) -> Option<usize> {
    XFORM_SLOTS
        .iter()
        .find(|(name, _)| *name == id)
        .map(|(_, slot)| *slot)
}

/// Replay edit class for a registry id.
///
/// - `Look` (L): screen/look-class ids (`look.*`, `render.*` except `render.raster`,
///   `profile.*`, `scan.blanking`). The engine refreshes `sim.look` in place; never a
///   fast-seek replay.
/// - `Tube` (T): `render.raster` — rebuilds/replans the tube; exact path.
/// - `Signal` (S): every `signal`-class id (the audio path). Only a moving signal edit
///   (a knob drag or a CC message) may ask for `fast_seek`.
/// - `Verb` (V): `show.*` actions; never an edited value, never fast-seek.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditClass {
    Look,
    Tube,
    Signal,
    Verb,
}

/// How the edit that produced a request is being interacted with.
///
/// `Dragging` and `Cc` are the moving cases that may carry `fast_seek = true` for a
/// signal-class id. `Idle` (the 300 ms idle replay), `Stop` (Space-stop) and `Export`
/// (any PNG export) always require an exact `fast_seek = false` replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditInteraction {
    Dragging,
    Cc,
    Idle,
    Stop,
    Export,
}

impl EditInteraction {
    /// Whether this interaction is a live/moving edit (drag or CC).
    pub fn is_moving(self) -> bool {
        matches!(self, Self::Dragging | Self::Cc)
    }
}

impl EditClass {
    /// Classify a registry id. `None` means the id is not in the registry.
    pub fn of(id: &str) -> Option<Self> {
        let spec = spec(id)?;
        match spec.class.name() {
            "signal" => Some(Self::Signal),
            "screen" if id == "render.raster" => Some(Self::Tube),
            "screen" => Some(Self::Look),
            "verb" => Some(Self::Verb),
            _ => None,
        }
    }

    /// Replay policy: only a moving signal edit may use `fast_seek`.
    pub fn allows_fast_seek(self, interaction: EditInteraction) -> bool {
        self == Self::Signal && interaction.is_moving()
    }
}

/// The GUI's parameter store: one resolved value per registry id.
///
/// [`Default`] is the whole registry at its spec defaults, so every consumer sees a
/// complete map from the moment the engine exists.
#[derive(Debug, Clone, PartialEq)]
pub struct ParamValues {
    values: HashMap<String, f64>,
}

impl Default for ParamValues {
    fn default() -> Self {
        Self {
            values: default_values(),
        }
    }
}

impl ParamValues {
    /// Every registry id with its current value (a copy — the command serialises it).
    pub fn snapshot(&self) -> HashMap<String, f64> {
        self.values.clone()
    }

    /// The current value of `id`, if it is a registry id.
    pub fn get(&self, id: &str) -> Option<f64> {
        self.values.get(id).copied()
    }

    /// Clamp `value` through the registry spec and store it. An unknown id is an error
    /// and stores nothing; a non-finite value resolves to the spec default
    /// (`owb_params::resolve`).
    pub fn set(&mut self, id: &str, value: f64) -> Result<f64, String> {
        let spec = spec(id).ok_or_else(|| format!("unknown parameter id {id:?}"))?;
        let resolved = owb_params::resolve(spec, value);
        self.values.insert(id.to_string(), resolved);
        Ok(resolved)
    }

    /// Reset every registry id to its spec default (the store's initial state).
    pub fn reset(&mut self) {
        self.values = default_values();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The serialised view is the table, one-for-one and in order — the shape the
    /// Rack builds its controls from.
    #[test]
    fn registry_views_cover_the_table_in_order() {
        let registry = table();
        let views = registry_views();
        assert_eq!(views.len(), registry.len());
        assert_eq!(views.len(), 62);
        for (view, spec) in views.iter().zip(registry.iter()) {
            assert_eq!(view.id, spec.id);
            assert_eq!(view.label, spec.label);
            assert_eq!(view.unit, spec.unit);
            assert_eq!(view.min, spec.min);
            assert_eq!(view.max, spec.max);
            assert_eq!(view.default, spec.default);
            assert_eq!(view.step, spec.step);
            assert_eq!(view.class, spec.class.name());
            assert_eq!(view.automatable, spec.automatable);
            assert_eq!(view.discrete.as_deref(), spec.discrete);
        }
        assert!(views
            .iter()
            .all(|v| matches!(v.class, "signal" | "screen" | "verb")));
    }

    /// Every registry id carries an edit class, and the class agrees with the
    /// registry's own signal/screen/verb split (`render.raster` is the one Tube id).
    #[test]
    fn edit_classes_cover_every_registry_id() {
        for spec in table().iter() {
            let class = EditClass::of(spec.id)
                .unwrap_or_else(|| panic!("unclassified registry id {:?}", spec.id));
            match spec.class.name() {
                "signal" => assert_eq!(class, EditClass::Signal, "{}", spec.id),
                "screen" => assert!(
                    matches!(class, EditClass::Look | EditClass::Tube),
                    "{} classified as {:?}",
                    spec.id,
                    class
                ),
                "verb" => assert_eq!(class, EditClass::Verb, "{}", spec.id),
                other => panic!("unknown registry class {other:?} for {}", spec.id),
            }
        }
        assert_eq!(EditClass::of("render.raster"), Some(EditClass::Tube));
        assert_eq!(EditClass::of("look.halo"), Some(EditClass::Look));
        assert_eq!(EditClass::of("scan.blanking"), Some(EditClass::Look));
        assert_eq!(EditClass::of("profile.kind"), Some(EditClass::Look));
        assert_eq!(EditClass::of("fit.margin"), Some(EditClass::Signal));
        assert_eq!(EditClass::of("mix.law"), Some(EditClass::Signal));
        assert_eq!(EditClass::of("show.scene"), Some(EditClass::Verb));
        assert_eq!(EditClass::of("no.such_id"), None);
    }

    /// Policy matrix: only a moving signal edit allows `fast_seek`.
    #[test]
    fn edit_class_fast_seek_policy_matrix() {
        for id in ["fit.margin", "scan.samples", "motion.loop", "mix.gain_a"] {
            let class = EditClass::of(id).unwrap();
            assert_eq!(class, EditClass::Signal);
            assert!(class.allows_fast_seek(EditInteraction::Dragging), "{id}");
            assert!(class.allows_fast_seek(EditInteraction::Cc), "{id}");
            for exact in [
                EditInteraction::Idle,
                EditInteraction::Stop,
                EditInteraction::Export,
            ] {
                assert!(!class.allows_fast_seek(exact), "{id} {exact:?}");
            }
        }
        for id in ["look.exposure", "look.halo", "render.preview_fps", "profile.kind", "scan.blanking"] {
            let class = EditClass::of(id).unwrap();
            assert_eq!(class, EditClass::Look, "{id}");
            for interaction in [
                EditInteraction::Dragging,
                EditInteraction::Cc,
                EditInteraction::Idle,
                EditInteraction::Stop,
                EditInteraction::Export,
            ] {
                assert!(!class.allows_fast_seek(interaction), "{id} {interaction:?}");
            }
        }
        let tube = EditClass::of("render.raster").unwrap();
        assert_eq!(tube, EditClass::Tube);
        for interaction in [
            EditInteraction::Dragging,
            EditInteraction::Cc,
            EditInteraction::Idle,
            EditInteraction::Stop,
            EditInteraction::Export,
        ] {
            assert!(!tube.allows_fast_seek(interaction));
        }
    }

    /// The store starts complete (every id at its default) and writes clamp through
    /// the registry; an unknown id changes nothing.
    #[test]
    fn param_values_start_at_defaults_and_clamp_writes() {
        let mut values = ParamValues::default();
        assert_eq!(values.snapshot().len(), table().len());
        assert_eq!(values.get("fit.margin"), Some(0.08));
        assert_eq!(values.set("fit.margin", 9.0).unwrap(), 0.5);
        assert_eq!(values.get("fit.margin"), Some(0.5));
        assert_eq!(values.set("fit.margin", f64::NAN).unwrap(), 0.08);
        assert!(values.set("no.such_id", 1.0).is_err());
        assert_eq!(values.snapshot().len(), table().len());
    }
}
