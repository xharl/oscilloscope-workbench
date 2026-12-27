//! CC-learn bindings — `(channel, CC)` → parameter, and the pure apply function
//! (`docs/live-design.md` §4: "internal CC-learn map").
//!
//! The crate stays **MIDI-free**: this module carries plain numbers (`channel`, `cc`
//! and a 7-bit `value_0_127`) and knows nothing about the wire format or `MidiMsg`.
//! The consumer that parses MIDI (`owb-control::midi`) turns a
//! `MidiMsg::ControlChange` into a call to [`apply_cc`]; the parsing is not duplicated
//! here.
//!
//! # Binding
//!
//! [`CcBinding`] binds one MIDI control — `(channel, cc)` — to one registry parameter
//! (`param`, an id from [`crate::table`]) over a value window `[min, max]`. A binding
//! created without an explicit window (`min`/`max` non-finite, the
//! [`CcBinding::default`] value) takes the parameter's spec range **at bind time**; an
//! explicit window is kept as given (reads still clamp through the spec —
//! [`crate::resolve`]). `curve` is reserved: [`CcCurve::Linear`] is the only response
//! curve today, and it is `#[serde(default)]` so bindings saved before the field
//! existed still parse.
//!
//! # Learn flow
//!
//! [`CcLearn::start_learn`] arms a parameter, [`CcLearn::cancel_learn`] disarms it and
//! [`CcLearn::finish_learn`] binds the armed parameter to the next `(channel, cc)` —
//! the click-a-knob-then-wiggle-the-CC flow of the GUI. Learn state is transient and
//! never serialised.
//!
//! # Duplicates
//!
//! One `(channel, cc)` maps to one parameter and one parameter follows at most one
//! control: binding a control that is already taken replaces its parameter, and
//! binding a parameter again on another control moves it. Bindings are kept in bind
//! order in a `Vec` (a session has a handful — no hashing), so `serde` round-trips the
//! whole map deterministically.
//!
//! # Applying a value
//!
//! [`apply_cc`] maps a 7-bit value linearly onto the binding's window (`0` → `min`,
//! `127` → `max`, see [`CcBinding::map_value`]) and writes the result to the
//! resolver's [`Layer::Automation`] row — the layer host automation / CC / OSC share,
//! below a manual edit and above animation tracks (§4 precedence). It returns `false`
//! and leaves the store untouched when the control is unbound, when the store does not
//! know the parameter, or when the binding has no resolved range.
//!
//! # Rules
//!
//! Pure data: no clock, no I/O; apply scans a short `Vec` and writes one row without
//! allocating on the success path. Total on input (an out-of-range channel/CC is
//! rejected by [`CcLearn::bind`], a value above 127 clamps to `max`, a non-finite
//! window never reaches the store).

use serde::{Deserialize, Serialize};

use crate::{Layer, ParamSpec, ParamStore, Registry};

/// MIDI has 16 channels (0–15).
const MAX_CHANNEL: u8 = 15;
/// MIDI control-change numbers are 7-bit (0–127).
const MAX_CC: u8 = 127;
/// A 7-bit control value spans 0–127.
const MAX_VALUE: u8 = 127;

/// Serde default for a binding's range fields: `NaN` means "take the spec range at
/// bind time" (see [`CcBinding`]).
fn unset_range() -> f64 {
    f64::NAN
}

/// `true` for an unset (`NaN`/non-finite) serialised range bound.
fn is_unset(value: &f64) -> bool {
    !value.is_finite()
}

// -------------------------------------------------------------------- CcCurve

/// Response curve of a [`CcBinding`]. **Reserved**: only linear exists today; the
/// enum is serialised so a future curve is additive instead of a state-format break.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CcCurve {
    /// `value / 127` applied directly — the only curve implemented.
    #[default]
    Linear,
}

// ------------------------------------------------------------------ CcBinding

