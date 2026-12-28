//! owb-params — the parameter registry: one table, one source of truth.
//!
//! Every consumer of a numeric parameter — the GUI Rack, CLAP host parameters, the
//! CC-learn map, OSC/MIDI event paths, scene snapshots and modulators — reads the
//! parameter's description from here instead of carrying a private copy of its range
//! and default. The crate is a **leaf**: it depends on nothing else in the workspace
//! (`owb-graph` and the rest depend on it, never the other way round), and it is
//! data + validation + the precedence resolver — no MIDI, no OSC, no UI.
//!
//! # Design (written before the code)
//!
//! - [`ParamSpec`] describes one parameter: a stable `id` (`<group>.<name>`), the UI
//! `label` and `unit`, the numeric range (`min`, `max`, `default`, `step`), the
//! [`ParamClass`] it belongs to, whether a host may automate it, and — for stepped
//! selectors — the ordered `discrete` value list.
//! - [`ParamClass`] is the signal/screen split (`docs/live-design.md` §4.1): a
//! `Signal` parameter feeds the signal path and may change the emitted audio; a
//! `Screen` parameter only changes the simulated display and can **never** alter an
//! audio sample. A third class, [`ParamClass::Verb`], marks the `owb-show` host-verb
//! ids (`show.scene` and the momentary `show.next` / `prev` / `go` / `hold` /
//! `resume`): actions, not value parameters, returned only by
//! [`Registry::host_params_show`]. `automatable` is only allowed on `Signal` entries
//! — validation rejects an automatable screen or verb entry, so the instrument's
//! host-parameter list is exactly `class == Signal && automatable`.
//! - [`ParamKind`] is the shape of the value: `Continuous` or `Stepped(n)` (a 0-based
//! index into `n` named values). It is derived from `discrete`, never stored twice.
//! - [`Registry`] holds a `&'static [ParamSpec]` table and validates it once
//! ([`Registry::new`]): ids unique and well-formed, numbers finite, `min < max`,
//! default inside the range, `step > 0`, stepped entries a 0-based integral index
//! range over their value list, no automatable screen entry.
//!
//! # Ids
//!
//! An id matches `^[a-z][a-z0-9_]*(\.[a-z0-9_]+)+$`: lower-case dot-separated
//! segments (`scan.samples`, `xform.sx`, `motion.preset`). Ids are public API — they
//! appear in `.owb` files, OSC paths, host automation lanes and CC-learn bindings —
//! so they are never renamed or reordered, only appended.
//!
//! # Stepped parameters
//!
//! A stepped parameter's value is a **0-based index** into its `discrete` list:
//! `min = 0`, `max` spans an integral number of `step`s and
//! `values.len() == (max - min) / step + 1`; the default is an integral index
//! ([`ParamSpec::stepped`] derives the conventional `0, 1, len-1` range). The order
//! of `discrete` is part of the ABI: entries are appended, never reordered.
//!
//! # Resolving a value
//!
//! [`resolve()`] is the single clamp rule every consumer shares: finite values are
//! clamped into `[min, max]`, non-finite values fall back to `default` — the same
//! behaviour as `owb-graph`'s older `ParamSpec::resolve`, which this crate replaces.
//! Stepped parameters resolve to a clamped index; rounding an index is the caller's
//! step (the resolver clamps, it does not interpret).
//!
//! Layered precedence (`docs/live-design.md` §4) lives in [`resolve::ParamStore`]:
//! one dense value row per [`resolve::Layer`] (base / track / automation / trigger /
//! manual), the highest present layer wins, `release` hands the id back to the next
//! lower value, and every read clamps through [`resolve`] at read time. It is the one
//! resolver the GUI, CLI `--param`, the plugin hosts, CC/OSC and the scene/track
//! layers share.
//!
//! # Serialisation
//!
//! [`ParamSpec`], [`ParamClass`] and [`ParamKind`] serialise (the registry is sent
//! to the GUI as JSON, `docs/live-design.md` §4). The table is never parsed back
//! into a `Registry` — specs are `&'static` compile-time data — so only `Serialize`
//! is derived on [`ParamSpec`].
//!
//! # Rules
//!
//! Deterministic (no clock, no RNG, no I/O), total (a bad table is a
//! [`RegistryError`], never a panic), and dependency-light (serde only).

use std::fmt;

use serde::{Deserialize, Serialize};

pub mod cc;
pub mod resolve;
pub mod table;

pub use cc::{apply_cc, CcBinding, CcCurve, CcLearn};
pub use resolve::{Layer, ParamStore};

#[cfg(test)]
mod tests;

// ------------------------------------------------------------------- ParamClass

