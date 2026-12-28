//! Registry id → graph node / parameter slot (`ParamTarget`) — S2b-04.
//!
//! The parameter registry (`owb-params`) names every signal parameter with a global id
//! (`xform.rz`, `scan.samples`, `cam.yaw`), while a graph node stores its parameters
//! positionally (`transform.rot_deg` at index 2, `scan.n` at index 0, `project.yaw` at
//! index 3). [`target_for`] is the single mapping between those two worlds: it resolves a
//! registry id against a [`Graph`] into a [`ParamTarget`], and [`write`] / [`read`] push a
//! value into (or pull it from) the resolved slot.
//!
//! # Registry id → node / param alias table
//!
//! Node selection is deterministic. First in node order unless noted; the transform
//! selector is the engine's own rule ([`crate::engine`] — `xform` node first, else the
//! last `transform` node in graph order):
//!
//! | registry id | node (kind) | module param | notes |
//! |---|---|---|---|
//! | `source.height` | `text` | `height` | first `text` node |
//! | `fit.margin` | `fit` | `margin` | first `fit` node |
//! | `xform.tx` / `ty` / `tz` | `transform` | `tx` / `ty` / `tz` | engine's transform rule |
//! | `xform.rx` / `ry` / `rz` | `transform` | `rx` / `ry` / `rot_deg` | `rz` is the legacy `rot_deg` |
//! | `xform.sx` / `sy` / `sz` | `transform` | `sx` / `sy` / `sz` | engine's transform rule |
//! | `xform.sh_xy` / `sh_xz` / `sh_yz` | `transform` | `sh_xy` / `sh_xz` / `sh_yz` | engine's transform rule |
//! | `warp.amount` | first warp node | `amount` | kinds `warp-bend` / `-twist` / `-taper` / `-spherize` |
//! | `warp.axis` | first warp node | `axis` | `None` when that node is `warp-spherize` |
//! | `warp.kind` | — | — | structural selector (names the node kind, not a slot) → `None` |
//! | `cam.mode` / `ortho_h` / `fov` / `yaw` / `pitch` / `dist` | `project` | same name | first `project` node |
//! | `resample.max_step` | `resample` | `max_step` | first `resample` node |
//! | `hatch.spacing` / `angle_deg` | `hatch` | `spacing` / `angle_deg` | first `hatch` node |
//! | `select.group` | `select-group` | `group` | first `select-group` node |
//! | `scan.samples` | `scan` | `n` | first `scan` node |
//! | `scan.order` | `scan` | `order` | first `scan` node |
//! | `scan.budget` | `scan` | `allocation` | first `scan` node |
//! | `scan.blank_samples` | `scan` | `blank_samples` | first `scan` node |
//! | `scan.blanking` | `scan` | `blanking` | screen-class; still a graph slot |
//! | `morph.t` / `morph.mode` | `morph` | `t` / `mode` | first `morph` node |
//! | `motion.amp` / `period_beats` / `phase` / `loop` / `preset` | — | — | [`ParamTarget::Motion`] |
//! | `inst.*`, `look.*`, `render.*`, `show.*`, `profile.kind` | — | — | no graph/motion home → `None` |
//!
//! Parameter indices are never hard-coded: the module descriptor
//! (`owb_graph::Registry::builtin().describe(kind)`) supplies the parameter name and
//! order, so a module re-ordering or append is followed automatically.
//!
//! # Writing and reading
//!
//! [`write`] resolves the target, clamps the value through the registry spec
//! (`owb_params::resolve`), and stores it in the node's positional parameter vector. A
//! short vector is padded with the module's own spec defaults — the same "defaults for
//! the rest" rule `owb-graph`'s `param()` helper already applies — so writing `xform.rz`
//! into a legacy 2-parameter transform node keeps `tx`/`ty` and adds the defaults before
//! the rotated slot. [`read`] returns the value the module actually sees: the stored
//! value resolved through the module spec, or its default when the vector is short.
//!
//! # Errors
//!
//! [`TargetError`] distinguishes an unknown registry id, a graph with no node of the
//! required kind, a registered id with no graph/motion home, and a node whose module
//! lacks the requested parameter. Nothing here panics on user input and nothing depends
//! on iteration order beyond the documented first/last node rules.

use std::fmt;

use owb_graph::{Graph, Registry};

/// The oscillation-level motion fields (`motion.*`), which live on [`crate::osc::OscMotion`]
/// rather than in a graph node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MotionField {
    /// `motion.amp`
    Amp,
    /// `motion.period_beats`
    PeriodBeats,
    /// `motion.phase`
    Phase,
    /// `motion.loop`
    Loop,
    /// `motion.preset`
    Preset,
}

