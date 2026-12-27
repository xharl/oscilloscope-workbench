//! owb-graph — the typed DAG layer: node/port/param model, registry, compile, per-frame
//! evaluation with memoisation, scenes, and the built-in module wrappers.
//!
//! This is architecture §5 turned into code: a module is pure w.r.t.
//! `(inputs, params, frame context)`, deterministic, does no I/O, and reports its own
//! port/param shape. Everything here is headless — no UI, no threads, no clock.
//!
//! # Design (written before the code)
//!
//! ## Values and port types
//!
//! [`Value`] is what an edge carries: `Geo` (geometry), `Frame` (a rendered transport
//! unit) or `Scalar` (a number). [`PortType`] is the static tag used to type-check a
//! graph before it runs; [`PortSpec`] names one input port; [`ParamSpec`] gives a numeric
//! parameter its range, default and [`ParamClass`] (the signal/screen split, `owb-params`,
//! `docs/live-design.md` §4.1). Parameter and port names are `&'static str`: the built-in
//! catalogue is fixed at compile time, so describing a module allocates nothing.
//!
//! Every parameter also maps to an [`owb_params`] registry id (the module-local
//! `transform.rot_deg` is the registry's `xform.rz`, and so on): the constants and the
//! mapping table (`modules::PARAM_REGISTRY_IDS`) live together in this crate, and the
//! parity test `modules_every_param_matches_its_registry_entry` keeps the two tables
//! honest — a parameter without a registry entry of the same class and numbers does not
//! pass.
//!
//! ## Modules
//!
//! ```text
//! fn name(&self) -> &str;
//! fn ports(&self) -> &[PortSpec];                 // input ports
//! fn params(&self) -> &[ParamSpec];               // numeric params, defaults included
//! fn output_type(&self) -> PortType;              // v1: exactly one output
//! fn frame_dependent(&self) -> bool;              // true => reads the frame ctx
//! fn eval(&mut self, ctx, inputs, params) -> Vec<Value>;
//! ```
//!
//! `eval` is **total**: it returns one value per output and never panics. Unusable input
//! (wrong type, too few values) yields the neutral value of the declared output type
//! ([`Value::empty`]) instead of an error — compile-time type checking is what makes that
//! branch unreachable in a well-formed graph, and a total `eval` keeps one bad parameter
//! from taking the whole builder down.
//!
//! Two deliberate narrowings of the brief's sketch, documented rather than guessed at:
//!
//! 1. `ports()` lists the **inputs** only; a module has exactly one output whose type is
//! [`Module::output_type`]. Every op in the catalogue is `A -> B`, and the single-output
//! rule makes an edge's type unambiguous without inventing output port names.
//! 2. `Module::eval` cannot see the node, so the free-form string a generator needs (the
//! text of the `text` module) travels on [`Node::text`] and is handed to the module at
//! compile time by the registry factory. `params` stays `Vec<f64>`.
//!
//! `frame_dependent` is the memoisation switch: a module that reads [`FrameCtx`] (the
//! scanner: frame index, budget, sample rate) must say so, and is then re-evaluated every
//! frame; everything else is a pure function of its inputs and is cached.
//!
//! ## The graph
//!
//! [`Node`] is `{ id, kind, params, text }`, [`Edge`] is `{ from: (node, port),
//! to: (node, port) }` — node indices into [`Graph::nodes`], port indices into the
//! target's `ports()`; the source port must be `0` (single output). [`Graph`] is the pair
//! of vectors, serde-serialisable, so a project file is a `serde_json` call away
//! ([`Graph::to_json`] / [`Graph::from_json`]).
//!
//! [`Graph::compile`] does all the checking and returns a [`Plan`]:
//!
//! - every kind exists in the [`Registry`] (`UnknownKind`);
//! - node ids are unique (`DuplicateId`);
//! - every edge endpoint exists (`NodeIndex`) and drives an existing port (`PortMissing`),
//! at most one edge per port (`PortOccupied`);
//! - the source's output type equals the port's type (`TypeMismatch`);
//! - every input port is driven (`MissingInput` — v1 has no optional ports);
//! - `params` is not longer than the module's parameter list (`ParamCount`); a short list
//! is filled from [`ParamSpec::default`], and every value is clamped into its range with
//! non-finite values replaced by the default;
//! - the nodes admit a topological order (`Cycle`, reporting the nodes left over);
//! - the **sink** is the last node (in node order) with no outgoing edge; `eval_frame`
//! returns its frame, and a sink that produces no `Frame` is `NoFrame`.
//!
//! ## Evaluation and memoisation
//!
//! A [`Plan`] owns one module instance per node, so a module may keep state across frames
//! (the morph correspondence plan is the first user). Steps run in topological order; each
//! step reads its inputs from earlier steps' stored outputs. [`Plan::node_value`] exposes
//! what any node left behind in the last evaluation, and [`Plan::eval_node`] evaluates just
//! one node's ancestor closure, so a host can read a value that is not the sink's without
//! running the sink (the project engine's morph reads the pre-scan `Geo` that way).
//!
//! The memo key of a step is a 64-bit FNV-1a hash of its **kind, text, resolved params and
//! the memo keys of its inputs**. The plan freezes the graph, so the first three never
//! change and a static subgraph collapses to a constant key after the first frame: a cache
//! hit clones nothing and recomputes nothing. A step is volatile — never cached, and it
//! makes everything downstream volatile — when it is `frame_dependent()` or when any input
//! is volatile. Editing params through [`Plan::set_params`] changes the step's key, which
//! invalidates it *and* everything downstream; nothing else needs explicit invalidation.
//!
//! ## Scenes
//!
//! [`Scene`] is a named snapshot of every node's `params` (`BTreeMap<id, Vec<f64>>`, so the
//! JSON is stable). [`Scene::capture`] reads a graph, [`Scene::apply`] writes one back, and
//! [`Scene::apply_to_plan`] applies it to a compiled plan without recompiling (architecture
//! §16.2: the audio-plane crossfade of a scene switch is out of scope here).
//!
//! ## Rules
//!
//! Deterministic (no clock, no RNG, no I/O), total (malformed graphs are [`GraphError`],
//! never a panic), and allocation-only during `eval`.