/// What a parameter is allowed to touch (`docs/live-design.md` §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamClass {
    /// Feeds the signal path: evaluated before the scan, may change the emitted audio.
    Signal,
    /// Simulated display only: can never alter an audio sample.
    Screen,
    /// A host-verb id (`show.*`): an action trigger, not a signal or screen value.
    Verb,
}

impl ParamClass {
    /// Lower-case name, as it appears in serialised specs and error messages.
    pub const fn name(self) -> &'static str {
        match self {
            ParamClass::Signal => "signal",
            ParamClass::Screen => "screen",
            ParamClass::Verb => "verb",
        }
    }
}

impl fmt::Display for ParamClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// -------------------------------------------------------------------- ParamKind

/// The shape of a parameter's value: continuous, or a stepped index over `n` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamKind {
    /// A free numeric value in `[min, max]`.
    Continuous,
    /// A 0-based index into a `discrete` list of `n` values.
    Stepped(u32),
}

// -------------------------------------------------------------------- ParamSpec

/// One parameter: stable id, UI text, numeric range, class and (for selectors) the
/// ordered value list.
///
/// `Serialize` is derived so the table can be sent to the GUI; `Deserialize` is not
/// (the fields are `&'static` compile-time data, and a registry is never parsed from
/// input — see the crate docs).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ParamSpec {
    /// Stable id, `<group>.<name>` (see the crate docs for the grammar).
    pub id: &'static str,
    /// UI label, e.g. `"Samples"`.
    pub label: &'static str,
    /// Unit suffix, e.g. `"smp"`; empty when the value is unitless.
    pub unit: &'static str,
    /// Lower bound of the value (inclusive).
    pub min: f64,
    /// Upper bound of the value (inclusive).
    pub max: f64,
    /// Default value, inside `[min, max]`; for a stepped param an integral index.
    pub default: f64,
    /// Grid step; `> 0`. Stepped params use `1` (index steps).
    pub step: f64,
    /// Signal or screen class (`docs/live-design.md` §4.1).
    pub class: ParamClass,
    /// Whether a host (DAW automation / CC-learn) may drive it. Only allowed on
    /// `Signal` entries.
    pub automatable: bool,
    /// For a stepped selector: the ordered value names, indexed by the value.
    pub discrete: Option<&'static [&'static str]>,
}

impl ParamSpec {
    /// A continuous parameter (`discrete = None`).
    #[allow(clippy::too_many_arguments)]
    pub const fn new(
        id: &'static str,
        label: &'static str,
        unit: &'static str,
        min: f64,
        max: f64,
        default: f64,
        step: f64,
        class: ParamClass,
        automatable: bool,
    ) -> Self {
        Self {
            id,
            label,
            unit,
            min,
            max,
            default,
            step,
            class,
            automatable,
            discrete: None,
        }
    }

    /// A stepped selector over `values`: the value is a 0-based index, so the range
    /// is `0..=values.len() - 1` with `step = 1` and `default` is `default_index`.
    ///
    /// `values` must be non-empty: an empty list makes the range underflow at
    /// compile time, and [`Registry::new`] rejects a hand-built spec with one.
    pub const fn stepped(
        id: &'static str,
        label: &'static str,
        unit: &'static str,
        values: &'static [&'static str],
        default_index: usize,
        class: ParamClass,
        automatable: bool,
    ) -> Self {
        Self {
            id,
            label,
            unit,
            min: 0.0,
            max: (values.len() - 1) as f64,
            default: default_index as f64,
            step: 1.0,
            class,
            automatable,
            discrete: Some(values),
        }
    }

    /// The kind derived from `discrete`: `Continuous`, or `Stepped(n)` with the
    /// number of named values.
    pub const fn kind(&self) -> ParamKind {
        match self.discrete {
            Some(values) => ParamKind::Stepped(values.len() as u32),
            None => ParamKind::Continuous,
        }
    }

    /// `true` for a stepped selector (has a `discrete` value list).
    pub const fn is_stepped(&self) -> bool {
        self.discrete.is_some()
    }

    /// Resolve a raw value against this spec — same rule as the free [`resolve()`].
    pub fn resolve(&self, value: f64) -> f64 {
        resolve(self, value)
    }
}

/// Resolve a raw parameter value: non-finite input falls back to the default,
/// everything else is clamped into `[min, max]` (bounds normalised, so an inverted
/// spec still lands inside the intended interval — validation rejects those, but the
/// rule stays total).
pub fn resolve(spec: &ParamSpec, value: f64) -> f64 {
    if !value.is_finite() {
        return spec.default;
    }
    let lo = spec.min.min(spec.max);
    let hi = spec.min.max(spec.max);
    value.clamp(lo, hi)
}

// --------------------------------------------------------------------- Registry