impl MotionField {
    /// The registry id of this motion field.
    pub const fn registry_id(self) -> &'static str {
        match self {
            MotionField::Amp => "motion.amp",
            MotionField::PeriodBeats => "motion.period_beats",
            MotionField::Phase => "motion.phase",
            MotionField::Loop => "motion.loop",
            MotionField::Preset => "motion.preset",
        }
    }

    /// Resolve a registry id to its motion field, or `None` when it is not a `motion.*`
    /// field. The five ids are checked exactly (no prefix fallback).
    pub fn from_registry_id(id: &str) -> Option<Self> {
        match id {
            "motion.amp" => Some(MotionField::Amp),
            "motion.period_beats" => Some(MotionField::PeriodBeats),
            "motion.phase" => Some(MotionField::Phase),
            "motion.loop" => Some(MotionField::Loop),
            "motion.preset" => Some(MotionField::Preset),
            _ => None,
        }
    }
}

/// Where a registry id lives: a graph node's positional parameter slot, or an
/// oscillation-level motion field.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ParamTarget {
    /// A graph node parameter: `node` is the node id, `index` is the slot inside that
    /// node's own parameter vector (the index the module's `eval` receives).
    Node { node: String, index: usize },
    /// An oscillation-level motion field (`motion.*`).
    Motion(MotionField),
}

/// Why a registry id could not be read or written against a graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetError {
    /// The id is not in the parameter registry at all.
    UnknownId { id: String },
    /// The graph contains no node of the kind the id needs.
    NoSuchNode { id: String, kind: String },
    /// The id is registered but has no graph parameter slot (a motion field, a screen
    /// or verb id, or the structural `warp.kind` selector).
    NonGraphId { id: String },
    /// The selected node's module has no parameter of that name (e.g. `warp.axis` on a
    /// `warp-spherize` node).
    UnknownParam {
        id: String,
        node: String,
        param: String,
    },
}

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TargetError::UnknownId { id } => write!(f, "unknown parameter id {id:?}"),
            TargetError::NoSuchNode { id, kind } => write!(
                f,
                "parameter {id:?} needs a {kind:?} node, but the graph has none"
            ),
            TargetError::NonGraphId { id } => {
                write!(f, "parameter {id:?} has no graph parameter target")
            }
            TargetError::UnknownParam { id, node, param } => write!(
                f,
                "parameter {id:?}: node {node:?} has no parameter {param:?}"
            ),
        }
    }
}

impl std::error::Error for TargetError {}

// ---------------------------------------------------------------- alias tables

/// Transform parameter aliases: `(registry id, module param name)`. Indices come from
/// the module descriptor, not this table.
const XFORM_ALIASES: [(&str, &str); 12] = [
    ("xform.tx", "tx"),
    ("xform.ty", "ty"),
    ("xform.tz", "tz"),
    ("xform.rx", "rx"),
    ("xform.ry", "ry"),
    ("xform.rz", "rot_deg"),
    ("xform.sx", "sx"),
    ("xform.sy", "sy"),
    ("xform.sz", "sz"),
    ("xform.sh_xy", "sh_xy"),
    ("xform.sh_xz", "sh_xz"),
    ("xform.sh_yz", "sh_yz"),
];

/// Camera (`project` node) parameter aliases: registry id and module param share a name.
const CAM_ALIASES: [(&str, &str); 6] = [
    ("cam.mode", "mode"),
    ("cam.ortho_h", "ortho_h"),
    ("cam.fov", "fov"),
    ("cam.yaw", "yaw"),
    ("cam.pitch", "pitch"),
    ("cam.dist", "dist"),
];

/// Single-kind node aliases: `(registry id, node kind, module param name)`.
const NODE_ALIASES: [(&str, &str, &str); 13] = [
    ("source.height", "text", "height"),
    ("fit.margin", "fit", "margin"),
    ("resample.max_step", "resample", "max_step"),
    ("hatch.spacing", "hatch", "spacing"),
    ("hatch.angle_deg", "hatch", "angle_deg"),
    ("select.group", "select-group", "group"),
    ("scan.samples", "scan", "n"),
    ("scan.order", "scan", "order"),
    ("scan.budget", "scan", "allocation"),
    ("scan.blank_samples", "scan", "blank_samples"),
    ("scan.blanking", "scan", "blanking"),
    ("morph.t", "morph", "t"),
    ("morph.mode", "morph", "mode"),
];

/// The four warp node kinds, in module-registration order; a warp target picks the first
/// node in graph order whose kind is one of these.
const WARP_NODE_KINDS: [&str; 4] = ["warp-bend", "warp-twist", "warp-taper", "warp-spherize"];

/// Internal resolution: either a motion field or a concrete graph node index + slot.
enum Resolution {
    Motion(MotionField),
    Node { index: usize, param_index: usize },
}