/// One MIDI control bound to one registry parameter.
///
/// `min`/`max` are the window the 7-bit value is mapped onto. A binding built without
/// an explicit window (the [`Default`] value, i.e. non-finite `min`/`max`) is resolved
/// to the parameter's spec range when it is bound ([`CcLearn::bind`] /
/// [`CcLearn::finish_learn`]); saved bindings always carry a finite window, which is
/// also what keeps [`CcBinding::map_value`] free of `NaN`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CcBinding {
    /// MIDI channel, 0–15.
    pub channel: u8,
    /// MIDI control-change number, 0–127.
    pub cc: u8,
    /// Registry parameter id (`<group>.<name>`), e.g. `xform.sx`.
    pub param: String,
    /// Lower end of the mapped window (CC value 0 maps here).
    #[serde(default = "unset_range", skip_serializing_if = "is_unset")]
    pub min: f64,
    /// Upper end of the mapped window (CC value 127 maps here).
    #[serde(default = "unset_range", skip_serializing_if = "is_unset")]
    pub max: f64,
    /// Response curve; only [`CcCurve::Linear`] exists (reserved field).
    #[serde(default)]
    pub curve: CcCurve,
}

impl Default for CcBinding {
    /// A binding skeleton with no parameter and no range: fill `channel`, `cc` and
    /// `param`, then bind it — the range defaults to the parameter's spec range.
    fn default() -> Self {
        Self {
            channel: 0,
            cc: 0,
            param: String::new(),
            min: f64::NAN,
            max: f64::NAN,
            curve: CcCurve::Linear,
        }
    }
}

impl CcBinding {
    /// Bind `spec`'s parameter over its full spec range — the "no explicit min/max"
    /// case, resolved at construction time.
    pub fn full_range(spec: &ParamSpec, channel: u8, cc: u8) -> Self {
        Self {
            channel,
            cc,
            param: spec.id.to_string(),
            min: spec.min,
            max: spec.max,
            curve: CcCurve::Linear,
        }
    }

    /// Bind `param` over an explicit `[min, max]` window.
    pub fn with_range(channel: u8, cc: u8, param: impl Into<String>, min: f64, max: f64) -> Self {
        Self {
            channel,
            cc,
            param: param.into(),
            min,
            max,
            curve: CcCurve::Linear,
        }
    }

    /// `true` when the binding carries a finite window — a bound binding, or one built
    /// by [`CcBinding::full_range`] / [`CcBinding::with_range`].
    pub fn has_range(&self) -> bool {
        self.min.is_finite() && self.max.is_finite()
    }

    /// Map a 7-bit value onto the window: `0` → `min`, `127` → `max`, linear between;
    /// values above 127 clamp to `max`. Never `NaN` for a binding with a finite range.
    pub fn map_value(&self, value_0_127: u8) -> f64 {
        let value = value_0_127.min(MAX_VALUE);
        if value == 0 {
            self.min
        } else if value == MAX_VALUE {
            self.max
        } else {
            self.min + (self.max - self.min) * f64::from(value) / f64::from(MAX_VALUE)
        }
    }
}

// -------------------------------------------------------------------- CcLearn

/// The CC-learn map: which `(channel, cc)` drives which parameter, plus the transient
/// learn slot.
///
/// Serializable as a whole (a session/plugin state saves its bindings); the learn slot
/// is temporary UI state and is skipped by serde.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CcLearn {
    /// One binding per control and per parameter, in bind order.
    #[serde(default)]
    bindings: Vec<CcBinding>,
    /// The parameter waiting for its CC (learn mode); transient, never saved.
    #[serde(skip)]
    pending: Option<String>,
}

impl CcLearn {
    /// An empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind `binding` to its `(channel, cc)`, replacing whatever was there.
    ///
    /// The parameter id must be in `registry`. The range defaults to the parameter's
    /// spec range when the binding carries none (non-finite `min`/`max`); an inverted
    /// window is normalised. Re-binding either the same control or the same parameter
    /// drops the previous pairing, so a control maps to one parameter and vice versa.
    ///
    /// # Errors
    ///
    /// `Err` when `channel > 15`, `cc > 127`, or `binding.param` is not in `registry`.
    pub fn bind(&mut self, registry: &Registry, binding: CcBinding) -> Result<(), String> {
        let binding = resolve_binding(registry, binding)?;
        self.insert(binding);
        Ok(())
    }

    /// Remove the binding for `(channel, cc)`, returning it when there was one.
    pub fn unbind(&mut self, channel: u8, cc: u8) -> Option<CcBinding> {
        let index = self
            .bindings
            .iter()
            .position(|b| b.channel == channel && b.cc == cc)?;
        Some(self.bindings.remove(index))
    }

