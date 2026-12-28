//! Layered parameter values — one precedence resolver for every source
//! (`docs/live-design.md` §4).
//!
//! Up to five sources can write the same parameter at once; this module decides
//! which one is heard. [`Layer`] orders them, lowest to highest:
//!
//! | [`Layer`] | Written by | While it owns the id |
//! |---|---|---|
//! | [`Layer::Base`] | scene / graph base value | always (starts at the spec default) |
//! | [`Layer::Track`] | animation track / modulator (`morph.sweep`, motion tracks) | the track is running |
//! | [`Layer::Automation`] | host automation lane, CC-learn / OSC stream | the lane / stream is active |
//! | [`Layer::Trigger`] | trigger `param` action | the triggering source holds it |
//! | [`Layer::Manual`] | the GUI control being edited or latched | the edit is live |
//!
//! The **highest present layer wins**. Setting a layer for an id *shadows* every
//! lower layer without touching it; [`ParamStore::release`] clears that one layer and
//! the next lower value shows again. Lower values are never consumed, so a DAW lane on
//! `xform.rx` takes over from a motion track for as long as the lane writes and the
//! track resumes exactly where it left off when the lane lets go (§12).
//!
//! # Resolution rule
//!
//! [`ParamStore::resolved`] returns the stored value of the winning layer pushed
//! through [`ParamSpec::resolve`]: finite values clamp into `[min, max]`, non-finite
//! values fall back to the spec `default`. That happens at **read** time, through the
//! same [`crate::resolve`] the rest of the crate uses. A raw value is never clamped or
//! filtered on write, so an out-of-range or NaN automation write does not corrupt the
//! value underneath it and a released layer leaves no trace. A non-finite write in the
//! winning layer resolves to the spec default; it does **not** fall through to a lower
//! layer — the layer is present, its value is just not a number.
//!
//! `class` plays no part here: signal, screen and verb entries resolve through the
//! same code path. *What* a value may touch (a screen parameter can never alter an
//! audio sample, §4.1) is the consumer's rule, not the store's.
//!
//! # Shape
//!
//! A store is built once from a [`Registry`]: one dense `Vec<f64>` per layer plus a
//! `Vec<bool>` presence mask, both pre-sized to `registry.len()` and indexed by
//! [`Registry::index`]. Ids are found by a linear scan over the 62-entry table — no
//! `HashMap`, no hashing, no allocation; [`ParamStore::set_index`] /
//! [`ParamStore::resolved_index`] skip even that scan for callers that cache an index
//! (`Registry::index` is the bridge). Nothing allocates after construction except
//! [`ParamStore::snapshot`], which builds the capture vector on purpose (scene capture,
//! not the per-frame path; [`ParamStore::snapshot_into`] reuses a caller buffer when
//! even that matters). No `unsafe`.
//!
//! # Base layer
//!
//! [`ParamStore::new`] fills the base layer with every spec `default` and marks it
//! present, so a fresh store resolves to the table's defaults and a scene that only
//! writes tracks still has a value for every id. [`ParamStore::reset_layer`] on
//! [`Layer::Base`] restores those defaults; on any other layer it releases every id at
//! once (the values stay in memory but invisible until the next write). Releasing a
//! single [`Layer::Base`] id with [`ParamStore::release`] is allowed and makes that id
//! fall through to its spec default.

use crate::{ParamSpec, Registry};

/// Precedence layer, lowest first. The derived `Ord` *is* the precedence order:
/// `Base < Track < Automation < Trigger < Manual`, so the later variant always wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Layer {
    /// Scene / graph base value: the value a scene carries when nothing else is
    /// driving the parameter. Starts at the spec `default`.
    Base = 0,
    /// Animation track / modulator (`motion.*` presets, `morph.sweep`, keyframe/LFO/
    /// envelope tracks): owns the target while the track is running.
    Track = 1,
    /// Host automation lane / CC-learn / OSC stream: owns the target while the lane
    /// or stream is active, and hands it back on release.
    Automation = 2,
    /// Trigger `param` action: owns the target while the triggering source holds it.
    Trigger = 3,
    /// Manual GUI edit (the control is being dragged or latched): the top of the
    /// stack, beats everything until the edit ends.
    Manual = 4,
}