pub mod error;
pub mod graph;
pub mod modules;
pub mod scene;

#[cfg(test)]
mod tests;

use std::fmt;

use owb_core::frame::{Frame, FrameSpec};
use owb_core::geo::Geo;
use owb_params::ParamClass;

pub use error::GraphError;
pub use graph::{Edge, Graph, Node, Plan};
pub use modules::{ModuleDesc, Registry};
pub use scene::Scene;

// ---------------------------------------------------------------- Value / PortType

/// A value flowing along an edge. `Scalar` is the modulator channel (v1 ships no
/// producer for it, but the type is part of the frozen contract).
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Geo(Geo),
    Frame(Frame),
    Scalar(f64),
}

impl Value {
    /// The static port type of this value.
    pub fn ty(&self) -> PortType {
        match self {
            Value::Geo(_) => PortType::Geo,
            Value::Frame(_) => PortType::Frame,
            Value::Scalar(_) => PortType::Scalar,
        }
    }

    pub fn as_geo(&self) -> Option<&Geo> {
        match self {
            Value::Geo(g) => Some(g),
            _ => None,
        }
    }

    pub fn as_frame(&self) -> Option<&Frame> {
        match self {
            Value::Frame(f) => Some(f),
            _ => None,
        }
    }

    pub fn as_scalar(&self) -> Option<f64> {
        match self {
            Value::Scalar(s) => Some(*s),
            _ => None,
        }
    }

    /// The neutral value of `ty`: empty geometry, an empty frame, or zero.
    ///
    /// Modules return this when they cannot honour their contract, so `eval` stays total
    /// and no graph can panic the builder.
    pub fn empty(ty: PortType) -> Value {
        match ty {
            PortType::Geo => Value::Geo(Geo::new()),
            PortType::Frame => Value::Frame(Frame::new(0, 0)),
            PortType::Scalar => Value::Scalar(0.0),
        }
    }
}

/// Static type of a port, and of a module's single output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PortType {
    Geo,
    Frame,
    Scalar,
}

impl PortType {
    /// Lower-case name, used in error messages and registry dumps.
    pub fn name(self) -> &'static str {
        match self {
            PortType::Geo => "geo",
            PortType::Frame => "frame",
            PortType::Scalar => "scalar",
        }
    }
}

impl fmt::Display for PortType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One named input port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortSpec {
    pub name: &'static str,
    pub ty: PortType,
}

impl PortSpec {
    pub const fn new(name: &'static str, ty: PortType) -> Self {
        Self { name, ty }
    }
}

// -------------------------------------------------------------------- ParamSpec