    /// Remove the binding of `param` (whichever control it is on), returning it when
    /// there was one.
    pub fn unbind_param(&mut self, param: &str) -> Option<CcBinding> {
        let index = self.bindings.iter().position(|b| b.param == param)?;
        Some(self.bindings.remove(index))
    }

    /// The binding for `(channel, cc)`, if the control is bound.
    pub fn lookup(&self, channel: u8, cc: u8) -> Option<&CcBinding> {
        self.bindings
            .iter()
            .find(|b| b.channel == channel && b.cc == cc)
    }

    /// The binding of `param`, if the parameter is bound.
    pub fn binding_for_param(&self, param: &str) -> Option<&CcBinding> {
        self.bindings.iter().find(|b| b.param == param)
    }

    /// Every binding, in bind order.
    pub fn bindings(&self) -> &[CcBinding] {
        &self.bindings
    }

    /// Number of bound controls.
    pub fn len(&self) -> usize {
        self.bindings.len()
    }

    /// `true` when no control is bound.
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// Arm `param` for learn: the next [`CcLearn::finish_learn`] binds this parameter
    /// to the first `(channel, cc)` that arrives. Arming a second parameter replaces
    /// the first.
    ///
    /// The id is not validated here — the rack hands over ids it already displays, and
    /// [`CcLearn::finish_learn`] rejects an unknown one.
    pub fn start_learn(&mut self, param: impl Into<String>) {
        self.pending = Some(param.into());
    }

    /// The parameter waiting for its CC, if learn mode is armed.
    pub fn learning(&self) -> Option<&str> {
        self.pending.as_deref()
    }

    /// Disarm learn mode, returning the parameter that was waiting.
    pub fn cancel_learn(&mut self) -> Option<String> {
        self.pending.take()
    }

    /// End learn mode: bind the armed parameter to `(channel, cc)` over the
    /// parameter's full spec range, and return the stored binding.
    ///
    /// Learn mode ends whether the bind succeeds or fails.
    ///
    /// # Errors
    ///
    /// `Err` when no parameter is armed, or when the armed id / control address is
    /// rejected by [`CcLearn::bind`].
    pub fn finish_learn(
        &mut self,
        registry: &Registry,
        channel: u8,
        cc: u8,
    ) -> Result<CcBinding, String> {
        let param = self
            .pending
            .take()
            .ok_or_else(|| "no CC learn in progress".to_string())?;
        let binding = resolve_binding(
            registry,
            CcBinding {
                channel,
                cc,
                param,
                ..CcBinding::default()
            },
        )?;
        self.insert(binding.clone());
        Ok(binding)
    }

    /// Insert, keeping one binding per control and one per parameter.
    fn insert(&mut self, binding: CcBinding) {
        self.bindings.retain(|b| {
            !(b.channel == binding.channel && b.cc == binding.cc) && b.param != binding.param
        });
        self.bindings.push(binding);
    }
}

// ------------------------------------------------------------------- apply_cc

/// Apply one incoming 7-bit CC value to the parameter bound to `(channel, cc)`.
///
/// The value is mapped linearly into the binding's `[min, max]` window (0 → `min`,
/// 127 → `max`) and written to the [`Layer::Automation`] row of `store` — the
/// CC / host-automation layer of the precedence resolver. Returns `true` when a value
/// was written; `false` (store untouched) when the control is unbound, the binding has
/// no resolved range, or `store`'s registry does not contain the bound parameter.
///
/// No MIDI parsing happens here: the caller turns `MidiMsg::ControlChange` into
/// `(channel, cc, value)`.
pub fn apply_cc(
    learn: &CcLearn,
    store: &mut ParamStore,
    channel: u8,
    cc: u8,
    value_0_127: u8,
) -> bool {
    let Some(binding) = learn.lookup(channel, cc) else {
        return false;
    };
    if !binding.has_range() {
        return false;
    }
    store
        .set(
            Layer::Automation,
            &binding.param,
            binding.map_value(value_0_127),
        )
        .is_ok()
}

// ---------------------------------------------------------------- validation