/// The engine's transform-node selection rule (kept in sync with
/// `CompiledOsc::build` in `engine.rs`): the node id `xform` when it is a `transform`
/// node, otherwise the last `transform` node in graph order.
fn engine_transform_index(graph: &Graph) -> Option<usize> {
    graph
        .node_index("xform")
        .filter(|&i| graph.nodes[i].kind == "transform")
        .or_else(|| {
            graph
                .nodes
                .iter()
                .rposition(|node| node.kind == "transform")
        })
}

/// First node of `kind` in graph order.
fn first_node_of_kind(graph: &Graph, kind: &str) -> Option<usize> {
    graph.nodes.iter().position(|node| node.kind == kind)
}

/// First warp node (`warp-bend`, `warp-twist`, `warp-taper`, `warp-spherize`) in graph
/// order — the deterministic pick when a graph carries more than one.
fn first_warp_node(graph: &Graph) -> Option<usize> {
    graph
        .nodes
        .iter()
        .position(|node| WARP_NODE_KINDS.contains(&node.kind.as_str()))
}

/// Resolve a named module parameter on the node at `index` to its slot through the
/// built-in module descriptor (never a hard-coded index).
fn node_param(
    graph: &Graph,
    index: usize,
    param_name: &str,
    registry_id: &str,
) -> Result<Resolution, TargetError> {
    let node = graph
        .nodes
        .get(index)
        .ok_or_else(|| TargetError::NoSuchNode {
            id: registry_id.to_string(),
            kind: "graph".to_string(),
        })?;
    let desc = Registry::builtin()
        .describe(&node.kind)
        .ok_or_else(|| TargetError::NoSuchNode {
            id: registry_id.to_string(),
            kind: node.kind.clone(),
        })?;
    let param_index = desc
        .params
        .iter()
        .position(|spec| spec.name == param_name)
        .ok_or_else(|| TargetError::UnknownParam {
            id: registry_id.to_string(),
            node: node.id.clone(),
            param: param_name.to_string(),
        })?;
    Ok(Resolution::Node { index, param_index })
}

/// Resolve `registry_id` to a motion field or a graph slot, preserving the reason when
/// there is no target.
fn resolve(graph: &Graph, registry_id: &str) -> Result<Resolution, TargetError> {
    if let Some(field) = MotionField::from_registry_id(registry_id) {
        return Ok(Resolution::Motion(field));
    }
    if let Some(&(_, param_name)) = XFORM_ALIASES.iter().find(|(id, _)| *id == registry_id) {
        let index = engine_transform_index(graph).ok_or_else(|| TargetError::NoSuchNode {
            id: registry_id.to_string(),
            kind: "transform".to_string(),
        })?;
        return node_param(graph, index, param_name, registry_id);
    }
    if let Some(&(_, param_name)) = CAM_ALIASES.iter().find(|(id, _)| *id == registry_id) {
        let index =
            first_node_of_kind(graph, "project").ok_or_else(|| TargetError::NoSuchNode {
                id: registry_id.to_string(),
                kind: "project".to_string(),
            })?;
        return node_param(graph, index, param_name, registry_id);
    }
    if registry_id == "warp.amount" || registry_id == "warp.axis" {
        let index = first_warp_node(graph).ok_or_else(|| TargetError::NoSuchNode {
            id: registry_id.to_string(),
            kind: "warp-*".to_string(),
        })?;
        let param_name = if registry_id == "warp.amount" {
            "amount"
        } else {
            "axis"
        };
        return node_param(graph, index, param_name, registry_id);
    }
    if let Some(&(_, kind, param_name)) = NODE_ALIASES.iter().find(|(id, _, _)| *id == registry_id)
    {
        let index = first_node_of_kind(graph, kind).ok_or_else(|| TargetError::NoSuchNode {
            id: registry_id.to_string(),
            kind: kind.to_string(),
        })?;
        return node_param(graph, index, param_name, registry_id);
    }
    Err(TargetError::NonGraphId {
        id: registry_id.to_string(),
    })
}

/// Resolve a registry id against `graph`.
///
/// Returns [`ParamTarget::Node`] for graph parameters and [`ParamTarget::Motion`] for
/// the five `motion.*` ids (regardless of the graph). Returns `None` when the id has no
/// graph/motion home (`inst.*`, `look.*`, `render.*`, `show.*`, `profile.kind`), for
/// `warp.kind` — a structural selector that names a node kind, not a parameter slot —
/// and for ids unknown to this mapping.
///
/// Node selection is deterministic: `xform.*` uses the engine's own rule (node id
/// `xform` if it is a `transform` node, else the last `transform` node); `cam.*` uses the
/// first `project` node; `warp.*` uses the first node of any `warp-*` kind; every other
/// id uses the first node of its required kind in graph order. `warp.axis` is `None`
/// when the selected warp node is `warp-spherize` (which has no `axis` parameter).
pub fn target_for(graph: &Graph, registry_id: &str) -> Option<ParamTarget> {
    match resolve(graph, registry_id) {
        Ok(Resolution::Motion(field)) => Some(ParamTarget::Motion(field)),
        Ok(Resolution::Node { index, param_index }) => {
            graph.nodes.get(index).map(|node| ParamTarget::Node {
                node: node.id.clone(),
                index: param_index,
            })
        }
        Err(_) => None,
    }
}