/// One numeric parameter: its knob range, its default and its signal/screen class.
///
/// `class` comes from the `owb-params` registry ([`ParamClass`], `docs/live-design.md`
/// §4.1) and is required: a module parameter cannot exist without saying whether it feeds
/// the signal path (`Signal`) or only the simulated display (`Screen`). The name is local to
/// the module kind; [`modules::registry_id`] gives the registry id the spec resolves to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParamSpec {
    pub name: &'static str,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub class: ParamClass,
}

impl ParamSpec {
    pub const fn new(
        name: &'static str,
        min: f64,
        max: f64,
        default: f64,
        class: ParamClass,
    ) -> Self {
        Self {
            name,
            min,
            max,
            default,
            class,
        }
    }

    /// The value a module sees for this parameter: `raw` (or the default when the node
    /// lists fewer params), with non-finite input replaced by the default and the result
    /// clamped into `[min, max]`. The bounds are normalised, so an inverted spec still
    /// yields a value inside the intended interval.
    pub fn resolve(&self, raw: Option<f64>) -> f64 {
        let v = raw.unwrap_or(self.default);
        if !v.is_finite() {
            return self.default;
        }
        let lo = self.min.min(self.max);
        let hi = self.min.max(self.max);
        v.clamp(lo, hi)
    }
}

// --------------------------------------------------------------------- FrameCtx

/// What a module is allowed to know about *when* it is being evaluated.
///
/// The sample clock is the frame (architecture §6): `n = round(fs / fps)` samples per
/// frame, exactly. `frame * n` is the sample position of the frame start.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameCtx {
    /// Frame index (0-based) — the timeline is `f(frame)`, never wall-clock.
    pub frame: u64,
    /// Samples in this frame (the scanner's budget).
    pub n: u32,
    /// Sample rate, Hz.
    pub fs: f64,
}

impl FrameCtx {
    pub const fn new(frame: u64, n: u32, fs: f64) -> Self {
        Self { frame, n, fs }
    }

    /// From a clock spec (`N = round(fs / fps)`).
    pub fn from_spec(frame: u64, spec: &FrameSpec) -> Self {
        Self {
            frame,
            n: spec.n(),
            fs: spec.fs,
        }
    }

    /// Frame rate implied by `fs` and `n` (0 when `n` is 0).
    pub fn fps(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            self.fs / self.n as f64
        }
    }

    /// Frame period in seconds (0 when `fs` is not positive).
    pub fn period_s(&self) -> f64 {
        if self.fs > 0.0 && self.fs.is_finite() {
            self.n as f64 / self.fs
        } else {
            0.0
        }
    }
}

/// The default context of the design: 96 kHz / 60 fps = 1600 samples, frame 0.
impl Default for FrameCtx {
    fn default() -> Self {
        Self::new(0, 1600, 96_000.0)
    }
}

// ----------------------------------------------------------------------- Module

/// One node implementation. See the crate docs for the contract; in short: pure,
/// deterministic, total, and honest about whether it reads [`FrameCtx`].
pub trait Module {
    /// Kind name (matches the registry key).
    fn name(&self) -> &str;

    /// Input ports, in `inputs` order.
    fn ports(&self) -> &[PortSpec];

    /// Numeric parameters, in `params` order. Default: none.
    fn params(&self) -> &[ParamSpec] {
        &[]
    }

    /// Type of the single output value. Default: geometry.
    fn output_type(&self) -> PortType {
        PortType::Geo
    }

    /// `true` when `eval` reads `ctx`; such a module is never memoised. All the
    /// `Geo -> Geo` ops and generators are param-driven, so the default is `false`.
    fn frame_dependent(&self) -> bool {
        false
    }

    /// Evaluate one frame. Returns one value (see [`Module::output_type`]) and never
    /// panics: unusable input yields [`Value::empty`].
    fn eval(&mut self, ctx: &FrameCtx, inputs: &[Value], params: &[f64]) -> Vec<Value>;
}

// ------------------------------------------------------------------------ hashing

/// FNV-1a 64-bit offset basis (the memo-key seed).
pub(crate) const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a over bytes.
pub(crate) fn fnv_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// FNV-1a over one `u64`, byte by byte (endianness-independent, so a memo key is the same
/// on every host).
pub(crate) fn fnv_u64(mut h: u64, v: u64) -> u64 {
    for shift in [0, 8, 16, 24, 32, 40, 48, 56] {
        h ^= (v >> shift) & 0xff;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}