/// A validated parameter table, holding the static slice it was built from.
#[derive(Debug, Clone, Copy)]
pub struct Registry {
    specs: &'static [ParamSpec],
}

impl Registry {
    /// Validate `specs` and wrap them in a registry.
    ///
    /// Rules (checked in table order, first failure wins):
    ///
    /// 1. the id matches `^[a-z][a-z0-9_]*(\.[a-z0-9_]+)+$` ([`RegistryError::MalformedId`]);
    /// 2. ids are unique ([`RegistryError::DuplicateId`]);
    /// 3. `min`, `max`, `default` and `step` are finite ([`RegistryError::NonFinite`]);
    /// 4. `min < max` ([`RegistryError::EmptyRange`]);
    /// 5. `default` is inside `[min, max]` ([`RegistryError::DefaultOutOfRange`]);
    /// 6. `step > 0` ([`RegistryError::NonPositiveStep`]);
    /// 7. `automatable` requires `class == Signal`
    /// ([`RegistryError::AutomatableNonSignal`]);
    /// 8. a stepped entry (`discrete = Some(values)`) starts at index 0
    /// ([`RegistryError::SteppedMinNotZero`]), spans an integral number of steps
    /// ([`RegistryError::SteppedRange`]), lists exactly
    /// `(max - min) / step + 1` values ([`RegistryError::SteppedValues`]) and has
    /// an integral default index ([`RegistryError::SteppedDefault`]).
    pub fn new(specs: &'static [ParamSpec]) -> Result<Self, RegistryError> {
        validate(specs)?;
        Ok(Self { specs })
    }

    /// The whole table, in declaration order.
    pub fn specs(&self) -> &'static [ParamSpec] {
        self.specs
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.specs.len()
    }

    /// `true` when the table has no entries.
    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    /// Every entry, in table order.
    pub fn iter(&self) -> std::slice::Iter<'static, ParamSpec> {
        self.specs.iter()
    }

    /// Look an entry up by id (ids are unique by validation).
    pub fn get(&self, id: &str) -> Option<&'static ParamSpec> {
        self.specs.iter().find(|s| s.id == id)
    }

    /// Dense index of the entry with `id`, in table order — the key a
    /// [`resolve::ParamStore`] row uses.
    ///
    /// A linear scan over the table (62 entries): cheap enough for the resolver path
    /// and free of hashing; callers that hit the same id every frame can cache the
    /// index and use the `*_index` accessors instead.
    pub fn index(&self, id: &str) -> Option<usize> {
        self.specs.iter().position(|s| s.id == id)
    }

    /// Every entry of one class, in table order.
    pub fn by_class(&self, class: ParamClass) -> impl Iterator<Item = &'static ParamSpec> {
        self.specs.iter().filter(move |s| s.class == class)
    }

    /// The instrument's host-parameter list: `class == Signal && automatable`,
    /// excluding the `mix.*` mixer ids (signal-class and automatable in the registry —
    /// the Rack reads them through it — but not wired into the CLAP instrument's host
    /// parameters).
    pub fn host_params_instrument(&self) -> impl Iterator<Item = &'static ParamSpec> {
        self.specs
            .iter()
            .filter(|s| s.class == ParamClass::Signal && s.automatable && !s.id.starts_with("mix."))
    }

    /// The `owb-show` host-verb ids: every `show.*` entry, in table order.
    pub fn host_params_show(&self) -> impl Iterator<Item = &'static ParamSpec> {
        self.specs.iter().filter(|s| s.id.starts_with("show."))
    }
}

// ------------------------------------------------------------------ validation