impl Layer {
    /// Number of layers.
    pub const COUNT: usize = 5;

    /// Every layer, lowest precedence first.
    pub const ALL: [Layer; Layer::COUNT] = [
        Layer::Base,
        Layer::Track,
        Layer::Automation,
        Layer::Trigger,
        Layer::Manual,
    ];

    /// Dense index of the layer, `0` (base) to `Layer::COUNT - 1` (manual) — also the
    /// row it occupies in a [`ParamStore`].
    pub const fn index(self) -> usize {
        self as usize
    }

    /// The layer for a dense index, `None` outside `0..Layer::COUNT`.
    pub const fn from_index(index: usize) -> Option<Layer> {
        match index {
            0 => Some(Layer::Base),
            1 => Some(Layer::Track),
            2 => Some(Layer::Automation),
            3 => Some(Layer::Trigger),
            4 => Some(Layer::Manual),
            _ => None,
        }
    }

    /// Lower-case name, as it appears in error messages and logs.
    pub const fn name(self) -> &'static str {
        match self {
            Layer::Base => "base",
            Layer::Track => "track",
            Layer::Automation => "automation",
            Layer::Trigger => "trigger",
            Layer::Manual => "manual",
        }
    }

    /// The layer named `name` (`"base"`, `"track"`, …), `None` for anything else.
    pub fn from_name(name: &str) -> Option<Layer> {
        Layer::ALL.iter().copied().find(|l| l.name() == name)
    }
}

impl std::fmt::Display for Layer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

// ------------------------------------------------------------------- ParamStore

/// The layered value store: one value per `(layer, parameter)` pair plus the
/// precedence rule that turns them into a single resolved value.
///
/// Built once from a [`Registry`] ([`ParamStore::new`]), then written by the GUI
/// (`Manual`), CC/OSC/host automation (`Automation`), triggers (`Trigger`) and
/// animation tracks (`Track`), with the scene's base values in `Base`. Reads go
/// through [`ParamStore::resolved`] / [`ParamStore::snapshot`], which clamp through
/// the [`ParamSpec`] — see the module docs for the full rule.
///
/// The store owns no locks and is plain data: one `&mut` writer at a time (the GUI
/// thread, the plugin's parameter callback) is the caller's arrangement.
#[derive(Debug, Clone)]
pub struct ParamStore {
    registry: Registry,
    /// One dense row per layer, indexed by registry index.
    values: [Vec<f64>; Layer::COUNT],
    /// Presence mask per layer: `true` means this layer holds the id.
    present: [Vec<bool>; Layer::COUNT],
}

impl ParamStore {
    /// Build a store for `registry`: every layer row is pre-sized to
    /// `registry.len()`, values start at the spec defaults and the base layer is
    /// present everywhere, so a fresh store resolves to the table's defaults.
    ///
    /// This is the only allocating call apart from [`ParamStore::snapshot`].
    pub fn new(registry: &Registry) -> Self {
        let n = registry.len();
        let specs = registry.specs();

        let mut values: [Vec<f64>; Layer::COUNT] = std::array::from_fn(|_| Vec::with_capacity(n));
        let mut present: [Vec<bool>; Layer::COUNT] = std::array::from_fn(|_| Vec::with_capacity(n));

        for layer in Layer::ALL {
            let row = layer.index();
            values[row].extend(specs.iter().map(|spec| spec.default));
            present[row].resize(n, false);
            debug_assert_eq!(values[row].len(), n);
            debug_assert_eq!(present[row].len(), n);
        }
        present[Layer::Base.index()].fill(true);

        Self {
            registry: *registry,
            values,
            present,
        }
    }

    /// The registry the store was built from.
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Number of parameters in the store (the registry length).
    pub fn len(&self) -> usize {
        self.registry.len()
    }

    /// `true` when the registry is empty (no parameter can be set).
    pub fn is_empty(&self) -> bool {
        self.registry.is_empty()
    }