/// Validate `binding` against `registry` and fill/normalise its window.
///
/// A non-finite `min`/`max` is "not specified" and takes the spec bound; an inverted
/// window is swapped (the same normalisation [`crate::resolve`] applies to an inverted
/// spec). Addresses outside the MIDI ranges and unknown ids are errors.
fn resolve_binding(registry: &Registry, mut binding: CcBinding) -> Result<CcBinding, String> {
    if binding.channel > MAX_CHANNEL {
        return Err(format!(
            "MIDI channel {} is out of range (0..={MAX_CHANNEL})",
            binding.channel
        ));
    }
    if binding.cc > MAX_CC {
        return Err(format!(
            "MIDI CC {} is out of range (0..={MAX_CC})",
            binding.cc
        ));
    }
    let spec = registry
        .get(&binding.param)
        .ok_or_else(|| format!("unknown parameter id {:?}", binding.param))?;
    if !binding.min.is_finite() {
        binding.min = spec.min;
    }
    if !binding.max.is_finite() {
        binding.max = spec.max;
    }
    if binding.min > binding.max {
        std::mem::swap(&mut binding.min, &mut binding.max);
    }
    Ok(binding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table;

    /// Signal, continuous, `[-8, 8]`, default `1`.
    const SX: &str = "xform.sx";
    /// Signal, continuous, `[0, 1]`, default `0`.
    const MORPH_T: &str = "morph.t";
    /// Signal, stepped over 14 presets: index `0..=13`.
    const PRESET: &str = "motion.preset";

    fn registry() -> Registry {
        table::registry()
    }

    fn spec(id: &str) -> ParamSpec {
        *registry().get(id).expect("test parameter is in the table")
    }

    fn full(channel: u8, cc: u8, id: &str) -> CcBinding {
        CcBinding::full_range(&spec(id), channel, cc)
    }

    fn store() -> ParamStore {
        ParamStore::new(&registry())
    }

    #[test]
    fn learn_flow_binds_the_armed_parameter() {
        let registry = registry();
        let mut learn = CcLearn::new();
        let mut store = store();

        assert_eq!(learn.learning(), None);
        learn.start_learn(SX);
        assert_eq!(learn.learning(), Some(SX));

        let binding = learn.finish_learn(&registry, 2, 74).expect("learn binds");
        assert_eq!(binding.channel, 2);
        assert_eq!(binding.cc, 74);
        assert_eq!(binding.param, SX);
        assert_eq!((binding.min, binding.max), (-8.0, 8.0));
        assert_eq!(binding.curve, CcCurve::Linear);
        assert_eq!(learn.learning(), None, "learn ends with the binding");
        assert_eq!(learn.lookup(2, 74), Some(&binding));
        assert_eq!(learn.len(), 1);

        assert!(apply_cc(&learn, &mut store, 2, 74, 127));
        assert_eq!(store.resolved(SX), 8.0);
    }

    #[test]
    fn learn_flow_errors_without_an_armed_parameter() {
        let registry = registry();
        let mut learn = CcLearn::new();
        assert!(learn.finish_learn(&registry, 0, 1).is_err());
        assert!(learn.is_empty());

        // An unknown armed parameter fails the bind and ends learn mode.
        learn.start_learn("xform.nope");
        assert!(learn.finish_learn(&registry, 0, 1).is_err());
        assert_eq!(learn.learning(), None);
        assert!(learn.is_empty());
    }

    #[test]
    fn cancel_learn_discards_the_armed_parameter() {
        let mut learn = CcLearn::new();
        learn.start_learn(SX);
        assert_eq!(learn.cancel_learn(), Some(SX.to_string()));
        assert_eq!(learn.learning(), None);
        assert_eq!(learn.cancel_learn(), None);
        assert!(learn.is_empty());
    }

    #[test]
    fn zero_maps_to_min_and_127_maps_to_max() {
        let registry = registry();
        let mut learn = CcLearn::new();
        learn.bind(&registry, full(0, 74, SX)).expect("bind");
        let mut store = store();

        let binding = learn.lookup(0, 74).expect("bound");
        assert_eq!(binding.map_value(0), -8.0);
        assert_eq!(binding.map_value(127), 8.0);

        assert!(apply_cc(&learn, &mut store, 0, 74, 0));
        assert_eq!(store.stored(Layer::Automation, SX), Some(-8.0));
        assert_eq!(store.resolved(SX), -8.0);

        assert!(apply_cc(&learn, &mut store, 0, 74, 127));
        assert_eq!(store.stored(Layer::Automation, SX), Some(8.0));
        assert_eq!(store.resolved(SX), 8.0);

        // A `[0, 1]` parameter hits both endpoints exactly too.
        learn.bind(&registry, full(1, 1, MORPH_T)).expect("bind");
        assert!(apply_cc(&learn, &mut store, 1, 1, 0));
        assert_eq!(store.resolved(MORPH_T), 0.0);
        assert!(apply_cc(&learn, &mut store, 1, 1, 127));
        assert_eq!(store.resolved(MORPH_T), 1.0);
    }

    #[test]
    fn mid_value_maps_to_the_midpoint() {
        let sx = full(0, 74, SX);
        let mid = sx.map_value(64);
        assert!(
            (mid - 0.0).abs() < 0.1,
            "CC 64 on [-8, 8] is about 0: {mid}"
        );

        let morph = full(0, 1, MORPH_T);
        assert!((morph.map_value(64) - 0.5).abs() < 0.01);

        let registry = registry();
        let mut learn = CcLearn::new();
        learn.bind(&registry, sx).expect("bind");
        let mut store = store();
        assert!(apply_cc(&learn, &mut store, 0, 74, 64));
        assert!((store.resolved(SX) - 0.0).abs() < 0.1);
    }

    #[test]
    fn an_unbound_control_leaves_the_store_untouched() {
        let registry = registry();
        let mut learn = CcLearn::new();
        learn.bind(&registry, full(0, 74, SX)).expect("bind");
        let mut store = store();
        store.set(Layer::Automation, SX, 2.0).expect("seed");
        let before = store.snapshot();

        // Wrong channel and wrong CC are both unbound.
        assert!(!apply_cc(&learn, &mut store, 1, 74, 127));
        assert!(!apply_cc(&learn, &mut store, 0, 75, 127));
        assert_eq!(store.snapshot(), before, "store untouched");
        assert_eq!(
            store.stored(Layer::Automation, SX),
            Some(2.0),
            "automation layer untouched"
        );
    }

    #[test]
    fn the_whole_map_round_trips_through_json() {
        let registry = registry();
        let mut learn = CcLearn::new();
        learn.bind(&registry, full(0, 74, SX)).expect("bind");
        learn
            .bind(&registry, CcBinding::with_range(5, 1, MORPH_T, 0.25, 0.75))
            .expect("bind");
        learn.start_learn("xform.tx");

        let json = serde_json::to_string(&learn).expect("serialise");
        let back: CcLearn = serde_json::from_str(&json).expect("parse");
        assert_eq!(back.bindings(), learn.bindings());
        assert_eq!(back.learning(), None, "learn state is transient");
        assert!(!json.contains("pending"), "pending is not serialised");
        assert!(!json.contains("xform.tx"), "the armed id is not serialised");
        assert_eq!(serde_json::to_string(&back).expect("serialise"), json);

        let binding = back.lookup(5, 1).expect("survives the round trip");
        assert_eq!((binding.min, binding.max), (0.25, 0.75));
        assert_eq!(binding.curve, CcCurve::Linear);
    }

    #[test]
    fn an_empty_map_round_trips() {
        let learn = CcLearn::new();
        let json = serde_json::to_string(&learn).expect("serialise");
        let back: CcLearn = serde_json::from_str(&json).expect("parse");
        assert_eq!(back, learn);
        assert!(back.is_empty());
    }

    #[test]
    fn rebinding_replaces_the_previous_pairing() {
        let registry = registry();
        let mut learn = CcLearn::new();
        learn.bind(&registry, full(0, 74, SX)).expect("bind");
        learn.bind(&registry, full(0, 74, MORPH_T)).expect("rebind");
        assert_eq!(learn.len(), 1, "one control, one parameter");
        assert_eq!(learn.lookup(0, 74).expect("binding").param, MORPH_T);

        // Binding the same parameter on another control moves it.
        learn.bind(&registry, full(3, 7, MORPH_T)).expect("move");
        assert_eq!(learn.len(), 1);
        assert!(learn.lookup(0, 74).is_none(), "old control released");
        assert_eq!(learn.lookup(3, 7).expect("binding").param, MORPH_T);

        // Other controls are untouched.
        learn
            .bind(&registry, full(0, 74, SX))
            .expect("bind another");
        assert_eq!(learn.len(), 2);
        assert_eq!(learn.lookup(0, 74).expect("binding").param, SX);
    }

    #[test]
    fn unbind_and_unbind_param_remove_bindings() {
        let registry = registry();
        let mut learn = CcLearn::new();
        learn.bind(&registry, full(0, 74, SX)).expect("bind");
        learn.bind(&registry, full(1, 1, MORPH_T)).expect("bind");

        let removed = learn.unbind(0, 74).expect("was bound");
        assert_eq!(removed.param, SX);
        assert!(
            learn.binding_for_param(SX).is_none(),
            "the parameter is no longer bound"
        );
        assert!(learn.unbind(0, 74).is_none());
        assert_eq!(learn.len(), 1);

        let removed = learn.unbind_param(MORPH_T).expect("was bound");
        assert_eq!(removed.cc, 1);
        assert!(learn.unbind_param(MORPH_T).is_none());
        assert!(learn.is_empty());
    }

    #[test]
    fn bind_rejects_unknown_ids_and_out_of_range_addresses() {
        let registry = registry();
        let mut learn = CcLearn::new();

        let err = learn
            .bind(
                &registry,
                CcBinding::with_range(0, 1, "xform.nope", 0.0, 1.0),
            )
            .expect_err("unknown id");
        assert!(err.contains("xform.nope"));

        let err = learn
            .bind(&registry, full(16, 1, SX))
            .expect_err("channel 16");
        assert!(err.contains("channel"));
        let err = learn.bind(&registry, full(0, 128, SX)).expect_err("CC 128");
        assert!(err.contains("CC"));
        assert!(learn.is_empty(), "rejected bindings leave no trace");

        // The full legal address space is accepted.
        learn
            .bind(&registry, full(15, 127, SX))
            .expect("channel 15, CC 127");
        assert_eq!(learn.len(), 1);
    }

    #[test]
    fn a_binding_without_a_range_takes_the_spec_range_at_bind_time() {
        let registry = registry();
        let mut learn = CcLearn::new();

        let skeleton = CcBinding {
            channel: 1,
            cc: 11,
            param: PRESET.to_string(),
            ..CcBinding::default()
        };
        assert!(!skeleton.has_range());
        learn.bind(&registry, skeleton).expect("bind");
        let bound = learn.lookup(1, 11).expect("binding");
        assert_eq!((bound.min, bound.max), (0.0, 13.0), "stepped index range");

        // An explicit window is kept; an inverted one is normalised.
        learn
            .bind(&registry, CcBinding::with_range(2, 2, SX, 0.5, 3.0))
            .expect("bind");
        let window = learn.lookup(2, 2).expect("binding");
        assert_eq!((window.min, window.max), (0.5, 3.0));

        learn
            .bind(&registry, CcBinding::with_range(3, 3, SX, 3.0, -3.0))
            .expect("bind");
        let inverted = learn.lookup(3, 3).expect("binding");
        assert_eq!((inverted.min, inverted.max), (-3.0, 3.0));
    }

    #[test]
    fn an_explicit_window_narrows_the_mapped_values() {
        let registry = registry();
        let mut learn = CcLearn::new();
        learn
            .bind(&registry, CcBinding::with_range(0, 20, SX, 0.0, 2.0))
            .expect("bind");
        let mut store = store();

        assert!(apply_cc(&learn, &mut store, 0, 20, 0));
        assert_eq!(store.resolved(SX), 0.0);
        assert!(apply_cc(&learn, &mut store, 0, 20, 127));
        assert_eq!(store.resolved(SX), 2.0);
        assert!(apply_cc(&learn, &mut store, 0, 20, 64));
        let mid = store.resolved(SX);
        assert!(
            (mid - 1.0).abs() < 0.01,
            "CC 64 on [0, 2] is about 1: {mid}"
        );
    }

    #[test]
    fn a_stepped_parameter_receives_a_continuous_index() {
        let registry = registry();
        let mut learn = CcLearn::new();
        learn.bind(&registry, full(0, 30, PRESET)).expect("bind");
        let mut store = store();

        assert!(apply_cc(&learn, &mut store, 0, 30, 0));
        assert_eq!(store.resolved(PRESET), 0.0);
        assert!(apply_cc(&learn, &mut store, 0, 30, 127));
        assert_eq!(store.resolved(PRESET), 13.0);
        // Rounding the index is the caller's step; the map itself is linear.
        assert!(apply_cc(&learn, &mut store, 0, 30, 64));
        assert!((store.resolved(PRESET) - 6.55).abs() < 0.01);
    }

    #[test]
    fn cc_writes_the_automation_layer_below_a_manual_edit() {
        let registry = registry();
        let mut learn = CcLearn::new();
        learn.bind(&registry, full(0, 74, SX)).expect("bind");
        let mut store = store();

        store.set(Layer::Base, SX, 2.0).expect("base");
        assert!(apply_cc(&learn, &mut store, 0, 74, 127));
        assert_eq!(store.resolved(SX), 8.0, "CC beats the base value");

        store.set(Layer::Manual, SX, -3.0).expect("manual");
        assert_eq!(store.resolved(SX), -3.0, "a manual edit beats the CC");
        assert!(store.release(Layer::Manual, SX));
        assert_eq!(store.resolved(SX), 8.0, "the CC value resumes on release");
    }

    #[test]
    fn values_above_127_clamp_to_max_and_never_produce_nan() {
        let sx = full(0, 74, SX);
        assert_eq!(sx.map_value(200), 8.0);
        assert_eq!(sx.map_value(u8::MAX), 8.0);
        for value in 0..=u8::MAX {
            assert!(sx.map_value(value).is_finite(), "value {value}");
        }
    }

    #[test]
    fn legacy_json_without_curve_or_range_still_parses() {
        let json = r#"{"bindings":[
            {"channel":3,"cc":7,"param":"xform.sx"},
            {"channel":3,"cc":8,"param":"morph.t","min":0.25,"max":0.75}
        ]}"#;
        let learn: CcLearn = serde_json::from_str(json).expect("legacy JSON parses");
        assert_eq!(learn.len(), 2);

        let unset = learn.lookup(3, 7).expect("binding");
        assert_eq!(unset.curve, CcCurve::Linear, "curve defaulted");
        assert!(!unset.has_range(), "range stays unset until bound");

        let ranged = learn.lookup(3, 8).expect("binding");
        assert_eq!((ranged.min, ranged.max), (0.25, 0.75));
        assert_eq!(ranged.curve, CcCurve::Linear);
    }

    #[test]
    fn any_registry_class_can_be_bound() {
        let registry = registry();
        let mut learn = CcLearn::new();

        // The plugin never exposes screen/verb entries, but a standalone session may
        // bind anything in the registry: `bind` must not filter by class.
        learn
            .bind(&registry, full(0, 40, "look.exposure"))
            .expect("screen parameter binds");
        learn
            .bind(&registry, full(0, 41, "show.next"))
            .expect("verb id binds");
        assert_eq!(learn.len(), 2);

        let mut store = store();
        assert!(apply_cc(&learn, &mut store, 0, 40, 127));
        assert_eq!(store.resolved("look.exposure"), 6.0);
    }

    #[test]
    fn unready_bindings_never_write_the_store() {
        let mut store = store();
        let before = store.snapshot();

        // A range-less binding (hand-written JSON that never went through `bind`) has
        // nothing to map onto.
        let unresolved: CcLearn =
            serde_json::from_str(r#"{"bindings":[{"channel":0,"cc":5,"param":"xform.sx"}]}"#)
                .expect("parses");
        assert!(!apply_cc(&unresolved, &mut store, 0, 5, 127));

        // A binding whose parameter the store's registry does not know.
        let unknown: CcLearn = serde_json::from_str(
            r#"{"bindings":[{"channel":0,"cc":6,"param":"xform.nope","min":0.0,"max":1.0}]}"#,
        )
        .expect("parses");
        assert!(!apply_cc(&unknown, &mut store, 0, 6, 127));

        assert_eq!(store.snapshot(), before, "store untouched");
    }
}