/// Write `value` to the graph slot named by `registry_id`.
///
/// The id is looked up in the parameter registry; an unknown id is
/// [`TargetError::UnknownId`]. A graph parameter id with no matching node is
/// [`TargetError::NoSuchNode`]; a motion or non-graph id is [`TargetError::NonGraphId`].
/// The value is clamped through the registry spec (`owb_params::resolve`; a non-finite
/// value resolves to the spec default) and stored at the node's parameter slot. A short
/// parameter vector is padded up to the written slot with the module's spec defaults,
/// preserving the existing prefix. Returns the [`ParamTarget::Node`] written.
pub fn write(graph: &mut Graph, registry_id: &str, value: f64) -> Result<ParamTarget, TargetError> {
    let registry = owb_params::table::registry();
    let spec = registry
        .get(registry_id)
        .ok_or_else(|| TargetError::UnknownId {
            id: registry_id.to_string(),
        })?;
    let resolution = resolve(graph, registry_id)?;
    let Resolution::Node { index, param_index } = resolution else {
        return Err(TargetError::NonGraphId {
            id: registry_id.to_string(),
        });
    };
    let clamped = owb_params::resolve(spec, value);

    let (node_id, desc) = {
        let node = graph
            .nodes
            .get(index)
            .ok_or_else(|| TargetError::NoSuchNode {
                id: registry_id.to_string(),
                kind: "graph".to_string(),
            })?;
        let desc =
            Registry::builtin()
                .describe(&node.kind)
                .ok_or_else(|| TargetError::NoSuchNode {
                    id: registry_id.to_string(),
                    kind: node.kind.clone(),
                })?;
        (node.id.clone(), desc)
    };
    if param_index >= desc.params.len() {
        let node = &graph.nodes[index];
        return Err(TargetError::UnknownParam {
            id: registry_id.to_string(),
            node: node.id.clone(),
            param: format!("#{param_index}"),
        });
    }

    let node = graph
        .nodes
        .get_mut(index)
        .ok_or_else(|| TargetError::NoSuchNode {
            id: registry_id.to_string(),
            kind: "graph".to_string(),
        })?;
    while node.params.len() <= param_index {
        let k = node.params.len();
        let default = desc.params.get(k).map_or(0.0, |spec| spec.default);
        node.params.push(default);
    }
    node.params[param_index] = clamped;
    Ok(ParamTarget::Node {
        node: node_id,
        index: param_index,
    })
}