    /// Set `id` in `layer` to the raw `value`, shadowing every lower layer.
    ///
    /// The value is stored **unclamped**; the clamp and the non-finite fallback happen
    /// at read time ([`ParamStore::resolved`]), so a wild automation write never
    /// destroys the value beneath it. A lower layer's value is left untouched.
    ///
    /// # Errors
    ///
    /// `Err` with a message when `id` is not in the registry (the store refuses rather
    /// than silently dropping the write). The error allocates; the success path does
    /// not.
    pub fn set(&mut self, layer: Layer, id: &str, value: f64) -> Result<(), String> {
        match self.registry.index(id) {
            Some(index) => {
                self.write(layer, index, value);
                Ok(())
            }
            None => Err(format!("unknown parameter id {id:?}")),
        }
    }

    /// Index-keyed [`ParamStore::set`]: same rules, `index` instead of an id (get it
    /// once from [`Registry::index`] and cache it).
    ///
    /// # Errors
    ///
    /// `Err` when `index >= registry.len()`.
    pub fn set_index(&mut self, layer: Layer, index: usize, value: f64) -> Result<(), String> {
        if index >= self.registry.len() {
            return Err(format!(
                "parameter index {index} is out of range ({} entries)",
                self.registry.len()
            ));
        }
        self.write(layer, index, value);
        Ok(())
    }

    /// Clear `layer` for `id`: the next lower present layer's value shows again.
    ///
    /// Returns whether the layer actually held `id` (`false` for an unknown id or a
    /// layer that was already released). Values below the layer are untouched, so
    /// set/release cycles never lose them.
    pub fn release(&mut self, layer: Layer, id: &str) -> bool {
        match self.registry.index(id) {
            Some(index) => self.release_index(layer, index),
            None => false,
        }
    }

    /// Index-keyed [`ParamStore::release`]; `false` when `index` is out of range or the
    /// layer does not hold it.
    pub fn release_index(&mut self, layer: Layer, index: usize) -> bool {
        if index >= self.registry.len() {
            return false;
        }
        std::mem::take(&mut self.present[layer.index()][index])
    }

    /// Resolve `id` to its effective value: the highest present layer's raw value
    /// clamped through the spec, or the spec `default` when no layer holds it.
    ///
    /// Unknown ids resolve to [`f64::NAN`] (a value no legal parameter can carry) so
    /// the signature stays infallible; use [`ParamStore::try_resolved`] when the
    /// `Option` is wanted.
    pub fn resolved(&self, id: &str) -> f64 {
        match self.registry.index(id) {
            Some(index) => self.resolved_index(index),
            None => f64::NAN,
        }
    }

    /// [`ParamStore::resolved`] with the unknown-id case as `None`.
    pub fn try_resolved(&self, id: &str) -> Option<f64> {
        self.registry
            .index(id)
            .map(|index| self.resolved_index(index))
    }

    /// Index-keyed [`ParamStore::resolved`]; [`f64::NAN`] for an out-of-range index.
    ///
    /// Allocation-free: the hot path for anyone iterating parameters by index.
    pub fn resolved_index(&self, index: usize) -> f64 {
        match self.registry.specs().get(index) {
            Some(spec) => self.pick(spec, index),
            None => f64::NAN,
        }
    }

    /// Every resolved value, in registry order — the scene-capture snapshot (a scene
    /// records the *resolved* value at capture time, `docs/live-design.md` §4).
    pub fn snapshot(&self) -> Vec<f64> {
        (0..self.registry.len())
            .map(|index| self.resolved_index(index))
            .collect()
    }

    /// Allocate-free variant of [`ParamStore::snapshot`]: fill `out` with resolved
    /// values in registry order and return how many were written
    /// (`min(out.len(), registry.len())`).
    ///
    /// A caller that keeps one buffer reuses it every frame; `out` may be shorter than
    /// the registry (only a prefix is written) but never longer than it in practice.
    pub fn snapshot_into(&self, out: &mut [f64]) -> usize {
        let n = out.len().min(self.registry.len());
        for (index, slot) in out.iter_mut().take(n).enumerate() {
            *slot = self.resolved_index(index);
        }
        n
    }