/// Why a table was rejected by [`Registry::new`].
#[derive(Debug, Clone, PartialEq)]
pub enum RegistryError {
    /// Two entries share an id.
    DuplicateId { id: String },
    /// The id does not match `^[a-z][a-z0-9_]*(\.[a-z0-9_]+)+$`.
    MalformedId { id: String },
    /// `min`, `max`, `default` or `step` is NaN or infinite.
    NonFinite { id: String, field: &'static str },
    /// `min >= max`.
    EmptyRange { id: String, min: f64, max: f64 },
    /// `default` is outside `[min, max]`.
    DefaultOutOfRange {
        id: String,
        default: f64,
        min: f64,
        max: f64,
    },
    /// `step <= 0`.
    NonPositiveStep { id: String, step: f64 },
    /// A stepped parameter must start at index 0.
    SteppedMinNotZero { id: String, min: f64 },
    /// A stepped parameter's range is not an integral number of steps.
    SteppedRange {
        id: String,
        min: f64,
        max: f64,
        step: f64,
    },
    /// `discrete` length does not equal `(max - min) / step + 1`.
    SteppedValues {
        id: String,
        values: usize,
        expected: usize,
    },
    /// A stepped parameter's default is not an integral index.
    SteppedDefault { id: String, default: f64 },
    /// `automatable` is only allowed on `Signal` entries.
    AutomatableNonSignal { id: String },
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegistryError::DuplicateId { id } => write!(f, "duplicate parameter id {id:?}"),
            RegistryError::MalformedId { id } => write!(
                f,
                "malformed parameter id {id:?}: expected <group>.<name> in lower-case snake_case"
            ),
            RegistryError::NonFinite { id, field } => {
                write!(f, "parameter {id:?}: {field} is not finite")
            }
            RegistryError::EmptyRange { id, min, max } => {
                write!(f, "parameter {id:?}: empty range min {min} >= max {max}")
            }
            RegistryError::DefaultOutOfRange {
                id,
                default,
                min,
                max,
            } => write!(
                f,
                "parameter {id:?}: default {default} is outside [{min}, {max}]"
            ),
            RegistryError::NonPositiveStep { id, step } => {
                write!(f, "parameter {id:?}: step {step} must be positive")
            }
            RegistryError::SteppedMinNotZero { id, min } => write!(
                f,
                "parameter {id:?}: stepped parameter must start at index 0 (min is {min})"
            ),
            RegistryError::SteppedRange {
                id,
                min,
                max,
                step,
            } => write!(
                f,
                "parameter {id:?}: stepped range min {min} max {max} step {step} is not an integral number of steps"
            ),
            RegistryError::SteppedValues {
                id,
                values,
                expected,
            } => write!(
                f,
                "parameter {id:?}: {values} discrete values but the range implies {expected}"
            ),
            RegistryError::SteppedDefault { id, default } => write!(
                f,
                "parameter {id:?}: stepped default {default} is not an integral index"
            ),
            RegistryError::AutomatableNonSignal { id } => write!(
                f,
                "parameter {id:?}: only a signal-class parameter can be automatable"
            ),
        }
    }
}

impl std::error::Error for RegistryError {}

/// `^[a-z][a-z0-9_]*(\.[a-z0-9_]+)+$`, hand-rolled (no regex dependency).
fn valid_id(id: &str) -> bool {
    let mut segments = id.split('.');
    let first = segments.next().unwrap_or("");
    let mut chars = first.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    if !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
        return false;
    }
    let mut dots = 0usize;
    for seg in segments {
        if seg.is_empty()
            || !seg
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return false;
        }
        dots += 1;
    }
    dots > 0
}

fn validate(specs: &[ParamSpec]) -> Result<(), RegistryError> {
    for (i, spec) in specs.iter().enumerate() {
        let id = spec.id;
        if !valid_id(id) {
            return Err(RegistryError::MalformedId { id: id.to_string() });
        }
        if specs[..i].iter().any(|p| p.id == id) {
            return Err(RegistryError::DuplicateId { id: id.to_string() });
        }
        for (field, v) in [
            ("min", spec.min),
            ("max", spec.max),
            ("default", spec.default),
            ("step", spec.step),
        ] {
            if !v.is_finite() {
                return Err(RegistryError::NonFinite {
                    id: id.to_string(),
                    field,
                });
            }
        }
        if spec.min >= spec.max {
            return Err(RegistryError::EmptyRange {
                id: id.to_string(),
                min: spec.min,
                max: spec.max,
            });
        }
        if spec.default < spec.min || spec.default > spec.max {
            return Err(RegistryError::DefaultOutOfRange {
                id: id.to_string(),
                default: spec.default,
                min: spec.min,
                max: spec.max,
            });
        }
        if spec.step <= 0.0 {
            return Err(RegistryError::NonPositiveStep {
                id: id.to_string(),
                step: spec.step,
            });
        }
        if spec.automatable && spec.class != ParamClass::Signal {
            return Err(RegistryError::AutomatableNonSignal { id: id.to_string() });
        }
        if let Some(values) = spec.discrete {
            if spec.min != 0.0 {
                return Err(RegistryError::SteppedMinNotZero {
                    id: id.to_string(),
                    min: spec.min,
                });
            }
            let steps = (spec.max - spec.min) / spec.step;
            let rounded = steps.round();
            if (steps - rounded).abs() >= 1e-9 || rounded < 1.0 {
                return Err(RegistryError::SteppedRange {
                    id: id.to_string(),
                    min: spec.min,
                    max: spec.max,
                    step: spec.step,
                });
            }
            let expected = rounded as usize + 1;
            if values.len() != expected {
                return Err(RegistryError::SteppedValues {
                    id: id.to_string(),
                    values: values.len(),
                    expected,
                });
            }
            if spec.default.fract() != 0.0 {
                return Err(RegistryError::SteppedDefault {
                    id: id.to_string(),
                    default: spec.default,
                });
            }
        }
    }
    Ok(())
}