/// Read the current value of the graph slot named by `registry_id`.
///
/// The value is the one the module sees: a stored value resolved through the module
/// spec, or the module spec's default when the node's parameter vector is short. An
/// unknown id is [`TargetError::UnknownId`], a missing required node is
/// [`TargetError::NoSuchNode`], and a motion or non-graph id is
/// [`TargetError::NonGraphId`].
pub fn read(graph: &Graph, registry_id: &str) -> Result<f64, TargetError> {
    let registry = owb_params::table::registry();
    if registry.get(registry_id).is_none() {
        return Err(TargetError::UnknownId {
            id: registry_id.to_string(),
        });
    }
    let resolution = resolve(graph, registry_id)?;
    let Resolution::Node { index, param_index } = resolution else {
        return Err(TargetError::NonGraphId {
            id: registry_id.to_string(),
        });
    };
    let node = graph
        .nodes
        .get(index)
        .ok_or_else(|| TargetError::NoSuchNode {
            id: registry_id.to_string(),
            kind: "graph".to_string(),
        })?;
    let desc = Registry::builtin()
        .describe(&node.kind)
        .ok_or_else(|| TargetError::NoSuchNode {
            id: registry_id.to_string(),
            kind: node.kind.clone(),
        })?;
    let spec = desc
        .params
        .get(param_index)
        .ok_or_else(|| TargetError::UnknownParam {
            id: registry_id.to_string(),
            node: node.id.clone(),
            param: format!("#{param_index}"),
        })?;
    Ok(spec.resolve(node.params.get(param_index).copied()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_graph::Node;
    use owb_params::table::{
        registry, CAM_MODES, MORPH_MODES, MOTION_PRESETS, SCAN_BUDGETS, SCAN_ORDERS,
    };
    use owb_params::ParamClass;

    /// The full graph stack the signal-class test walks: `text`, `fit`, `transform`,
    /// `warp-bend`, `resample`, `hatch`, `select-group`, `project`, `morph`, `scan`.
    fn full_stack() -> Graph {
        let mut g = Graph::new();
        g.add_node(Node::new("text", "text").with_text("A"));
        g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        g.add_node(Node::new("xform", "transform").with_params(vec![0.0, 0.0, 0.0, 1.0, 1.0]));
        g.add_node(Node::new("warp", "warp-bend").with_params(vec![0.5, 1.0]));
        g.add_node(Node::new("resample", "resample").with_params(vec![0.01]));
        g.add_node(Node::new("hatch", "hatch").with_params(vec![0.05, 45.0]));
        g.add_node(Node::new("select", "select-group").with_params(vec![1.0]));
        g.add_node(
            Node::new("project", "project").with_params(vec![1.0, 2.0, 90.0, 30.0, -10.0, 7.0]),
        );
        g.add_node(Node::new("morph", "morph").with_params(vec![0.5, 1.0]));
        g.add_node(Node::new("scan", "scan").with_params(vec![128.0]));
        g
    }

    /// The module param at a resolved target: `(node kind, module ParamSpec)`.
    fn target_param(graph: &Graph, target: &ParamTarget) -> (String, owb_graph::ParamSpec) {
        let ParamTarget::Node { node, index } = target else {
            panic!("expected a node target, got {target:?}");
        };
        let node = &graph.nodes[graph
            .node_index(node)
            .unwrap_or_else(|| panic!("target node {node:?} is not in the graph"))];
        let desc = owb_graph::Registry::builtin()
            .describe(&node.kind)
            .unwrap_or_else(|| panic!("kind {:?} is not registered", node.kind));
        let spec = *desc
            .params
            .get(*index)
            .unwrap_or_else(|| panic!("index {index} out of range for kind {:?}", node.kind));
        (node.kind.clone(), spec)
    }

    fn assert_display_and_error(err: &TargetError, needle: &str) {
        let msg = err.to_string();
        assert!(msg.contains(needle), "message {msg:?} lacks {needle:?}");
        let _: &dyn std::error::Error = err;
    }

    #[test]
    fn targets_every_registry_signal_id_resolves() {
        /// Ids that are Signal-class but deliberately have no graph/motion slot.
        /// - `warp.kind` is a structural selector: it names the node kind
        /// (bend / twist / taper / spherize), not a parameter slot inside a node.
        /// - `inst.*` are instrument-voice parameters (gain, glide, keytrack,
        /// deflection, pitch_mode) on `owb-instrument`; they have no graph node.
        /// - `mix.*` are mixer gains / law (post-scan audio); no graph node.
        const NON_GRAPH_IDS: &[&str] = &[
            "warp.kind",
            "inst.gain",
            "inst.glide",
            "inst.keytrack",
            "inst.deflection",
            "inst.pitch_mode",
            "mix.gain_a",
            "mix.gain_b",
            "mix.xfade",
            "mix.law",
        ];

        let graph = full_stack();
        let registry = registry();
        let mut total = 0usize;
        let mut non_graph_seen = 0usize;
        for spec in registry.by_class(ParamClass::Signal) {
            total += 1;
            let id = spec.id;
            if id.starts_with("motion.") {
                let target =
                    target_for(&graph, id).unwrap_or_else(|| panic!("motion id {id} must resolve"));
                let ParamTarget::Motion(field) = target else {
                    panic!("motion id {id} must resolve to Motion, got {target:?}");
                };
                assert_eq!(field.registry_id(), id, "motion field id round trip");
            } else if NON_GRAPH_IDS.contains(&id) {
                assert!(
                    target_for(&graph, id).is_none(),
                    "non-graph id {id} must resolve to None"
                );
                assert_eq!(MotionField::from_registry_id(id), None);
                non_graph_seen += 1;
            } else {
                let target = target_for(&graph, id).unwrap_or_else(|| {
                    panic!("signal id {id} must resolve to a node or motion target")
                });
                let ParamTarget::Node { ref node, index } = target else {
                    panic!("signal id {id} must resolve to a node, got {target:?}");
                };
                let index_in_graph = graph
                    .node_index(node)
                    .unwrap_or_else(|| panic!("target node {node:?} for {id} is missing"));
                let node_ref = &graph.nodes[index_in_graph];
                let desc = owb_graph::Registry::builtin()
                    .describe(&node_ref.kind)
                    .unwrap_or_else(|| panic!("kind {:?} is not registered", node_ref.kind));
                let param = desc.params.get(index).unwrap_or_else(|| {
                    panic!(
                        "index {index} for {id} is out of range on {:?}",
                        node_ref.kind
                    )
                });
                assert_eq!(
                    owb_graph::modules::registry_id(&node_ref.kind, param.name),
                    Some(id),
                    "{id}: resolved param {:?}.{} must map back to the same registry id",
                    node_ref.kind,
                    param.name
                );
                // Node kind expectation: category prefixes plus the canonical
                // kind/param table for the single-kind aliases.
                if id.starts_with("xform.") {
                    assert_eq!(node_ref.kind, "transform", "{id} node kind");
                } else if id.starts_with("cam.") {
                    assert_eq!(node_ref.kind, "project", "{id} node kind");
                } else if id.starts_with("warp.") {
                    assert!(node_ref.kind.starts_with("warp-"), "{id} node kind");
                } else {
                    let expected_kind = owb_graph::modules::PARAM_REGISTRY_IDS
                        .iter()
                        .find(|(_, _, rid)| *rid == id)
                        .map(|(kind, _, _)| *kind);
                    assert_eq!(
                        Some(node_ref.kind.as_str()),
                        expected_kind,
                        "{id}: resolved node kind"
                    );
                }
            }
        }
        assert_eq!(
            total, 47,
            "the Signal-class table changed: classify every new id in this test"
        );
        assert_eq!(
            non_graph_seen,
            NON_GRAPH_IDS.len(),
            "every NON_GRAPH_IDS entry must be a live Signal id"
        );
        assert!(NON_GRAPH_IDS.contains(&"warp.kind"));
        assert!(NON_GRAPH_IDS.contains(&"inst.pitch_mode"));

        // The documented alias exceptions resolve to their exact module param names.
        let alias_param = |id: &str| {
            let target = target_for(&graph, id).unwrap_or_else(|| panic!("{id} resolves"));
            match target {
                ParamTarget::Node { node, index } => {
                    let node_ref = &graph.nodes[graph.node_index(&node).expect("node exists")];
                    let desc = owb_graph::Registry::builtin()
                        .describe(&node_ref.kind)
                        .expect("registered");
                    (node, desc.params[index].name)
                }
                other => panic!("{id}: expected a node target, got {other:?}"),
            }
        };
        assert_eq!(alias_param("xform.rz"), ("xform".into(), "rot_deg"));
        assert_eq!(alias_param("scan.samples"), ("scan".into(), "n"));
        assert_eq!(alias_param("scan.budget"), ("scan".into(), "allocation"));
        assert_eq!(alias_param("source.height"), ("text".into(), "height"));
        assert_eq!(alias_param("warp.amount"), ("warp".into(), "amount"));
        assert_eq!(alias_param("warp.axis"), ("warp".into(), "axis"));
        assert_eq!(alias_param("cam.mode"), ("project".into(), "mode"));
    }

    #[test]
    fn targets_write_and_read_round_trip() {
        let mut graph = full_stack();
        // In-range writes read back identically.
        for (id, value) in [
            ("xform.tx", 1.25),
            ("xform.rz", 45.0),
            ("cam.yaw", -30.0),
            ("scan.samples", 320.0),
            ("morph.t", 0.75),
        ] {
            let target = write(&mut graph, id, value).unwrap_or_else(|e| panic!("{id}: {e}"));
            assert!(
                matches!(target, ParamTarget::Node { .. }),
                "{id}: write must return a node target"
            );
            let got = read(&graph, id).unwrap_or_else(|e| panic!("{id}: {e}"));
            assert_eq!(got, value, "{id}: round trip");
        }

        // Out-of-range writes are clamped through the registry spec.
        for (id, raw, want) in [
            ("xform.tx", 99.0, 8.0),
            ("xform.rz", -9999.0, -3600.0),
            ("cam.yaw", 720.0, 360.0),
            ("scan.samples", 999_999.0, 65_536.0),
            ("morph.t", 5.0, 1.0),
        ] {
            write(&mut graph, id, raw).unwrap_or_else(|e| panic!("{id}: {e}"));
            assert_eq!(read(&graph, id).unwrap(), want, "{id}: clamped value");
        }
        // Non-finite input resolves to the spec default (xform.tx default 0).
        write(&mut graph, "xform.tx", f64::NAN).unwrap();
        assert_eq!(read(&graph, "xform.tx").unwrap(), 0.0);

        // A short vector is padded with the module defaults, preserving its prefix.
        let mut short = Graph::new();
        short.add_node(Node::new("xform", "transform").with_params(vec![0.5, -0.25]));
        let target = write(&mut short, "xform.rz", 30.0).expect("write pads the vector");
        assert_eq!(
            target,
            ParamTarget::Node {
                node: "xform".into(),
                index: 2
            }
        );
        assert_eq!(short.nodes[0].params, vec![0.5, -0.25, 30.0]);
        assert_eq!(read(&short, "xform.rz").unwrap(), 30.0);
        assert_eq!(read(&short, "xform.tx").unwrap(), 0.5);

        // Writing a late slot on an empty vector pads every skipped slot with its default.
        let mut empty = Graph::new();
        empty.add_node(Node::new("xform", "transform"));
        assert_eq!(
            read(&empty, "xform.rz").unwrap(),
            0.0,
            "short vector reads the module default"
        );
        assert_eq!(read(&empty, "xform.sy").unwrap(), 1.0);
        let target = write(&mut empty, "xform.sh_yz", 1.5).expect("write pads to slot 11");
        assert_eq!(
            target,
            ParamTarget::Node {
                node: "xform".into(),
                index: 11
            }
        );
        assert_eq!(
            empty.nodes[0].params,
            vec![0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.5]
        );
        assert_eq!(read(&empty, "xform.sh_yz").unwrap(), 1.5);
    }

    #[test]
    fn targets_unknown_id_and_missing_node_are_errors() {
        // Unknown registry id.
        let mut graph = full_stack();
        let before = graph.clone();
        let err = write(&mut graph, "xform.bogus", 1.0).expect_err("unknown id must fail");
        assert_eq!(
            err,
            TargetError::UnknownId {
                id: "xform.bogus".into()
            }
        );
        assert_display_and_error(&err, "xform.bogus");
        assert_eq!(
            read(&graph, "xform.bogus"),
            Err(TargetError::UnknownId {
                id: "xform.bogus".into()
            })
        );

        // A non-graph id (registered screen parameter) and a motion id both fail
        // without touching the graph.
        let non_graph = write(&mut graph, "look.exposure", 4.0).expect_err("screen id");
        assert_eq!(
            non_graph,
            TargetError::NonGraphId {
                id: "look.exposure".into()
            }
        );
        assert_display_and_error(&non_graph, "look.exposure");
        assert_eq!(
            read(&graph, "look.exposure"),
            Err(TargetError::NonGraphId {
                id: "look.exposure".into()
            })
        );
        assert_eq!(
            write(&mut graph, "motion.amp", 0.2),
            Err(TargetError::NonGraphId {
                id: "motion.amp".into()
            })
        );
        assert_eq!(
            write(&mut graph, "warp.kind", 1.0),
            Err(TargetError::NonGraphId {
                id: "warp.kind".into()
            })
        );
        assert_eq!(
            graph, before,
            "failed writes must leave the graph untouched"
        );

        // A graph with no `transform` node.
        let mut bare = Graph::new();
        bare.add_node(Node::new("text", "text").with_text("A"));
        bare.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        bare.add_node(Node::new("scan", "scan").with_params(vec![128.0]));
        let bare_before = bare.clone();
        let err = write(&mut bare, "xform.tx", 1.0).expect_err("no transform node");
        assert_eq!(
            err,
            TargetError::NoSuchNode {
                id: "xform.tx".into(),
                kind: "transform".into()
            }
        );
        assert_display_and_error(&err, "transform");
        assert_eq!(
            read(&bare, "xform.tx"),
            Err(TargetError::NoSuchNode {
                id: "xform.tx".into(),
                kind: "transform".into()
            })
        );
        assert_eq!(
            bare, bare_before,
            "a failed write leaves the graph untouched"
        );
    }

    #[test]
    fn targets_discrete_signal_ids_resolve() {
        let mut graph = full_stack();

        // `motion.preset` is a motion-level stepped field, not a node slot.
        let target = target_for(&graph, "motion.preset").expect("motion.preset resolves");
        assert_eq!(target, ParamTarget::Motion(MotionField::Preset));
        let motion_preset = registry()
            .get("motion.preset")
            .expect("motion.preset is registered");
        assert_eq!(motion_preset.discrete, Some(&MOTION_PRESETS[..]));
        assert_eq!(MOTION_PRESETS[0], "off");
        assert_eq!(motion_preset.max, 13.0);
        assert_eq!(
            write(&mut graph, "motion.preset", 1.0),
            Err(TargetError::NonGraphId {
                id: "motion.preset".into()
            })
        );

        // `cam.mode`: 0 ortho, 1 persp (module `project.mode`, stepped in the registry).
        let target = target_for(&graph, "cam.mode").expect("cam.mode resolves");
        let (kind, spec) = target_param(&graph, &target);
        assert_eq!(kind, "project");
        assert_eq!(spec.name, "mode");
        assert_eq!((spec.min, spec.max), (0.0, 1.0));
        assert_eq!(spec.default, 0.0);
        assert_eq!(CAM_MODES, ["ortho", "persp"]);
        assert_eq!(CAM_MODES[1], "persp");
        write(&mut graph, "cam.mode", 1.0).expect("cam.mode write");
        assert_eq!(read(&graph, "cam.mode").unwrap(), 1.0, "1 = persp");
        write(&mut graph, "cam.mode", 9.0).expect("cam.mode clamps");
        assert_eq!(
            read(&graph, "cam.mode").unwrap(),
            1.0,
            "out of range clamps"
        );

        // `scan.order`: 0 solve, 1 preserve (`scan.order` module param).
        let target = target_for(&graph, "scan.order").expect("scan.order resolves");
        let (kind, spec) = target_param(&graph, &target);
        assert_eq!(kind, "scan");
        assert_eq!(spec.name, "order");
        assert_eq!((spec.min, spec.max), (0.0, 1.0));
        assert_eq!(spec.default, 0.0);
        assert_eq!(SCAN_ORDERS, ["solve", "preserve"]);
        write(&mut graph, "scan.order", 1.0).expect("scan.order write");
        assert_eq!(read(&graph, "scan.order").unwrap(), 1.0, "1 = preserve");

        // `scan.budget`: 0 length, 1 time_weight, 2 uniform (`scan.allocation` param).
        let target = target_for(&graph, "scan.budget").expect("scan.budget resolves");
        let (kind, spec) = target_param(&graph, &target);
        assert_eq!(kind, "scan");
        assert_eq!(spec.name, "allocation");
        assert_eq!((spec.min, spec.max), (0.0, 2.0));
        assert_eq!(spec.default, 0.0);
        assert_eq!(SCAN_BUDGETS, ["length", "time_weight", "uniform"]);
        write(&mut graph, "scan.budget", 2.0).expect("scan.budget write");
        assert_eq!(read(&graph, "scan.budget").unwrap(), 2.0, "2 = uniform");

        // `morph.mode`: 0 pair, 1 auto, 2 single (`morph.mode` module param, default 1).
        let target = target_for(&graph, "morph.mode").expect("morph.mode resolves");
        let (kind, spec) = target_param(&graph, &target);
        assert_eq!(kind, "morph");
        assert_eq!(spec.name, "mode");
        assert_eq!((spec.min, spec.max), (0.0, 2.0));
        assert_eq!(spec.default, 1.0);
        assert_eq!(MORPH_MODES, ["pair", "auto", "single"]);
        write(&mut graph, "morph.mode", 0.0).expect("morph.mode write");
        assert_eq!(read(&graph, "morph.mode").unwrap(), 0.0, "0 = pair");
        write(&mut graph, "morph.mode", 2.0).expect("morph.mode write");
        assert_eq!(read(&graph, "morph.mode").unwrap(), 2.0, "2 = single");
    }

    #[test]
    fn targets_warp_axis_is_none_for_spherize_and_transform_rule_matches_engine() {
        // `warp.axis` exists on bend/twist/taper, but not spherize.
        let mut spherize = Graph::new();
        spherize.add_node(Node::new("warp", "warp-spherize").with_params(vec![0.5]));
        assert_eq!(
            target_for(&spherize, "warp.amount"),
            Some(ParamTarget::Node {
                node: "warp".into(),
                index: 0
            })
        );
        assert_eq!(target_for(&spherize, "warp.axis"), None);
        assert_eq!(
            write(&mut spherize, "warp.axis", 1.0),
            Err(TargetError::UnknownParam {
                id: "warp.axis".into(),
                node: "warp".into(),
                param: "axis".into()
            })
        );

        // The engine's transform rule: an `xform` id wins when it is a transform node;
        // otherwise the last transform node in graph order is chosen.
        let mut g = Graph::new();
        g.add_node(Node::new("xform", "text").with_text("A"));
        g.add_node(Node::new("first", "transform"));
        g.add_node(Node::new("second", "transform"));
        assert_eq!(
            target_for(&g, "xform.tx"),
            Some(ParamTarget::Node {
                node: "second".into(),
                index: 0
            })
        );

        // First warp node in graph order wins when there are several, and every
        // registry id's node-selection remains deterministic.
        let mut two = Graph::new();
        two.add_node(Node::new("w1", "warp-twist").with_params(vec![0.5, 2.0]));
        two.add_node(Node::new("w2", "warp-bend").with_params(vec![1.0, 0.0]));
        assert_eq!(
            target_for(&two, "warp.amount"),
            Some(ParamTarget::Node {
                node: "w1".into(),
                index: 0
            })
        );
        assert_eq!(
            target_for(&two, "warp.axis"),
            Some(ParamTarget::Node {
                node: "w1".into(),
                index: 1
            })
        );
        assert_eq!(target_for(&two, "lens.zoom"), None);
    }
}