    /// The raw value stored in `layer` for `id`, unclamped, or `None` when that layer
    /// does not hold it. Diagnostics and tests; consumers want
    /// [`ParamStore::resolved`].
    pub fn stored(&self, layer: Layer, id: &str) -> Option<f64> {
        self.registry
            .index(id)
            .and_then(|index| self.stored_index(layer, index))
    }

    /// Index-keyed [`ParamStore::stored`].
    pub fn stored_index(&self, layer: Layer, index: usize) -> Option<f64> {
        if !self.is_present_index(layer, index) {
            return None;
        }
        Some(self.values[layer.index()][index])
    }

    /// Whether `layer` holds a value for `id`.
    pub fn is_present(&self, layer: Layer, id: &str) -> bool {
        match self.registry.index(id) {
            Some(index) => self.is_present_index(layer, index),
            None => false,
        }
    }

    /// Index-keyed [`ParamStore::is_present`]; `false` when `index` is out of range.
    pub fn is_present_index(&self, layer: Layer, index: usize) -> bool {
        index < self.registry.len() && self.present[layer.index()][index]
    }

    /// Reset one layer for every id: [`Layer::Base`] goes back to the spec defaults,
    /// every other layer is released wholesale (values stay in memory but invisible
    /// until the next write).
    pub fn reset_layer(&mut self, layer: Layer) {
        let row = layer.index();
        if layer == Layer::Base {
            let specs = self.registry.specs();
            for (value, spec) in self.values[row].iter_mut().zip(specs.iter()) {
                *value = spec.default;
            }
            self.present[row].fill(true);
        } else {
            self.present[row].fill(false);
        }
    }

    /// Drop every layer: base back to the spec defaults, all other layers released.
    /// The store then resolves to the table's defaults.
    pub fn reset(&mut self) {
        for layer in Layer::ALL {
            self.reset_layer(layer);
        }
    }

    /// Store a raw value and mark the layer present.
    fn write(&mut self, layer: Layer, index: usize, value: f64) {
        debug_assert!(index < self.registry.len(), "index checked by the caller");
        self.values[layer.index()][index] = value;
        self.present[layer.index()][index] = true;
    }

    /// Highest present layer's raw value, clamped through `spec`; the default when no
    /// layer holds `index`.
    fn pick(&self, spec: &ParamSpec, index: usize) -> f64 {
        for layer in Layer::ALL.iter().rev() {
            let row = layer.index();
            if self.present[row][index] {
                return spec.resolve(self.values[row][index]);
            }
        }
        spec.default
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table;

    /// Signal, continuous, `[-8, 8]`, default `1`.
    const SX: &str = "xform.sx";
    /// Signal, continuous, `[0, 1]`, default `0`.
    const MORPH_T: &str = "morph.t";
    /// Screen class — precedence must not care.
    const EXPOSURE: &str = "look.exposure";
    /// Verb class — precedence must not care either.
    const SHOW_NEXT: &str = "show.next";

    fn fresh() -> ParamStore {
        ParamStore::new(&table::registry())
    }

    /// A distinct, in-range value per layer (`2.0 ..= 6.0`, none of them a default of
    /// the params used below) so a wrong layer is always visible.
    fn layer_value(layer: Layer) -> f64 {
        layer.index() as f64 + 2.0
    }

    fn default_of(id: &str) -> f64 {
        table::registry()
            .get(id)
            .unwrap_or_else(|| panic!("{id} must be in the table"))
            .default
    }

    #[test]
    fn a_fresh_store_resolves_to_the_spec_defaults() {
        let registry = table::registry();
        let store = ParamStore::new(&registry);
        assert_eq!(store.len(), registry.len());
        assert!(!store.is_empty());
        for spec in registry.specs() {
            assert_eq!(store.resolved(spec.id), spec.default, "{}", spec.id);
            assert!(store.is_present(Layer::Base, spec.id), "{}", spec.id);
            for layer in [
                Layer::Track,
                Layer::Automation,
                Layer::Trigger,
                Layer::Manual,
            ] {
                assert!(!store.is_present(layer, spec.id), "{} in {layer}", spec.id);
            }
        }
    }

    #[test]
    fn every_layer_pair_resolves_to_the_higher_present_layer() {
        // Two writes to the same id: the higher layer wins; on a tie (`first == second`)
        // the write that arrived last wins. In-range values, none of them a default.
        fn last_written(first: Layer, first_value: f64, second: Layer, second_value: f64) -> f64 {
            if second >= first {
                second_value
            } else {
                first_value
            }
        }

        for low in Layer::ALL {
            for high in Layer::ALL {
                let mut forward = fresh();
                forward.set(low, SX, 3.0).unwrap();
                forward.set(high, SX, 5.0).unwrap();
                assert_eq!(
                    forward.resolved(SX),
                    last_written(low, 3.0, high, 5.0),
                    "set {low} = 3 then {high} = 5"
                );

                // Insertion order must not matter: the layer order does.
                let mut reversed = fresh();
                reversed.set(high, SX, 5.0).unwrap();
                reversed.set(low, SX, 3.0).unwrap();
                assert_eq!(
                    reversed.resolved(SX),
                    last_written(high, 5.0, low, 3.0),
                    "set {high} = 5 then {low} = 3"
                );
            }
        }
    }

    #[test]
    fn release_reverts_to_the_next_lower_value() {
        let mut store = fresh();
        for layer in Layer::ALL {
            store.set(layer, SX, layer_value(layer)).unwrap();
        }
        for layer in Layer::ALL.iter().rev() {
            assert_eq!(store.resolved(SX), layer_value(*layer), "top is {layer}");
            assert!(store.release(*layer, SX), "{layer} held {SX}");
            assert!(!store.release(*layer, SX), "{layer} releases only once");
        }
        // Every layer released: the spec default shows.
        assert_eq!(store.resolved(SX), default_of(SX));
        assert_eq!(store.resolved(SX), 1.0);
    }

    #[test]
    fn lower_values_survive_set_release_cycles() {
        let mut store = fresh();
        store.set(Layer::Base, SX, 2.0).unwrap();
        store.set(Layer::Track, SX, 4.5).unwrap();

        for cycle in 0..3 {
            store.set(Layer::Automation, SX, 6.0).unwrap();
            assert_eq!(store.resolved(SX), 6.0, "cycle {cycle}");
            assert!(store.release(Layer::Automation, SX));
            assert_eq!(store.resolved(SX), 4.5, "track resumes, cycle {cycle}");
            assert_eq!(store.stored(Layer::Base, SX), Some(2.0), "base intact");
            assert_eq!(store.stored(Layer::Track, SX), Some(4.5), "track intact");
        }

        // A higher layer can be overwritten and released repeatedly too.
        for value in [-3.0, 0.25, 7.0] {
            store.set(Layer::Manual, SX, value).unwrap();
            assert_eq!(store.resolved(SX), value);
            assert!(store.release(Layer::Manual, SX));
            assert_eq!(store.resolved(SX), 4.5);
        }
    }

    #[test]
    fn clamping_happens_at_resolve_time() {
        let mut store = fresh();
        store.set(Layer::Manual, SX, 99.0).unwrap();
        assert_eq!(store.resolved(SX), 8.0);
        assert_eq!(store.stored(Layer::Manual, SX), Some(99.0), "raw kept");
        store.set(Layer::Manual, SX, -99.0).unwrap();
        assert_eq!(store.resolved(SX), -8.0);
        assert_eq!(store.stored(Layer::Manual, SX), Some(-99.0), "raw kept");

        // A clamped high layer still shadows the lower one.
        store.release(Layer::Manual, SX);
        store.set(Layer::Base, SX, 2.0).unwrap();
        store.set(Layer::Automation, SX, 99.0).unwrap();
        assert_eq!(store.resolved(SX), 8.0);
        store.release(Layer::Automation, SX);
        assert_eq!(store.resolved(SX), 2.0, "base shows through untouched");

        // Stepped parameters clamp as indices: `motion.preset` has 14 values, 0..=13.
        store.set(Layer::Manual, "motion.preset", 99.0).unwrap();
        assert_eq!(store.resolved("motion.preset"), 13.0);
        store.set(Layer::Manual, "motion.preset", -5.0).unwrap();
        assert_eq!(store.resolved("motion.preset"), 0.0);
    }

    #[test]
    fn non_finite_values_fall_back_to_the_spec_default() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut store = fresh();
            store.set(Layer::Manual, SX, value).unwrap();
            assert_eq!(store.resolved(SX), 1.0, "{value} resolves to the default");
            let raw = store
                .stored(Layer::Manual, SX)
                .expect("the write is stored");
            assert_eq!(raw.to_bits(), value.to_bits(), "raw value kept ({value})");

            store.set(Layer::Manual, MORPH_T, value).unwrap();
            assert_eq!(store.resolved(MORPH_T), 0.0);
            store.release(Layer::Manual, MORPH_T);

            // The winning layer is present but not a number: it resolves to the spec
            // default, it does not fall through to the value underneath.
            store.set(Layer::Base, SX, 2.0).unwrap();
            store.release(Layer::Manual, SX);
            store.set(Layer::Trigger, SX, value).unwrap();
            assert_eq!(store.resolved(SX), 1.0, "{value} at trigger level");
            store.release(Layer::Trigger, SX);
            assert_eq!(store.resolved(SX), 2.0);
        }
    }

    #[test]
    fn screen_and_verb_params_resolve_through_the_same_path() {
        // Screen class: `look.exposure` is `[0.5, 6]`, default 3.6.
        let mut store = fresh();
        store.set(Layer::Base, EXPOSURE, 1.0).unwrap();
        store.set(Layer::Track, EXPOSURE, 2.0).unwrap();
        store.set(Layer::Automation, EXPOSURE, 4.0).unwrap();
        assert_eq!(store.resolved(EXPOSURE), 4.0);
        store.set(Layer::Manual, EXPOSURE, 100.0).unwrap();
        assert_eq!(store.resolved(EXPOSURE), 6.0, "clamped at resolve time");
        store.release(Layer::Manual, EXPOSURE);
        store.release(Layer::Automation, EXPOSURE);
        assert_eq!(store.resolved(EXPOSURE), 2.0);

        // Verb class: `show.next` is a momentary `[0, 1]` id.
        let mut store = fresh();
        store.set(Layer::Trigger, SHOW_NEXT, 1.0).unwrap();
        assert_eq!(store.resolved(SHOW_NEXT), 1.0);
        store.set(Layer::Trigger, SHOW_NEXT, 9.0).unwrap();
        assert_eq!(store.resolved(SHOW_NEXT), 1.0);
        store.release(Layer::Trigger, SHOW_NEXT);
        assert_eq!(store.resolved(SHOW_NEXT), 0.0);
    }

    #[test]
    fn snapshot_matches_resolved_for_every_id() {
        let registry = table::registry();
        let mut store = ParamStore::new(&registry);

        // A deterministic spread: every id gets a track value, every third also an
        // automation value, every fifth a trigger value, every seventh a manual one.
        for (index, spec) in registry.specs().iter().enumerate() {
            store
                .set_index(Layer::Track, index, spec.default + 0.25)
                .unwrap();
            if index % 3 == 0 {
                store
                    .set_index(Layer::Automation, index, spec.default - 0.25)
                    .unwrap();
            }
            if index % 5 == 0 {
                store
                    .set_index(Layer::Trigger, index, spec.default + 0.5)
                    .unwrap();
            }
            if index % 7 == 0 {
                store.set_index(Layer::Manual, index, spec.max).unwrap();
            }
        }
        // Release one layer wholesale so the snapshot also covers a mixed state.
        store.reset_layer(Layer::Trigger);

        let snapshot = store.snapshot();
        assert_eq!(snapshot.len(), registry.len());
        for (index, spec) in registry.specs().iter().enumerate() {
            assert_eq!(snapshot[index], store.resolved(spec.id), "{}", spec.id);
            assert_eq!(snapshot[index], store.resolved_index(index), "{}", spec.id);
        }

        let mut buffer = vec![f64::NAN; registry.len()];
        assert_eq!(store.snapshot_into(&mut buffer), registry.len());
        assert_eq!(buffer, snapshot);

        // A short buffer writes a prefix only.
        let mut short = [f64::NAN; 3];
        assert_eq!(store.snapshot_into(&mut short), 3);
        assert_eq!(short, snapshot[..3]);
    }

    #[test]
    fn unknown_ids_are_refused() {
        let mut store = fresh();
        assert!(store.set(Layer::Manual, "xform.nope", 1.0).is_err());
        assert!(store.set(Layer::Manual, "", 1.0).is_err());
        assert!(!store.release(Layer::Manual, "xform.nope"));
        assert_eq!(store.try_resolved("xform.nope"), None);
        assert!(store.resolved("xform.nope").is_nan());
        assert!(!store.is_present(Layer::Manual, "xform.nope"));
        assert_eq!(store.stored(Layer::Manual, "xform.nope"), None);

        // The id grammar is the registry's business: a lookalike is still unknown.
        assert!(store.set(Layer::Manual, "XFORM.SX", 1.0).is_err());

        // Index accessors refuse out-of-range indices the same way.
        let n = store.len();
        assert!(store.set_index(Layer::Manual, n, 1.0).is_err());
        assert!(store.set_index(Layer::Manual, usize::MAX, 1.0).is_err());
        assert!(!store.release_index(Layer::Manual, n));
        assert!(!store.is_present_index(Layer::Manual, n));
        assert_eq!(store.stored_index(Layer::Manual, n), None);
        assert!(store.resolved_index(n).is_nan());
        assert_eq!(store.try_resolved(SX), Some(1.0), "known ids still work");
    }

    #[test]
    fn reset_layer_restores_the_base_layer() {
        let mut store = fresh();
        for layer in Layer::ALL {
            store.set(layer, SX, layer_value(layer)).unwrap();
        }
        let order = [
            Layer::Manual,
            Layer::Trigger,
            Layer::Automation,
            Layer::Track,
        ];
        for (i, layer) in order.iter().enumerate() {
            assert_eq!(
                store.resolved(SX),
                layer_value(*layer),
                "before reset {layer}"
            );
            store.reset_layer(*layer);
            let next = order.get(i + 1).copied().unwrap_or(Layer::Base);
            assert_eq!(store.resolved(SX), layer_value(next), "after reset {layer}");
            assert!(!store.is_present(*layer, SX), "{layer} cleared wholesale");
        }

        // Base is restored to the spec default, not merely released.
        store.set(Layer::Base, SX, 5.0).unwrap();
        assert_eq!(store.resolved(SX), 5.0);
        store.reset_layer(Layer::Base);
        assert_eq!(store.resolved(SX), default_of(SX));
        assert!(store.is_present(Layer::Base, SX));

        // A wholesale reset drops every layer.
        for layer in Layer::ALL {
            store.set(layer, SX, layer_value(layer)).unwrap();
        }
        store.reset();
        assert_eq!(store.resolved(SX), default_of(SX));
        assert!(store.snapshot().iter().all(|v| v.is_finite()));
    }

    #[test]
    fn registry_index_is_dense_and_matches_the_table_order() {
        let registry = table::registry();
        for (index, spec) in registry.specs().iter().enumerate() {
            assert_eq!(registry.index(spec.id), Some(index), "{}", spec.id);
            assert_eq!(registry.specs()[index].id, spec.id);
        }
        assert_eq!(registry.index("xform.nope"), None);
        assert_eq!(registry.index(""), None);
        // The layer enum covers exactly its own indices.
        for layer in Layer::ALL {
            assert_eq!(Layer::from_index(layer.index()), Some(layer));
            assert_eq!(Layer::from_name(layer.name()), Some(layer));
            assert_eq!(layer.to_string(), layer.name());
        }
        assert_eq!(Layer::from_index(Layer::COUNT), None);
        assert_eq!(Layer::from_name("Automation"), None);
    }

    #[test]
    fn resolution_is_pure_and_repeatable() {
        let mut store = fresh();
        store.set(Layer::Automation, SX, 4.0).unwrap();
        assert_eq!(store.resolved(SX), 4.0);
        assert_eq!(store.resolved(SX), 4.0, "reads do not consume the layer");
        assert_eq!(store.stored(Layer::Automation, SX), Some(4.0));
        assert_eq!(store.snapshot(), store.snapshot());
    }
}
