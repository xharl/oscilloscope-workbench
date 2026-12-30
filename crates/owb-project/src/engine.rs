//! [`ProjectEngine`] — render a project frame at any beat, purely.
//!
//! docs/project.md §3, implemented literally:
//!
//! 1. [`Project::locate`] finds the cue covering the beat (wrapping with `loop`).
//! 2. Each side of a transition animates at its own **local beat**: the incoming cue at
//! `b − start_i`, the outgoing one at `b − start_{i−1}` (so it keeps animating past its
//! nominal length; the beat-driven motion wraps by period). Because `locate` wraps the
//! beat, local beats come from the wrapped timeline — `frame_at(b + total)` is the same
//! pose as `frame_at(b)`.
//! 3. `a = ease(progress)`.
//! 4. Compose: `cut` → the incoming frame; `blend` → weighted sample selection over the two
//! scanned frames; `morph` → a [`MorphPlan`] between the two **pre-scan** `Geo`s, each read
//! with its own side's motion at its own local beat, then the incoming scan parameters.
//! 5. `ctx.frame = floor(local_beat_s · fs / n)` per side, so the scanner's own
//! frame-indexed behaviour follows the beat too.
//!
//! # Compiled once, evaluated forever
//!
//! `ProjectEngine::new` validates the project and compiles each oscillation's graph once,
//! caching the plan. Nothing in the engine depends on evaluation order: the plan memoises
//! static nodes, `set_params` invalidates exactly the animated node's subtree, and a morph
//! correspondence plan is rebuilt from the current pair whenever that pair differs from the
//! one it was built from (docs §3 makes the pair the deterministic input), so a backwards
//! seek yields the same frame as a forwards one.
//!
//! # The morph cache
//!
//! A `MorphPlan` is a pure function of `(a_geo, b_geo, MorphMode)` — the two pre-scan
//! geometries and the mode; `amount` only enters at `eval`. Building it is the expensive
//! part of a morph frame (the stroke assignment and the offset/direction search), and the
//! geometry is beat-driven, so the cache is two levels (issue #42):
//!
//! - **The correspondence** — the stroke assignment and each pair's direction and start
//!   offset — is cached on the pair's **topology** (`TopologyKey`: stroke count, ids,
//!   point counts, closed flags; never a coordinate) and solved from a **canonical pose**:
//!   each side's geometry at its own local beat 0, with the document's recorded moves
//!   dropped for that read. A swaying side therefore keeps one correspondence for the
//!   whole window instead of re-solving (and re-flipping its seam and direction) every
//!   frame, and the answer cannot depend on which beat happened to be rendered first.
//! - **The plan geometry** at the current pose is cached separately on a bit-exact
//!   fingerprint of both sides' points (`GeoFingerprint`, below) and rebuilt with
//!   [`MorphPlan::build_with`] when the pose moves — resample + one Procrustes fit per
//!   pair, no search — so a static pair still builds one plan for the whole window and a
//!   moving pair follows its motion every frame.
//!
//! Both levels are pure: a hit reproduces exactly the frame the rebuild would have
//! produced, so seeks, loops and out-of-order evaluation stay bit-identical.
//!
//! # The pre-scan `Geo`
//!
//! A morph interpolates the two sides' **pre-scan** geometries, so the engine needs a value
//! that is not the plan's sink. `Plan::eval_node(ctx, id)` evaluates a node's ancestor
//! closure and returns its value, so reading the geometry feeding the scan does not run the
//! scan sink itself — no second plan, no wasted scan.
//!
//! The read carries the side's **own beat-driven motion** at its own local beat, exactly as
//! that side's scan does: the transform node is set to `local_beat`'s motion before the node
//! is evaluated, so a morph interpolates the two sides' animation rather than their compiled
//! base poses, and the endpoints (`a <= 0` / `a >= 1`) are that side's own cut frame at the
//! same beat. Motion is part of docs §3's "each side animates at its own local beat", and it
//! applies for the whole window (issue #35).

use std::collections::btree_map::Entry;
use std::collections::BTreeMap;
use std::path::Path;

use owb_audio::music::MusicBed;
use owb_core::frame::Frame;
use owb_core::geo::Geo;
use owb_dsp::mix::mix_into;
use owb_geom::morph::{Correspondence, MorphMode, MorphPlan};
use owb_geom::project::{project, Camera};
use owb_graph::modules::camera_for;
use owb_graph::{Edge, FrameCtx, Graph, Node, Plan, PortType, Registry, Value};
use owb_scan::{scan_frame, Allocation, Blanking, OrderMode, ScanParams};
use owb_sim::ScopeProfile;

use crate::motion::{self, MotionSpec};
use crate::osc::{MixSource, OscCamera, OscMorph, OscMorphTarget, Oscillation};
use crate::project::{automation_sample, Project, TransitionKind};
use crate::scene::SceneState;

/// The animated transform node of a graph, plus the parameters the graph was built with
/// (kept in step with a live registry override by [`ProjectEngine::write_slot`], so motion's
/// absolute `Set` writes carry the overridden base rather than undoing it).
#[derive(Debug)]
struct Transform {
    id: String,
    base: Vec<f64>,
}

/// The editor's transform-node rule on a compiled graph: node id `xform` when it is a
/// `transform` node, else the last `transform` node in graph order.
fn transform_for(graph: &Graph, plan: &Plan) -> Option<Transform> {
    let index = graph
        .node_index("xform")
        .filter(|&i| graph.nodes[i].kind == "transform")
        .or_else(|| {
            graph
                .nodes
                .iter()
                .rposition(|node| node.kind == "transform")
        });
    index.map(|i| {
        let id = graph.nodes[i].id.clone();
        let base = plan
            .params(&id)
            .map(<[f64]>::to_vec)
            .unwrap_or_else(|| vec![0.0, 0.0, 0.0, 1.0, 1.0]);
        Transform { id, base }
    })
}

/// Slot of a `cam.*` registry id in the `project` node's parameter vector.
fn cam_slot(id: &str) -> Option<usize> {
    match id {
        "cam.mode" => Some(0),
        "cam.ortho_h" => Some(1),
        "cam.fov" => Some(2),
        "cam.yaw" => Some(3),
        "cam.pitch" => Some(4),
        "cam.dist" => Some(5),
        _ => None,
    }
}

/// Resolve a variant `cam` group into `(slot, value)` pairs, clamped through the
/// parameter registry (`owb_params::resolve`).
fn resolve_cam_overrides(
    osc_name: &str,
    cam: &BTreeMap<String, f64>,
) -> Result<Vec<(usize, f64)>, String> {
    let registry = owb_params::table::registry();
    let mut out = Vec::with_capacity(cam.len());
    for (id, value) in cam {
        let slot = cam_slot(id).ok_or_else(|| {
            format!(
                "oscillation {osc_name:?}: morph target cam id {id:?} is not a camera parameter"
            )
        })?;
        let spec = registry.get(id).ok_or_else(|| {
            format!(
                "oscillation {osc_name:?}: morph target cam id {id:?} is not in the parameter registry"
            )
        })?;
        out.push((slot, owb_params::resolve(spec, *value)));
    }
    Ok(out)
}

/// Whether resolved `project` node parameters describe the identity view: ortho,
/// `ortho_h = 1`, `yaw = pitch = 0`, `dist = 5`, zero target. `fov` is perspective-only
/// and ignored, the same rule as [`OscCamera::is_identity`].
fn camera_params_identity(params: &[f64]) -> bool {
    let get = |i: usize, default: f64| params.get(i).copied().unwrap_or(default);
    get(0, 0.0).round() < 1.0
        && get(1, 1.0) == 1.0
        && get(3, 0.0) == 0.0
        && get(4, 0.0) == 0.0
        && get(5, 5.0) == 5.0
        && get(6, 0.0) == 0.0
        && get(7, 0.0) == 0.0
        && get(8, 0.0) == 0.0
}

/// Whether a variant's resolved `cam` overrides describe the identity view on top of the
/// identity base camera (`OscCamera::default()`).
fn cam_overrides_identity(overrides: &[(usize, f64)]) -> bool {
    let mut params = OscCamera::default().project_params();
    for &(slot, value) in overrides {
        if let Some(slot) = params.get_mut(slot) {
            *slot = value;
        }
    }
    camera_params_identity(&params)
}

/// The variant B branch of an oscillation-local morph: a second compiled `Plan` over a
/// clone of the graph with its fit/xform/warp overrides written in, its own transform
/// base (for motion) and the node feeding the scan geometry before the camera.
#[derive(Debug)]
struct CompiledVariant {
    plan: Plan,
    /// The variant graph, kept for `targets::target_for` on motion writes.
    graph: Graph,
    xform: Option<Transform>,
    pre_cam_id: String,
}

/// Apply `spec`'s per-parameter writes for `local_beat` to `plan`, resolving each registry
/// id through [`crate::targets::target_for`] against `graph`.
///
/// Writes are batched per node; a node whose parameter vector is unchanged is not written
/// (`plan.set_params` is skipped), which keeps the static/off fast path and the plan-build
/// counters stable. `motion.*` ids resolve to [`crate::targets::ParamTarget::Motion`] —
/// motion fields, not graph parameters — and are skipped here; a scene's `params`
/// `motion.*` entries are routed into the cue's motion [`MotionSpec`] when the engine
/// compiles the cue's scene variant ([`cue_scene_variant`]), so they never reach this
/// write pass. (A hand-built motion track targeting a `motion.*` id has no graph slot.)
fn apply_motion_to_plan(
    graph: &Graph,
    plan: &mut Plan,
    spec: &MotionSpec,
    xform: &Transform,
    local_beat: f64,
    who: &str,
) -> Result<(), String> {
    let writes = motion::parameter_writes(spec, &xform.base, local_beat);
    let mut values: BTreeMap<String, f64> = BTreeMap::new();
    for (id, value, _mode) in writes {
        values.insert(id, value);
    }
    write_param_values(graph, plan, Some(xform), &values, who, "motion")
}

/// Write `values` (registry id → raw value) into `plan`, batched per node and resolved
/// through [`crate::targets::target_for`] against `graph`.
///
/// The one write path for per-frame parameter changes — a [`MotionSpec`]'s animated ids
/// ([`apply_motion_to_plan`]) and the document's recorded automation
/// ([`CompiledOsc::apply_automation`]) — so both clamp, pad and skip a node the same way. An
/// id whose target is a node the graph does not carry is ignored (`ParamTarget::Motion` and
/// a missing node alike), and a node whose vector would not change is not written at all.
fn write_param_values(
    graph: &Graph,
    plan: &mut Plan,
    xform: Option<&Transform>,
    values: &BTreeMap<String, f64>,
    who: &str,
    what: &str,
) -> Result<(), String> {
    let registry = owb_params::table::registry();
    let mut pending: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for (id, value) in values {
        let value = *value;
        let Some(target) = crate::targets::target_for(graph, id) else {
            continue;
        };
        match target {
            crate::targets::ParamTarget::Node { node, index } => {
                let params = match pending.entry(node.clone()) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let current = plan
                            .params(&node)
                            .or_else(|| match xform {
                                Some(xform) if node == xform.id => Some(xform.base.as_slice()),
                                _ => None,
                            })
                            .map(<[f64]>::to_vec)
                            .unwrap_or_default();
                        entry.insert(current)
                    }
                };
                if params.len() <= index {
                    if let Some(node_index) = graph.node_index(&node) {
                        let modules = Registry::builtin();
                        if let Some(desc) = modules.describe(&graph.nodes[node_index].kind) {
                            while params.len() <= index {
                                let k = params.len();
                                let default = desc.params.get(k).map_or(0.0, |spec| spec.default);
                                params.push(default);
                            }
                        }
                    }
                }
                if params.len() <= index {
                    params.resize(index + 1, 0.0);
                }
                let resolved = registry
                    .get(id)
                    .map_or(value, |spec| owb_params::resolve(spec, value));
                params[index] = resolved;
            }
            crate::targets::ParamTarget::Motion(_) => {
                // `motion.*` ids are motion fields, not graph parameters; the scene-param
                // route into the cue's motion spec is [`cue_scene_variant`].
                continue;
            }
        }
    }
    for (node, params) in pending {
        let same = plan
            .params(&node)
            .is_some_and(|current| current == params.as_slice());
        if !same {
            plan.set_params(&node, &params).map_err(|err| {
                format!("oscillation {who:?}: cannot set {what} on {node:?}: {err}")
            })?;
        }
    }
    Ok(())
}

/// One cue's scene overrides resolved into a variant oscillation to compile.
///
/// A scene's `params` apply on top of the cue's oscillation: every id whose
/// [`crate::targets::target_for`] target is a graph node slot is written into a copy of the
/// oscillation's graph through [`crate::targets::write`] (clamped through the registry
/// spec, the same node selection and padding a `--param` write uses); `motion.*` ids
/// resolve to [`crate::targets::ParamTarget::Motion`] and are carried by
/// [`SceneState::motion_spec`] instead — they refine the cue's motion, not a graph node.
/// Scene ids with no graph or motion home (`look.*`, `inst.*`, `mix.*`, …) and ids whose
/// node the graph lacks touch no frame.
///
/// The scene's `motion` override (with any `motion.*` params on top) becomes the
/// oscillation's [`MotionSpec`]. `None` is returned when the scene changes nothing about the
/// frame — the graph is unchanged and the motion spec equals the oscillation's own — so the
/// cue reuses the base compiled oscillation and renders byte-identically to a cue without a
/// scene.
fn cue_scene_variant(
    base: &Oscillation,
    state: &SceneState,
    cue_index: usize,
) -> Result<Option<(Oscillation, Option<MotionSpec>)>, String> {
    let mut variant = base.clone();
    for (id, &value) in &state.params {
        match crate::targets::target_for(&variant.graph, id) {
            Some(crate::targets::ParamTarget::Node { .. }) => {
                crate::targets::write(&mut variant.graph, id, value).map_err(|err| {
                    format!(
                        "cue {cue_index} (scene {:?}): parameter {id:?}: {err}",
                        state.name
                    )
                })?;
            }
            // Motion ids are applied through `SceneState::motion_spec` below; an id with no
            // graph or motion home, or one whose node this graph lacks, is a deliberate
            // no-op (see the type docs) rather than an error.
            Some(crate::targets::ParamTarget::Motion(_)) | None => {}
        }
    }
    let own_motion = base.motion.clone();
    let scene_motion = state.motion_spec();
    let motion = (scene_motion != own_motion).then_some(scene_motion);
    if variant.graph == base.graph && motion.is_none() {
        return Ok(None);
    }
    Ok(Some((variant, motion)))
}

/// Where shape B of a local morph comes from.
#[derive(Debug)]
enum CompiledMorphTarget {
    Variant(CompiledVariant),
    Oscillation { index: usize },
}

/// One oscillation's compiled local morph (schema in `osc.rs`, semantics in live-design §4.3).
#[derive(Debug)]
struct CompiledMorph {
    spec: OscMorph,
    mode: MorphMode,
    target: CompiledMorphTarget,
    /// Resolved `(camera slot, target value)` pairs from a variant `cam` group.
    cam_overrides: Vec<(usize, f64)>,
}

/// Whether `graph` already contains a `project` (camera) node of its own.
fn has_project_node(graph: &Graph) -> bool {
    graph.nodes.iter().any(|node| node.kind == "project")
}

/// A node id for the injected camera that does not collide with any existing node id.
fn free_node_id(graph: &Graph, base: &str) -> String {
    if graph.node_index(base).is_none() {
        return base.to_string();
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}-{n}");
        if graph.node_index(&candidate).is_none() {
            return candidate;
        }
        n += 1;
    }
}

/// Clone `graph` and append a `project` node wired in series on the geometry path into the
/// scan node's geometry port, populated from `camera` (`project_params`, `use_raw = 0`).
///
/// Returns `None` when the graph cannot be injected into (no scan sink, no geometry edge,
/// or empty): the caller then compiles the original graph and the existing error path
/// reports the problem exactly as it does without a camera. Callers only reach this function
/// after confirming the graph has no `project` node of its own, so a graph with its own
/// camera keeps it (precedence: graph node over oscillation camera).
fn with_oscillation_camera(graph: &Graph, camera: &OscCamera) -> Option<Graph> {
    let n = graph.nodes.len();
    if n == 0 {
        return None;
    }
    let mut has_out = vec![false; n];
    for edge in &graph.edges {
        if edge.from.0 < n {
            has_out[edge.from.0] = true;
        }
    }
    // `Graph::compile` picks the last node with no outgoing edge as the sink; the same rule
    // identifies the scan node before the compile step.
    let scan_index = (0..n).rev().find(|&i| !has_out[i])?;
    if graph.nodes[scan_index].kind != "scan" {
        return None;
    }
    let edge_index = graph
        .edges
        .iter()
        .position(|edge| edge.to == (scan_index, 0))?;
    let geo_source = graph.edges[edge_index].from;
    let mut out = graph.clone();
    let id = free_node_id(&out, "camera");
    let camera_index = out.add_node(Node::new(id, "project").with_params(camera.project_params()));
    out.edges[edge_index] = Edge::new(geo_source, (camera_index, 0));
    out.connect((camera_index, 0), (scan_index, 0));
    Some(out)
}

/// One oscillation, compiled and ready to evaluate.
#[derive(Debug)]
struct CompiledOsc {
    name: String,
    /// The full graph; the sink is the scan node.
    plan: Plan,
    /// The compiled graph, kept for `targets::target_for` on motion writes.
    graph: Graph,
    scan_id: String,
    /// The node feeding the scan's geometry **before** the camera: when the pre-camera
    /// node is a `project` node, the node feeding its geometry input
    /// (`edges.to == (geo_index, 0)`), else the scan's geometry node.
    pre_cam_id: String,
    /// The `project` node feeding the scan (the graph's own, an injected
    /// `Oscillation.camera`, or a camera injected for a variant `cam` group).
    camera_node: Option<String>,
    /// The camera node's resolved parameters at build, before per-frame interpolation.
    camera_base: Option<Vec<f64>>,
    /// Whether `camera_node` was injected solely for a variant `cam` group, so an
    /// interpolated identity camera applies no projection.
    camera_morph_injected: bool,
    xform: Option<Transform>,
    motion: MotionSpec,
    morph: Option<CompiledMorph>,
    profile: ScopeProfile,
    /// The scan parameters of the incoming side (n already resolved).
    scan: ScanParams,
}

impl CompiledOsc {
    fn build(
        osc: &Oscillation,
        index: usize,
        project: &Project,
        n: u32,
        registry: &Registry,
        motion: Option<MotionSpec>,
    ) -> Result<Self, String> {
        let profile = ScopeProfile::by_name(&osc.profile).ok_or_else(|| {
            format!(
                "oscillation {:?}: unknown profile {:?}",
                osc.name, osc.profile
            )
        })?;
        // The oscillation-level default camera: applied only when the graph has no
        // `project` node of its own and the camera is non-identity. A graph with its own
        // `project` node keeps it (the oscillation camera is ignored); an absent or identity
        // camera compiles the graph untouched (byte-identical path).
        let base_injected = osc
            .camera
            .filter(|camera| !camera.is_identity() && !has_project_node(&osc.graph))
            .and_then(|camera| with_oscillation_camera(&osc.graph, &camera));
        let base_graph = base_injected.as_ref().unwrap_or(&osc.graph);

        // A variant `cam` group is the B camera (interpolated per frame), never a graph
        // write; but a graph with no `project` node and an identity base needs one
        // injected before compile when the target camera is non-identity.
        let cam_overrides = match osc.morph.as_ref().map(|m| &m.target) {
            Some(OscMorphTarget::Variant { cam, .. }) if !cam.is_empty() => {
                resolve_cam_overrides(&osc.name, cam)?
            }
            _ => Vec::new(),
        };
        let needs_camera_injection = !cam_overrides.is_empty()
            && !has_project_node(base_graph)
            && !cam_overrides_identity(&cam_overrides);
        let morph_injected = if needs_camera_injection {
            with_oscillation_camera(base_graph, &OscCamera::default())
        } else {
            None
        };
        let camera_morph_injected = morph_injected.is_some();
        let graph = morph_injected
            .as_ref()
            .or(base_injected.as_ref())
            .unwrap_or(&osc.graph);
        let plan = graph
            .compile(registry)
            .map_err(|err| format!("oscillation {:?}: graph does not compile: {err}", osc.name))?;
        let scan_id = plan.sink().to_string();
        let scan_index = graph.node_index(&scan_id).ok_or_else(|| {
            format!(
                "oscillation {:?}: compiled sink {:?} is not a graph node",
                osc.name, scan_id
            )
        })?;
        if graph.nodes[scan_index].kind != "scan" {
            return Err(format!(
                "oscillation {:?}: graph sink {:?} is a {:?} node, not a scan node; \
                 the oscillation cannot be played",
                osc.name, scan_id, graph.nodes[scan_index].kind
            ));
        }
        let edge = graph
            .edges
            .iter()
            .find(|edge| edge.to == (scan_index, 0))
            .ok_or_else(|| {
                format!(
                    "oscillation {:?}: scan node {:?} has no geometry input",
                    osc.name, scan_id
                )
            })?;
        let geo_index = edge.from.0;
        let geo_node = graph.nodes.get(geo_index).ok_or_else(|| {
            format!(
                "oscillation {:?}: the scan's input node {geo_index} does not exist",
                osc.name
            )
        })?;
        let geo_id = geo_node.id.clone();
        let geo_kind = geo_node.kind.clone();
        let desc = registry.describe(&geo_kind).ok_or_else(|| {
            format!(
                "oscillation {:?}: unknown kind {:?} feeding the scan",
                osc.name, geo_kind
            )
        })?;
        if desc.output != PortType::Geo {
            return Err(format!(
                "oscillation {:?}: node {:?} feeding the scan is a {:?} node, not geometry",
                osc.name, geo_id, geo_kind
            ));
        }
        let pre_cam_id = if geo_kind == "project" {
            graph
                .edges
                .iter()
                .find(|edge| edge.to == (geo_index, 0))
                .and_then(|edge| graph.nodes.get(edge.from.0))
                .map(|node| node.id.clone())
                .unwrap_or_else(|| geo_id.clone())
        } else {
            geo_id.clone()
        };
        let camera_node = if geo_kind == "project" {
            Some(geo_id.clone())
        } else {
            None
        };
        let camera_base = camera_node
            .as_ref()
            .and_then(|id| plan.params(id).map(<[f64]>::to_vec));
        let resolved = plan.params(&scan_id).map(<[f64]>::to_vec).ok_or_else(|| {
            format!(
                "oscillation {:?}: scan node {:?} lost its parameters",
                osc.name, scan_id
            )
        })?;
        let scan = scan_params(&resolved, n, profile.fs);

        // The editor's convention: `xform`, else the last transform node in graph order.
        // A cue scene override supplies the motion spec; without one the oscillation's own
        // `OscMotion` converts to its canonical `MotionSpec`.
        let motion = motion.unwrap_or_else(|| osc.motion.clone());
        let xform = transform_for(graph, &plan);
        if !motion.is_off() && xform.is_none() {
            return Err(format!(
                "oscillation {:?}: motion {:?} needs a transform node, but the graph has none",
                osc.name, motion.preset
            ));
        }

        let morph = match &osc.morph {
            None => None,
            Some(spec) => {
                let mode = spec.mode.morph_mode();
                let target = match &spec.target {
                    OscMorphTarget::Variant {
                        fit,
                        xform: xform_group,
                        warp,
                        cam: _,
                    } => {
                        // B is the same source through its own fit/xform/warp override set
                        // (with the same `Oscillation.camera` injection s2b-03 applies). The
                        // `cam` group is the interpolated camera, never a graph write.
                        let mut b_graph = base_injected
                            .as_ref()
                            .map(|graph| graph.clone())
                            .unwrap_or_else(|| osc.graph.clone());
                        for (group, values) in
                            [("fit", fit), ("xform", xform_group), ("warp", warp)]
                        {
                            for (id, value) in values {
                                crate::targets::write(&mut b_graph, id, *value).map_err(|err| {
                                    format!(
                                        "oscillation {:?}: morph target {group} override {id:?}: \
                                         {err}",
                                        osc.name
                                    )
                                })?;
                            }
                        }
                        let b_plan = b_graph.compile(registry).map_err(|err| {
                            format!(
                                "oscillation {:?}: morph variant graph does not compile: {err}",
                                osc.name
                            )
                        })?;
                        let b_scan_id = b_plan.sink().to_string();
                        let b_scan_index = b_graph.node_index(&b_scan_id).ok_or_else(|| {
                            format!(
                                "oscillation {:?}: morph variant compiled sink {b_scan_id:?} is \
                                 not a graph node",
                                osc.name
                            )
                        })?;
                        if b_graph.nodes[b_scan_index].kind != "scan" {
                            return Err(format!(
                                "oscillation {:?}: morph variant graph sink {b_scan_id:?} is a \
                                 {:?} node, not a scan node",
                                osc.name, b_graph.nodes[b_scan_index].kind
                            ));
                        }
                        let b_edge = b_graph
                            .edges
                            .iter()
                            .find(|edge| edge.to == (b_scan_index, 0))
                            .ok_or_else(|| {
                                format!(
                                    "oscillation {:?}: morph variant scan node {b_scan_id:?} \
                                     has no geometry input",
                                    osc.name
                                )
                            })?;
                        let b_geo_index = b_edge.from.0;
                        let b_geo_node = b_graph.nodes.get(b_geo_index).ok_or_else(|| {
                            format!(
                                "oscillation {:?}: morph variant scan input node {b_geo_index} \
                                 does not exist",
                                osc.name
                            )
                        })?;
                        let b_geo_id = b_geo_node.id.clone();
                        let b_geo_kind = b_geo_node.kind.clone();
                        let b_pre_cam_id = if b_geo_kind == "project" {
                            b_graph
                                .edges
                                .iter()
                                .find(|edge| edge.to == (b_geo_index, 0))
                                .and_then(|edge| b_graph.nodes.get(edge.from.0))
                                .map(|node| node.id.clone())
                                .unwrap_or_else(|| b_geo_id.clone())
                        } else {
                            b_geo_id
                        };
                        let b_xform = transform_for(&b_graph, &b_plan);
                        CompiledMorphTarget::Variant(CompiledVariant {
                            plan: b_plan,
                            graph: b_graph,
                            xform: b_xform,
                            pre_cam_id: b_pre_cam_id,
                        })
                    }
                    OscMorphTarget::Oscillation { name } => {
                        let other = project
                            .oscillations
                            .iter()
                            .position(|other| &other.name == name)
                            .ok_or_else(|| {
                                format!(
                                    "oscillation {:?}: morph target names unknown oscillation \
                                     {name:?}",
                                    osc.name
                                )
                            })?;
                        if other == index {
                            return Err(format!(
                                "oscillation {:?}: morph target must not name the oscillation \
                                 itself",
                                osc.name
                            ));
                        }
                        CompiledMorphTarget::Oscillation { index: other }
                    }
                };
                Some(CompiledMorph {
                    spec: spec.clone(),
                    mode,
                    target,
                    cam_overrides,
                })
            }
        };

        Ok(Self {
            name: osc.name.clone(),
            plan,
            graph: graph.clone(),
            scan_id,
            pre_cam_id,
            camera_node,
            camera_base,
            camera_morph_injected,
            xform,
            motion,
            morph,
            profile,
            scan,
        })
    }

    /// The variant B branch's pre-camera geometry at `local_beat`, with B's own motion
    /// written onto B's overridden transform base (A applies the same [`MotionSpec`]).
    fn variant_geo(
        &mut self,
        local_beat: f64,
        frame_index: u64,
        n: u32,
        fs: f64,
    ) -> Result<Geo, String> {
        let motion = self.motion.clone();
        let name = self.name.clone();
        let Some(morph) = self.morph.as_mut() else {
            return Err(format!(
                "oscillation {name:?}: has no morph, cannot read its variant geometry"
            ));
        };
        let CompiledMorphTarget::Variant(variant) = &mut morph.target else {
            return Err(format!(
                "oscillation {name:?}: morph target is not a variant"
            ));
        };
        let CompiledVariant {
            plan,
            graph,
            xform,
            pre_cam_id,
        } = variant;
        if let Some(xform) = xform.as_ref() {
            apply_motion_to_plan(graph, plan, &motion, xform, local_beat, &name)?;
        }
        let ctx = FrameCtx::new(frame_index, n, fs);
        let id = pre_cam_id.clone();
        let value = plan.eval_node(&ctx, &id).and_then(Value::as_geo).cloned();
        value.ok_or_else(|| {
            format!(
                "oscillation {name:?}: variant pre-camera node {id:?} did not yield geometry \
                 at local beat {local_beat}"
            )
        })
    }

    /// Write this oscillation's motion parameter writes for `local_beat` through
    /// [`apply_motion_to_plan`].
    ///
    /// The one place motion enters a plan, used by both the scan (`side_frame`)
    /// and the pre-scan geometry read (`osc_geo`), so the geometry a morph
    /// interpolates is exactly the geometry that side's own frame scans.
    fn set_motion(&mut self, local_beat: f64) -> Result<(), String> {
        let CompiledOsc {
            graph,
            plan,
            motion,
            xform,
            name,
            ..
        } = self;
        let Some(xform) = xform.as_ref() else {
            return Ok(());
        };
        apply_motion_to_plan(graph, plan, motion, xform, local_beat, name.as_str())
    }

    /// Write the document's recorded moves in force this frame (`values`, registry id → raw
    /// value) into this plan, through the same [`write_param_values`] path a motion write
    /// uses.
    ///
    /// Applied **after** [`CompiledOsc::set_motion`], so a recorded move wins over the
    /// motion track that would write the same id (`docs/live-design.md` §4: automation sits
    /// above the animation track). A transform is not required: an id whose node the graph
    /// carries is written, whether or not this oscillation has an `xform` node.
    fn apply_automation(&mut self, values: Option<&BTreeMap<String, f64>>) -> Result<(), String> {
        let Some(values) = values else {
            return Ok(());
        };
        if values.is_empty() {
            return Ok(());
        }
        let CompiledOsc {
            graph,
            plan,
            xform,
            name,
            ..
        } = self;
        write_param_values(
            graph,
            plan,
            xform.as_ref(),
            values,
            name.as_str(),
            "automation",
        )
    }
}

/// The scan module's parameter mapping, shared with the compiled [`ScanParams`].
///
/// Matches `owb_graph::modules::ScanModule`: `n` comes from the project budget (validated
/// equal to the node's own positive `n`), then order (0 solve, 1 preserve), allocation
/// (0 length, 1 time-weight, 2 uniform), blanking (0 hard jump, 1 z-blank) and the blank
/// sample count. `slew_limit` and `prefilter_hz` are the module's absent options.
fn scan_params(resolved: &[f64], n: u32, fs: f64) -> ScanParams {
    let get = |i: usize| resolved.get(i).copied().unwrap_or(0.0);
    ScanParams {
        n,
        allocation: match get(2).round() as i64 {
            1 => Allocation::TimeWeight,
            2 => Allocation::Uniform,
            _ => Allocation::Length,
        },
        order: match get(1).round() as i64 {
            1 => OrderMode::Preserve,
            _ => OrderMode::Solve,
        },
        blank_samples: get(4).round().max(0.0) as u32,
        blanking: match get(3).round() as i64 {
            1 => Blanking::ZBlank,
            _ => Blanking::HardJump,
        },
        slew_limit: None,
        prefilter_hz: None,
        fs,
    }
}

/// A cheap identity for an evaluated [`Geo`], compared by **content** (its pose).
///
/// The morph **plan** is reused only while both of its inputs are still the same geometry,
/// so the engine needs to compare two `Geo`s that were evaluated separately. Equality of
/// the value (`Geo: PartialEq`) would be exact but would mean keeping both geometries alive
/// and re-walking them point by point anyway; a pointer or an allocation address is simply
/// wrong — the engine evaluates a fresh `Geo` every frame, so the address changes even when
/// the geometry does not, and an allocator may hand a freed address to a different geometry.
///
/// This fingerprints the bytes [`MorphPlan::build_with`] actually reads: the stroke count,
/// and per stroke its `id`, `closed` flag, `weight` bits, `group`, its point count, and the
/// `f64` bits of every point's `x`, `y`, `z`. Two lanes with different multipliers and seeds
/// run over that word stream (a 128-bit key), and the stroke count and the total point count
/// are also carried outside the hash, so a collision has to reproduce both a hash pair and
/// the shape. For the window-sized geometries here (10²–10⁴ `f64` words) a same-shape
/// collision needs a deliberate two-lane preimage; the only cost of a false hit would be one
/// frame scanning a correspondence applied to a slightly different pose, and the tests pin
/// that every structural change (one coordinate bit, one point, one `closed` flag, one
/// weight) separates.
///
/// It keys the **pose** only (issue #42): the expensive correspondence search is keyed on
/// [`TopologyKey`], so a swaying side still rebuilds this plan — the geometry is its pose —
/// while keeping the correspondence it was built from.
///
/// `Geo::version` is deliberately not part of it: it is a monotonic mutation counter rather
/// than geometry, the scanner does not read it, and including it would turn every
/// re-evaluated-but-identical `Geo` into a false miss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GeoFingerprint {
    /// The two hash lanes over the geometry's words.
    hashes: [u64; 2],
    /// Number of strokes, also kept outside the hash.
    strokes: u32,
    /// Total number of points over all strokes, also kept outside the hash.
    points: u64,
}

/// A cheap identity for the **topology** of an evaluated [`Geo`] — never a coordinate.
///
/// This is what the morph **correspondence** is cached on (issue #42). A correspondence
/// (which `a` stroke pairs with which `b` stroke, each pair's direction and cyclic start
/// offset) is derived from the two geometries' shapes, so a beat-driven motion pose would
/// otherwise re-solve it every frame: re-run the assignment and the offset/direction search
/// on a slightly swaying copy of the same design, whose winner can flip from frame to frame
/// and take the seam and the direction with it.
///
/// The key is the stroke count and, per stroke, its `id`, `closed` flag, `group` and point
/// count — everything the correspondence's structure depends on, nothing a pose moves.
///
/// The correspondence is solved from a **canonical pose** instead of the rendered one — each
/// side's geometry at its own local beat 0, with the document's recorded moves dropped
/// ([`ProjectEngine::canonical_geos`]) — which is what keeps `frame_at` a pure function of
/// the beat: solve it from whichever pose was rendered first and the answer would depend on
/// visit order. Two consequences worth stating: a static pair solves once for the whole
/// window (as before), and a pair with a swaying side also solves **once**, keeping one
/// correspondence for the whole window while its geometry is re-read every frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TopologyKey {
    /// The two hash lanes over the geometry's topology words.
    hashes: [u64; 2],
    /// Number of strokes, also kept outside the hash.
    strokes: u32,
    /// Total number of points over all strokes, also kept outside the hash.
    points: u64,
}

/// Two-lane streaming hash: FNV-1a 64 in one lane, a rotate-multiply lane with a different
/// multiplier and seed in the other.
#[derive(Debug, Clone, Copy)]
struct Fingerprint {
    hashes: [u64; 2],
}

impl Fingerprint {
    fn new() -> Self {
        // FNV-1a 64's offset basis, and the golden-ratio odd constant for the second lane.
        Self {
            hashes: [0xcbf2_9ce4_8422_2325, 0x9e37_79b9_7f4a_7c15],
        }
    }

    fn word(&mut self, word: u64) {
        self.hashes[0] = (self.hashes[0] ^ word).wrapping_mul(0x0000_0100_0000_01b3);
        self.hashes[1] = (self.hashes[1] ^ word)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(29);
    }
}

/// The pose fingerprint of `geo`; see [`GeoFingerprint`] for what is included and why.
fn fingerprint(geo: &Geo) -> GeoFingerprint {
    let mut hasher = Fingerprint::new();
    // Domain separation, so a geometry's stream can never be confused with another type's.
    hasher.word(0x6765_6f31);
    let mut points = 0u64;
    hasher.word(geo.strokes.len() as u64);
    for stroke in &geo.strokes {
        hasher.word(u64::from(stroke.id.0));
        hasher.word(u64::from(stroke.closed));
        hasher.word(u64::from(stroke.weight.to_bits()));
        hasher.word(u64::from(stroke.group));
        hasher.word(stroke.pts.len() as u64);
        points += stroke.pts.len() as u64;
        for p in &stroke.pts {
            hasher.word(p[0].to_bits());
            hasher.word(p[1].to_bits());
            hasher.word(p[2].to_bits());
        }
    }
    GeoFingerprint {
        hashes: hasher.hashes,
        strokes: u32::try_from(geo.strokes.len()).unwrap_or(u32::MAX),
        points,
    }
}

/// The topology key of `geo`; see [`TopologyKey`] for what is included and why.
fn topology(geo: &Geo) -> TopologyKey {
    let mut hasher = Fingerprint::new();
    // Domain separation from the pose fingerprint: the two keys are never interchangeable.
    hasher.word(0x746f_7031);
    let mut points = 0u64;
    hasher.word(geo.strokes.len() as u64);
    for stroke in &geo.strokes {
        hasher.word(u64::from(stroke.id.0));
        hasher.word(u64::from(stroke.closed));
        hasher.word(u64::from(stroke.group));
        hasher.word(stroke.pts.len() as u64);
        points += stroke.pts.len() as u64;
    }
    TopologyKey {
        hashes: hasher.hashes,
        strokes: u32::try_from(geo.strokes.len()).unwrap_or(u32::MAX),
        points,
    }
}

/// What a cached morph **correspondence** was solved on: the mode plus each side's
/// topology — no coordinates (issue #42).
///
/// `MorphMode` is constant (`Auto`) today; it is in the key because the correspondence is a
/// function of it, so a future mode switch cannot silently reuse the wrong pairing. The cue
/// pair, the transition identity and the **pose** are not in the key: the correspondence does
/// not depend on them, so a moving window keeps one correspondence and two windows
/// evaluating the same shapes may share it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MorphKey {
    mode: MorphMode,
    a: TopologyKey,
    b: TopologyKey,
}

/// Which of the engine's two morph slots a lookup is for: the cross-cue transition morph
/// or an oscillation's own (local) morph. They keep separate caches — one slot each, so an
/// interleaving cue simply re-solves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MorphSlot {
    Cross,
    Local,
}

/// The cached morph state for one topology: the correspondence solved on it, plus the plan
/// geometry last built for a pose of it.
#[derive(Debug)]
struct MorphCache {
    /// The topology the correspondence was solved on.
    key: MorphKey,
    /// The correspondence, solved once from the canonical pose.
    corr: Correspondence,
    /// Pose fingerprints of the pair the plan below was built from.
    pose: Option<[GeoFingerprint; 2]>,
    /// The plan built from `corr` at `pose`.
    plan: Option<MorphPlan>,
}

/// How the canonical pose of a morph pair is re-read when its correspondence is solved:
/// the cross-cue pair (outgoing cue's and incoming cue's oscillation with their spans) or an
/// oscillation's own local morph.
#[derive(Debug, Clone, Copy)]
enum CanonicalPair {
    Cross {
        out_osc: usize,
        out_span: f64,
        in_osc: usize,
        in_span: f64,
    },
    Local {
        osc: usize,
        span: f64,
    },
}

/// `[shape_x, shape_y, music_l, music_r]` of the identity gains (`MixGains::SHAPE_ONLY`).
const SHAPE_ONLY_GAINS: [f32; 4] = [1.0, 1.0, 0.0, 0.0];

/// One project, compiled: the engine behind `frame_at`.
#[derive(Debug)]
pub struct ProjectEngine {
    project: Project,
    /// Samples per frame every oscillation scans to.
    n: u32,
    oscs: Vec<CompiledOsc>,
    /// Cue index -> index into `oscs`.
    cue_osc: Vec<usize>,
    /// The cross-cue morph state: its correspondence (keyed on the pair's topology) and the
    /// plan geometry last built for a pose of it.
    morph_cache: Option<MorphCache>,
    /// The oscillation-local morph state, kept apart from the cross-cue cache (one slot
    /// each, so an interleaving cue simply re-solves).
    local_morph_cache: Option<MorphCache>,
    /// How many `MorphPlan`s this engine has built: observability and test counter, not API.
    morph_plan_builds: u64,
    /// How many morph **correspondences** this engine has solved: the expensive search, done
    /// once per topology (issue #42). Observability and test counter, not API.
    morph_correspondence_solves: u64,
    /// The channel-B bed cache for document file mixes: `(path, fs bits, bed)`, reloaded
    /// when the path or the stream rate changes (the live music-bed rule, one slot).
    mix_bed: Option<(String, u64, MusicBed)>,
    /// The document mixer notes (`stream` is Rack-only; `mute` silences the output), one
    /// line per oscillation for the caller to print once per project.
    mix_notes: Vec<String>,
    /// The mixer gains applied to the last frame [`ProjectEngine::frame_at`] rendered,
    /// `[shape_x, shape_y, music_l, music_r]` — the identity gains when the cue's
    /// oscillation has no mix block (or a mute/idle one). The editor echoes it in the
    /// frame header so the HUD shows what the document mixer actually applied.
    last_mix: [f32; 4],
    /// The recorded moves in force at the beat being rendered, set at the top of
    /// [`ProjectEngine::frame_at`] from `Project::automation`. `None` (no take) leaves the
    /// frame path exactly as it was — a project without automation renders bit-identically
    /// to one written before the feature existed.
    automation_now: Option<BTreeMap<String, f64>>,
    /// Registry overrides currently applied to the compiled plans
    /// ([`ProjectEngine::apply_param_overrides`]), keyed by registry id, with the slots
    /// each one replaced and the value those slots carried before the override.
    param_overrides: BTreeMap<String, AppliedOverride>,
}

/// One registry override applied to the compiled plans: the value last written and, per
/// compiled oscillation, the node slot it replaced plus the slot's pre-override value (so
/// releasing the id restores the graph's authored parameter).
#[derive(Debug, Clone, PartialEq)]
struct AppliedOverride {
    value: f64,
    slots: Vec<AppliedSlot>,
}

/// One node slot an override wrote: `osc` indexes the compiled oscillation table, `node`
/// the graph node id and `index` the slot in that node's parameter vector. `base` is what
/// the slot carried before the first override (the value a release restores).
#[derive(Debug, Clone, PartialEq)]
struct AppliedSlot {
    osc: usize,
    node: String,
    index: usize,
    base: f64,
}

impl ProjectEngine {
    /// Validate `project` and compile every oscillation's graph with the built-in
    /// catalogue.
    pub fn new(project: &Project) -> Result<Self, String> {
        Self::with_registry(project, &Registry::builtin())
    }

    /// [`ProjectEngine::new`] for an in-memory draft: the one rule relaxed is "a project
    /// has at least one cue" ([`Project::validate_draft`]), so the workbench's empty
    /// untitled SEQ document has an engine. It renders nothing until a cue exists —
    /// [`ProjectEngine::frame_at`] refuses such a project with a message.
    pub fn new_draft(project: &Project) -> Result<Self, String> {
        Self::compile(project, &Registry::builtin(), false)
    }

    /// [`ProjectEngine::new`] with a host-supplied module catalogue.
    pub fn with_registry(project: &Project, registry: &Registry) -> Result<Self, String> {
        Self::compile(project, registry, true)
    }

    /// The shared constructor: `require_cues` picks [`Project::validate`] (a document)
    /// or [`Project::validate_draft`] (the untitled draft).
    fn compile(project: &Project, registry: &Registry, require_cues: bool) -> Result<Self, String> {
        if require_cues {
            project.validate()?;
        } else {
            project.validate_draft()?;
        }
        let n = project.samples_per_frame(registry)?;
        let mut oscs = Vec::with_capacity(project.oscillations.len());
        for (i, osc) in project.oscillations.iter().enumerate() {
            oscs.push(CompiledOsc::build(osc, i, project, n, registry, None)?);
        }
        let mut cue_osc = Vec::with_capacity(project.cues.len());
        // (base oscillation index, scene name) -> compiled index: two cues showing the
        // same oscillation with the same scene share one compiled scene variant.
        let mut scene_variants: BTreeMap<(usize, String), usize> = BTreeMap::new();
        for (i, cue) in project.cues.iter().enumerate() {
            // A cue naming only a scene borrows the scene's oscillation (`cue_oscillation`).
            let oscillation = project.cue_oscillation(cue).ok_or_else(|| {
                format!(
                    "cue {i}: cannot resolve an oscillation (oscillation {:?}, scene {:?})",
                    cue.oscillation, cue.scene
                )
            })?;
            let base_index = project
                .oscillations
                .iter()
                .position(|other| other.name == oscillation.name)
                .ok_or_else(|| format!("cue {i}: unknown oscillation {:?}", oscillation.name))?;
            let index = match cue.scene.as_deref() {
                None => base_index,
                Some(scene_name) => {
                    let key = (base_index, scene_name.to_string());
                    if let Some(&index) = scene_variants.get(&key) {
                        index
                    } else {
                        let state = SceneState::for_cue(project, cue)
                            .map_err(|err| format!("cue {i}: {err}"))?;
                        let compiled = match cue_scene_variant(oscillation, &state, i)? {
                            Some((variant, motion)) => {
                                let index = oscs.len();
                                oscs.push(CompiledOsc::build(
                                    &variant, base_index, project, n, registry, motion,
                                )?);
                                index
                            }
                            // A scene with no graph or motion override reuses the
                            // oscillation's own plan, so its frames are byte-identical.
                            None => base_index,
                        };
                        scene_variants.insert(key, compiled);
                        compiled
                    }
                }
            };
            cue_osc.push(index);
        }
        let mix_notes = project.mix_notes();
        Ok(Self {
            project: project.clone(),
            n,
            oscs,
            cue_osc,
            morph_cache: None,
            local_morph_cache: None,
            morph_plan_builds: 0,
            morph_correspondence_solves: 0,
            mix_bed: None,
            mix_notes,
            last_mix: SHAPE_ONLY_GAINS,
            automation_now: None,
            param_overrides: BTreeMap::new(),
        })
    }

    /// The mixer gains applied to the last frame [`ProjectEngine::frame_at`] rendered,
    /// `[shape_x, shape_y, music_l, music_r]`: the identity gains `[1, 1, 0, 0]` when the
    /// cue's oscillation carries no mixer block (or one that leaves the signal untouched).
    pub fn last_mix_gains(&self) -> [f32; 4] {
        self.last_mix
    }

    /// The project the engine was built from.
    pub fn project(&self) -> &Project {
        &self.project
    }

    /// Override the transport tempo and loop flag the engine renders with — the preview
    /// editor's unsaved bpm / loop edits (`project_transport`). The file is untouched:
    /// `project_save` writes the same values when the document is saved. A non-finite or
    /// non-positive `bpm` is refused and changes nothing.
    pub fn set_transport(&mut self, bpm: f64, looping: bool) -> Result<(), String> {
        if !(bpm.is_finite() && bpm > 0.0) {
            return Err(format!("bpm {bpm} is not a finite positive number"));
        }
        self.project.bpm = bpm;
        self.project.looping = looping;
        Ok(())
    }

    /// The document mixer notes, one line per oscillation in document order: a `stream`
    /// channel-B source is Rack-only and a `mute` silences the output. A consumer prints
    /// these once per project (never per frame).
    pub fn mix_notes(&self) -> &[String] {
        &self.mix_notes
    }

    /// The one frame budget every oscillation scans to.
    pub fn samples_per_frame(&self) -> u32 {
        self.n
    }

    /// How many registry ids currently override a compiled plan
    /// ([`ProjectEngine::apply_param_overrides`]); `0` is the untouched-document state.
    pub fn param_override_ids(&self) -> usize {
        self.param_overrides.len()
    }

    /// Apply the live registry overrides — the session's non-base parameter-store layers
    /// (trigger `param` rows, latched tap modulators, automation) — to every compiled
    /// oscillation plan.
    ///
    /// The map is the full desired set, not a delta: an id in the map is written into the
    /// node slot its [`crate::targets::target_for`] resolves to (clamped through the
    /// registry spec, padding a short parameter vector with the module's defaults, the
    /// `--param` / motion rule) and an id that is no longer in the map is released — its
    /// slot is restored to the value the graph carried before the override, so a released
    /// modulator hands the parameter back exactly as the layered store does.
    ///
    /// Ids with no graph slot (`motion.*`, `look.*`, an id whose node this graph lacks)
    /// are accepted and ignored: an override the picture has no home for changes nothing.
    /// A value already applied is not rewritten, so a steady modulator does not invalidate
    /// the plan cache every frame.
    ///
    /// # Errors
    ///
    /// `Err` when `Plan::set_params` refuses a write (a param count the module does not
    /// accept); nothing is rolled back then, and the next call with a valid set restores
    /// the slots it can.
    pub fn apply_param_overrides(
        &mut self,
        overrides: &BTreeMap<String, f64>,
    ) -> Result<(), String> {
        let stale: Vec<String> = self
            .param_overrides
            .keys()
            .filter(|id| !overrides.contains_key(*id))
            .cloned()
            .collect();
        for id in stale {
            self.release_param_override(&id)?;
        }
        for (id, &value) in overrides {
            self.set_param_override(id, value)?;
        }
        Ok(())
    }

    /// Write one override and remember the slots (and their pre-override values) the first
    /// time the id is applied.
    fn set_param_override(&mut self, id: &str, value: f64) -> Result<(), String> {
        let Some(spec) = owb_params::table::registry().get(id) else {
            return Ok(());
        };
        let value = owb_params::resolve(spec, value);
        if let Some(applied) = self.param_overrides.get(id) {
            if applied.value == value {
                return Ok(());
            }
            let slots = applied.slots.clone();
            for slot in &slots {
                self.write_slot(slot.osc, &slot.node, slot.index, value)?;
            }
            if let Some(applied) = self.param_overrides.get_mut(id) {
                applied.value = value;
            }
            return Ok(());
        }
        let mut slots = Vec::new();
        for osc in 0..self.oscs.len() {
            let Some(crate::targets::ParamTarget::Node { node, index }) =
                crate::targets::target_for(&self.oscs[osc].graph, id)
            else {
                continue;
            };
            let base = self.slot_value(osc, &node, index);
            self.write_slot(osc, &node, index, value)?;
            slots.push(AppliedSlot {
                osc,
                node,
                index,
                base,
            });
        }
        self.param_overrides
            .insert(id.to_string(), AppliedOverride { value, slots });
        Ok(())
    }

    /// Release one override: restore every slot it wrote to its pre-override value.
    fn release_param_override(&mut self, id: &str) -> Result<(), String> {
        let Some(applied) = self.param_overrides.remove(id) else {
            return Ok(());
        };
        for slot in applied.slots {
            self.write_slot(slot.osc, &slot.node, slot.index, slot.base)?;
        }
        Ok(())
    }

    /// The value a node slot currently carries in a compiled plan (the module default when
    /// the vector is short or the node is unknown).
    fn slot_value(&self, osc: usize, node: &str, index: usize) -> f64 {
        let compiled = &self.oscs[osc];
        if let Some(value) = compiled.plan.params(node).and_then(|p| p.get(index)) {
            return *value;
        }
        compiled
            .graph
            .node_index(node)
            .and_then(|i| Registry::builtin().describe(&compiled.graph.nodes[i].kind))
            .and_then(|desc| desc.params.get(index).map(|spec| spec.default))
            .unwrap_or(0.0)
    }

    /// Write one value into a compiled plan's node slot, padding a short parameter vector
    /// with the module's own defaults (the `apply_motion_to_plan` rule) and skipping the
    /// write when the vector already carries the value.
    fn write_slot(
        &mut self,
        osc: usize,
        node: &str,
        index: usize,
        value: f64,
    ) -> Result<(), String> {
        let compiled = &mut self.oscs[osc];
        let mut params = compiled
            .plan
            .params(node)
            .map(<[f64]>::to_vec)
            .unwrap_or_default();
        if params.len() <= index {
            if let Some(node_index) = compiled.graph.node_index(node) {
                let modules = Registry::builtin();
                if let Some(desc) = modules.describe(&compiled.graph.nodes[node_index].kind) {
                    while params.len() <= index {
                        let slot = params.len();
                        params.push(desc.params.get(slot).map_or(0.0, |spec| spec.default));
                    }
                }
            }
        }
        if params.len() <= index {
            params.resize(index + 1, 0.0);
        }
        if params[index] == value && compiled.plan.params(node) == Some(params.as_slice()) {
            return Ok(());
        }
        params[index] = value;
        compiled.plan.set_params(node, &params).map_err(|err| {
            format!(
                "oscillation {:?}: cannot override {node:?} slot {index}: {err}",
                compiled.name
            )
        })?;
        // Motion's per-frame transform write is an absolute `Set` over all twelve
        // `xform.*` slots from `transform_params(spec, base)`; the base must carry the
        // override or the next frame would undo it. Keeping `Transform::base` in step makes
        // a modulated transform slot survive motion (``Add`` tracks add onto it) and lets a
        // release restore the authored slot.
        if let Some(xform) = compiled.xform.as_mut() {
            if xform.id == node && index < xform.base.len() {
                xform.base[index] = value;
            }
        }
        Ok(())
    }

    /// How many `MorphPlan`s this engine has built so far (observability / tests only).
    ///
    /// A plan is the geometry at one pose: it is built when the pair's pose fingerprint
    /// changes, so this counter grows by one per morph window with static sides and by one
    /// per frame while either side moves. Each plan is built from the cached correspondence
    /// of its topology; only a topology change solves a new one
    /// ([`ProjectEngine::morph_correspondence_solves`]). It is not part of the rendering
    /// contract — no frame depends on it.
    pub fn morph_plan_builds(&self) -> u64 {
        self.morph_plan_builds
    }

    /// How many morph **correspondences** this engine has solved so far — the stroke
    /// assignment and the offset/direction search (observability / tests only, issue #42).
    ///
    /// One per topology: a morph window solves its correspondence once, whether its sides
    /// are static or swaying, and reuses it for the rest of the window.
    pub fn morph_correspondence_solves(&self) -> u64 {
        self.morph_correspondence_solves
    }

    /// Render the project frame at `beat`.
    ///
    /// A pure function of `beat`: the same beat gives the same frame, in any order. Errors
    /// only for a non-finite beat or a graph that compiled but cannot evaluate.
    pub fn frame_at(&mut self, beat: f64) -> Result<Frame, String> {
        if !beat.is_finite() {
            return Err(format!("frame_at: beat must be finite, got {beat}"));
        }
        // A draft engine (built by `with_registry` only when the project validated) is
        // never cue-less; `new_draft` is, so refuse instead of indexing `cues[0]`.
        if self.project.cues.is_empty() {
            return Err(format!("project {:?} has no cues", self.project.name));
        }
        // The take: the recorded moves in force at this beat's sample on the show grid, read
        // before anything is evaluated and applied to each side after its motion write. A
        // project with no track leaves this `None`, so the frame path is unchanged.
        self.automation_now = if self.project.automation.is_empty() {
            None
        } else {
            Some(
                self.project
                    .automation_at(automation_sample(beat, self.project.bpm)),
            )
        };
        let pos = self.project.locate(beat);
        let transition = self.project.cues[pos.cue_index].transition;
        let incoming = self.cue_osc[pos.cue_index];
        let in_span = self.project.cues[pos.cue_index].length_beats;
        let Some(out_cue) = pos.outgoing else {
            return self.side_frame_span(incoming, pos.beat_in_cue, in_span);
        };
        let amount = pos.amount(transition.ease);
        if transition.kind == TransitionKind::Cut || amount >= 1.0 {
            return self.side_frame_span(incoming, pos.beat_in_cue, in_span);
        }
        let outgoing = self.cue_osc[out_cue];
        let out_local = self.outgoing_local_beat(pos.cue_index, out_cue, pos.beat_in_cue);
        let out_span = self.project.cues[out_cue].length_beats;
        match transition.kind {
            TransitionKind::Cut => self.side_frame_span(incoming, pos.beat_in_cue, in_span),
            TransitionKind::Blend => {
                let a = self.side_frame_span(outgoing, out_local, out_span)?;
                let b = self.side_frame_span(incoming, pos.beat_in_cue, in_span)?;
                blend_frames(&a, &b, amount)
            }
            TransitionKind::Morph => {
                // `morph_frame` takes the two *cue* indices and resolves their oscillations
                // itself (`cue_osc[incoming_cue]`): passing the oscillation indices here
                // indexed `cue_osc` twice — wrong side, or a panic when the lookup value
                // exceeds the cue count (the oscillation list is not in cue order).
                let mut frame =
                    self.morph_frame(pos.cue_index, out_cue, pos.beat_in_cue, out_local, amount)?;
                // The morph frame is scanned with the incoming oscillation's params at its
                // frame index, so it passes through the incoming oscillation's mixer too.
                let frame_index = self.frame_index(incoming, pos.beat_in_cue);
                self.apply_osc_mix(incoming, frame_index, &mut frame)?;
                Ok(frame)
            }
        }
    }

    /// The outgoing side's local beat, from the wrapped timeline.
    fn outgoing_local_beat(
        &self,
        incoming_cue: usize,
        outgoing_cue: usize,
        beat_in_cue: f64,
    ) -> f64 {
        let start_in = self.project.cue_start_beats(incoming_cue);
        let start_out = self.project.cue_start_beats(outgoing_cue);
        start_in + beat_in_cue - start_out
    }

    /// `ctx.frame = floor(local_beat_s · fs / n)` for one oscillation.
    fn frame_index(&self, osc: usize, local_beat: f64) -> u64 {
        let seconds = local_beat * 60.0 / self.project.bpm;
        let raw = (seconds * self.oscs[osc].profile.fs / f64::from(self.n)).floor();
        if !raw.is_finite() || raw <= 0.0 {
            0
        } else {
            raw as u64
        }
    }

    /// The span in beats a local morph's `sweep` runs over when no playing cue is known:
    /// the length of the first cue that plays this oscillation (fallback `1.0`).
    ///
    /// Inside [`ProjectEngine::frame_at`] the **playing cue's** own `length_beats` is
    /// passed explicitly, so when the same oscillation is played by cues of different
    /// lengths the playing cue's length wins; the span is the length this engine already
    /// uses for that cue.
    #[cfg(test)]
    fn osc_span(&self, osc: usize) -> f64 {
        self.project
            .cues
            .iter()
            .enumerate()
            .find(|(i, _)| self.cue_osc.get(*i) == Some(&osc))
            .map(|(_, cue)| cue.length_beats)
            .filter(|length| length.is_finite() && *length > 0.0)
            .unwrap_or(1.0)
    }

    /// Scan one oscillation at its own local beat.
    #[cfg(test)]
    fn side_frame(&mut self, osc: usize, local_beat: f64) -> Result<Frame, String> {
        let span = self.osc_span(osc);
        self.side_frame_span(osc, local_beat, span)
    }

    /// [`ProjectEngine::side_frame`] with an explicit cue span in beats (the playing
    /// cue's `length_beats`, which drives a local morph's `sweep`).
    fn side_frame_span(
        &mut self,
        osc: usize,
        local_beat: f64,
        span_beats: f64,
    ) -> Result<Frame, String> {
        let frame_index = self.frame_index(osc, local_beat);
        let mut frame = if self.oscs[osc].morph.is_some() {
            let side = self.side_pre_cam(osc, local_beat, span_beats)?;
            let geo = match side.camera {
                Some(camera) => project(&side.geo, &camera),
                None => side.geo,
            };
            let params = self.oscs[osc].scan.clone();
            scan_frame(&geo, &params, frame_index, 0)
        } else {
            // No local morph: the existing whole-plan path, untouched — plus the recorded
            // automation in force for this frame, written after the motion track so a take
            // wins over it.
            let ctx = FrameCtx::new(frame_index, self.n, self.oscs[osc].profile.fs);
            let auto = self.automation_now.as_ref();
            let compiled = &mut self.oscs[osc];
            compiled.set_motion(local_beat)?;
            compiled.apply_automation(auto)?;
            compiled.plan.eval_frame(&ctx).map_err(|err| {
                format!(
                    "oscillation {:?}: cannot evaluate scan node {:?} at local beat \
                     {local_beat}: {err}",
                    compiled.name, compiled.scan_id
                )
            })?
        };
        self.apply_osc_mix(osc, frame_index, &mut frame)?;
        Ok(frame)
    }

    /// Apply one oscillation's document mixer (`Oscillation.mix`, `docs/rack-mixer.md` §6)
    /// to its scanned frame, before the tube.
    ///
    /// Channel A is the frame; channel B for `source = file` is the stereo bed slice
    /// `k·n .. k·n+n` at the oscillation's local frame index `k` (and `&[]` for `none` /
    /// `stream`, which carries no channel B offline); the four registry rules become the
    /// gains through `owb_dsp::mix::rack_gains` (`has_b` tells it whether channel B exists,
    /// `mute` zeroes all four gains) and `mix_into` writes the sum. With no channel B the
    /// crossfade pair is ignored (`has_b = false` ⇒ `a = 1`, `b = 0`) while the channel-A
    /// gain still applies, exactly as in the Rack.
    /// `source = stream` is Rack-only and renders channel A only (noted at
    /// [`ProjectEngine::mix_notes`]).
    fn apply_osc_mix(
        &mut self,
        osc: usize,
        frame_index: u64,
        frame: &mut Frame,
    ) -> Result<(), String> {
        // A cue scene variant is compiled from a clone of the oscillation, so index `osc`
        // over `self.oscs` (not `self.project.oscillations`); the document mixer block is
        // the oscillation's own, looked up by name.
        let name = self.oscs[osc].name.clone();
        let Some(mix) = self
            .project
            .oscillation(&name)
            .and_then(|osc| osc.mix.clone())
        else {
            self.last_mix = SHAPE_ONLY_GAINS;
            return Ok(());
        };
        if mix.is_identity() {
            self.last_mix = SHAPE_ONLY_GAINS;
            return Ok(());
        }
        let has_b = mix.source == MixSource::File;
        let gains = owb_dsp::mix::rack_gains(
            mix.gain_a as f32,
            mix.gain_b as f32,
            mix.xfade as f32,
            mix.law.fader_law(),
            has_b,
            mix.mute,
        );
        self.last_mix = [
            gains.shape[0],
            gains.shape[1],
            gains.music[0],
            gains.music[1],
        ];
        if mix.mute || !has_b {
            // No channel B (or muted): the frame alone through the same gains. The identity
            // gains leave the frame untouched, so a stream mix at defaults is bit-identical
            // to the no-mix path (including `-0.0` bits).
            if gains != owb_dsp::mix::MixGains::SHAPE_ONLY {
                mix_into(&mut frame.xy, &[], gains);
            }
            return Ok(());
        }
        let path = mix.path.as_deref().map(str::trim).unwrap_or("");
        if path.is_empty() {
            return Err(format!(
                "oscillation {name:?}: mix.source is \"file\" but mix.path is empty"
            ));
        }
        let fs = self.oscs[osc].profile.fs;
        let n = frame.n;
        let bed = self
            .mix_bed_for(path, fs)
            .map_err(|err| format!("oscillation {name:?}: {err}"))?;
        mix_into(&mut frame.xy, bed.frame(frame_index, n), gains);
        Ok(())
    }

    /// The stereo bed for a document file mix, loaded once per `(path, fs)` and reused while
    /// both stay unchanged — the live music-bed cache rule, one slot.
    fn mix_bed_for(&mut self, path: &str, fs: f64) -> Result<&MusicBed, String> {
        let stale = !matches!(
            self.mix_bed.as_ref(),
            Some((cached, cached_fs, _)) if cached.as_str() == path && *cached_fs == fs.to_bits()
        );
        if stale {
            let bed =
                MusicBed::load(Path::new(path), fs).map_err(|err| format!("mix file {err}"))?;
            self.mix_bed = Some((path.to_string(), fs.to_bits(), bed));
        }
        self.mix_bed
            .as_ref()
            .map(|(_, _, bed)| bed)
            .ok_or_else(|| "mix bed missing".to_string())
    }

    /// Read one oscillation's raw pre-camera geometry at `local_beat`, with that beat's
    /// motion. `Plan::eval_node` runs only the ancestor closure of `pre_cam_id` (no scan
    /// and, when the scan's geometry node is a `project`, no projection).
    fn read_pre_cam_geo(&mut self, osc: usize, local_beat: f64) -> Result<Geo, String> {
        let frame_index = self.frame_index(osc, local_beat);
        let ctx = FrameCtx::new(frame_index, self.n, self.oscs[osc].profile.fs);
        let auto = self.automation_now.as_ref();
        let compiled = &mut self.oscs[osc];
        compiled.set_motion(local_beat)?;
        compiled.apply_automation(auto)?;
        let name = compiled.name.clone();
        let geo_id = compiled.pre_cam_id.clone();
        let value = compiled
            .plan
            .eval_node(&ctx, &geo_id)
            .and_then(Value::as_geo)
            .cloned();
        value.ok_or_else(|| {
            format!(
                "oscillation {name:?}: pre-camera node {geo_id:?} did not yield geometry \
                 at local beat {local_beat}"
            )
        })
    }

    /// The camera that applies to one oscillation at `t_eff`: the resolved `project`
    /// node's camera, or — for a variant with a `cam` group — the base camera params
    /// linearly interpolated by `t_eff` toward the target values and written onto the A
    /// plan (`plan.set_params`). At `t_eff <= 0` the value is the base; at `t_eff >= 1`
    /// it is exactly the target. A camera node injected solely for the variant `cam`
    /// group applies no projection while its interpolated params are the identity view.
    fn camera_for_osc(&mut self, osc: usize, t_eff: f64) -> Result<Option<Camera>, String> {
        let (node, base, overrides, injected) = {
            let compiled = &self.oscs[osc];
            (
                compiled.camera_node.clone(),
                compiled.camera_base.clone(),
                compiled
                    .morph
                    .as_ref()
                    .map(|morph| morph.cam_overrides.clone())
                    .unwrap_or_default(),
                compiled.camera_morph_injected,
            )
        };
        if overrides.is_empty() {
            return Ok(base.as_ref().map(|params| camera_for(params)));
        }
        let (Some(node), Some(mut params)) = (node, base) else {
            return Ok(None);
        };
        for (slot, target) in overrides {
            if slot < params.len() {
                let from = params[slot];
                params[slot] = if t_eff <= 0.0 {
                    from
                } else if t_eff >= 1.0 {
                    target
                } else {
                    from + (target - from) * t_eff
                };
            }
        }
        if injected && camera_params_identity(&params) {
            return Ok(None);
        }
        let compiled = &mut self.oscs[osc];
        compiled.plan.set_params(&node, &params).map_err(|err| {
            format!(
                "oscillation {:?}: cannot set morph camera on {node:?}: {err}",
                compiled.name
            )
        })?;
        Ok(Some(camera_for(&params)))
    }

    /// The local-morphed, pre-camera geometry and camera for one side at its own local
    /// beat and cue span.
    fn side_pre_cam(
        &mut self,
        osc: usize,
        local_beat: f64,
        span_beats: f64,
    ) -> Result<SideGeo, String> {
        let Some(t_eff) = self.oscs[osc]
            .morph
            .as_ref()
            .map(|morph| morph.spec.t_at(local_beat, span_beats))
        else {
            let geo = self.read_pre_cam_geo(osc, local_beat)?;
            let camera = self.oscs[osc]
                .camera_base
                .as_ref()
                .map(|params| camera_for(params));
            return Ok(SideGeo { geo, camera });
        };
        let a_geo = self.read_pre_cam_geo(osc, local_beat)?;
        let camera = self.camera_for_osc(osc, t_eff)?;
        if t_eff <= 0.0 {
            return Ok(SideGeo { geo: a_geo, camera });
        }
        let mode = self.oscs[osc]
            .morph
            .as_ref()
            .expect("the oscillation has a morph: checked above")
            .mode;
        let b_geo = self.local_morph_b(osc, local_beat)?;
        // `t_eff >= 1` is the B branch itself: return its geometry rather than a
        // correspondence evaluated at 1 (alignment at 1 is not B bit-for-bit).
        let geo = if t_eff >= 1.0 {
            b_geo
        } else {
            self.local_morph_eval(osc, span_beats, &a_geo, &b_geo, mode, t_eff)?
        };
        Ok(SideGeo { geo, camera })
    }

    /// The `b` side of one oscillation's local morph at `local_beat`: the variant branch's
    /// geometry when the morph targets a variant graph, else the named oscillation's own
    /// pre-camera geometry.
    fn local_morph_b(&mut self, osc: usize, local_beat: f64) -> Result<Geo, String> {
        let other = {
            let morph = self.oscs[osc]
                .morph
                .as_ref()
                .expect("the oscillation has a local morph");
            match &morph.target {
                CompiledMorphTarget::Variant(_) => None,
                CompiledMorphTarget::Oscillation { index } => Some(*index),
            }
        };
        match other {
            Some(other) => self.read_pre_cam_geo(other, local_beat),
            None => {
                let frame_index = self.frame_index(osc, local_beat);
                let fs = self.oscs[osc].profile.fs;
                let n = self.n;
                self.oscs[osc].variant_geo(local_beat, frame_index, n, fs)
            }
        }
    }

    /// Both sides of one oscillation's local morph at `local_beat` — the read the canonical
    /// pose of its correspondence is solved from — with the camera for that beat's amount.
    fn local_morph_inputs(
        &mut self,
        osc: usize,
        local_beat: f64,
        span_beats: f64,
    ) -> Result<(Geo, Geo, Option<Camera>, f64), String> {
        let t_eff = self.oscs[osc]
            .morph
            .as_ref()
            .map(|morph| morph.spec.t_at(local_beat, span_beats))
            .unwrap_or(0.0);
        let a_geo = self.read_pre_cam_geo(osc, local_beat)?;
        let camera = self.camera_for_osc(osc, t_eff)?;
        let b_geo = self.local_morph_b(osc, local_beat)?;
        Ok((a_geo, b_geo, camera, t_eff))
    }

    /// Evaluate the local morph between `a_geo` and `b_geo` at `t_eff` through the shared
    /// morph cache (own slot), whose correspondence is solved on this oscillation's
    /// canonical pose — both sides at local beat 0.
    fn local_morph_eval(
        &mut self,
        osc: usize,
        span_beats: f64,
        a_geo: &Geo,
        b_geo: &Geo,
        mode: MorphMode,
        t_eff: f64,
    ) -> Result<Geo, String> {
        let canon = CanonicalPair::Local {
            osc,
            span: span_beats,
        };
        let plan = self.morph_plan_for(MorphSlot::Local, a_geo, b_geo, mode, &canon)?;
        Ok(plan.eval(t_eff))
    }

    /// The morph cache slot for `slot`.
    fn morph_slot(&self, slot: MorphSlot) -> Option<&MorphCache> {
        match slot {
            MorphSlot::Cross => self.morph_cache.as_ref(),
            MorphSlot::Local => self.local_morph_cache.as_ref(),
        }
    }

    /// The morph cache slot for `slot` for writing.
    fn morph_slot_mut(&mut self, slot: MorphSlot) -> &mut MorphCache {
        match slot {
            MorphSlot::Cross => self
                .morph_cache
                .as_mut()
                .expect("a morph correspondence was solved for this slot"),
            MorphSlot::Local => self
                .local_morph_cache
                .as_mut()
                .expect("a local morph correspondence was solved for this slot"),
        }
    }

    /// The plan for `(a_geo, b_geo)` at **this** pose, from the cached correspondence of
    /// their topology (issue #42).
    ///
    /// The correspondence is solved once per topology — from the **canonical pose**
    /// `canonical_geos` reads — and the plan geometry is rebuilt with
    /// [`MorphPlan::build_with`] whenever either side's pose fingerprint changes, so the
    /// geometry follows the frame while the pairing, direction and seam stay put. A static
    /// pair hits both levels and builds one plan for the whole window; a swaying pair keeps
    /// its correspondence and rebuilds only the geometry (resample + one Procrustes fit per
    /// pair, no search).
    fn morph_plan_for(
        &mut self,
        slot: MorphSlot,
        a_geo: &Geo,
        b_geo: &Geo,
        mode: MorphMode,
        canon: &CanonicalPair,
    ) -> Result<&MorphPlan, String> {
        let key = MorphKey {
            mode,
            a: topology(a_geo),
            b: topology(b_geo),
        };
        let pose = [fingerprint(a_geo), fingerprint(b_geo)];
        let solved = self.morph_slot(slot).is_some_and(|cache| cache.key == key);
        if !solved {
            let (a_canon, b_canon) = self.canonical_geos(canon)?;
            let corr = MorphPlan::correspondence(&a_canon, &b_canon, mode);
            self.morph_correspondence_solves = self.morph_correspondence_solves.saturating_add(1);
            let cache = MorphCache {
                key,
                corr,
                pose: None,
                plan: None,
            };
            match slot {
                MorphSlot::Cross => self.morph_cache = Some(cache),
                MorphSlot::Local => self.local_morph_cache = Some(cache),
            }
        }
        let fresh = self
            .morph_slot(slot)
            .is_some_and(|cache| cache.pose == Some(pose) && cache.plan.is_some());
        if !fresh {
            let plan = {
                let cache = self
                    .morph_slot(slot)
                    .expect("a correspondence exists for this topology");
                MorphPlan::build_with(a_geo, b_geo, mode, &cache.corr).ok_or_else(|| {
                    format!(
                        "morph: the cached correspondence does not describe this pair \
                         (topology {:?} vs {:?}, mode {mode:?})",
                        cache.key.a, cache.key.b
                    )
                })?
            };
            self.morph_plan_builds = self.morph_plan_builds.saturating_add(1);
            let cache = self.morph_slot_mut(slot);
            cache.pose = Some(pose);
            cache.plan = Some(plan);
        }
        Ok(self
            .morph_slot(slot)
            .and_then(|cache| cache.plan.as_ref())
            .expect("a morph plan was built or reused above"))
    }

    /// Each side's pre-camera geometry at its own local beat 0 — the **canonical pose** a
    /// morph correspondence is solved from (see [`TopologyKey`]).
    ///
    /// The document's recorded moves are dropped for this read: the correspondence is a
    /// function of the design, not of the move in force at whichever beat happened to be
    /// rendered first. They are restored before returning, and the frame being rendered
    /// holds its own geometries already, so nothing about it changes.
    fn canonical_geos(&mut self, canon: &CanonicalPair) -> Result<(Geo, Geo), String> {
        let saved = self.automation_now.take();
        let out = match canon {
            CanonicalPair::Cross {
                out_osc,
                out_span,
                in_osc,
                in_span,
            } => {
                let a = self.projected_side_geo(*out_osc, 0.0, *out_span);
                let b = self.projected_side_geo(*in_osc, 0.0, *in_span);
                match (a, b) {
                    (Ok(a), Ok(b)) => Ok((a, b)),
                    (Err(err), _) | (_, Err(err)) => Err(err),
                }
            }
            CanonicalPair::Local { osc, span } => self
                .local_morph_inputs(*osc, 0.0, *span)
                .map(|(a, b, _, _)| (a, b)),
        };
        self.automation_now = saved;
        out
    }

    /// One side's geometry as the cross-cue morph consumes it: local-morphed and then
    /// projected with that side's own camera.
    fn projected_side_geo(
        &mut self,
        osc: usize,
        local_beat: f64,
        span_beats: f64,
    ) -> Result<Geo, String> {
        let side = self.side_pre_cam(osc, local_beat, span_beats)?;
        Ok(match side.camera {
            Some(camera) => project(&side.geo, &camera),
            None => side.geo,
        })
    }

    /// Evaluate one oscillation's local-morphed, **pre-camera** geometry — and only the
    /// nodes it depends on — at `local_beat`, with that beat's motion.
    ///
    /// `Plan::eval_node` runs the ancestor closure of the pre-camera node and returns its
    /// value: no sub-graph compile, no second evaluation, and no scan. `set_motion` writes
    /// this side's transform parameters for `local_beat` first, so the value is the
    /// geometry the side draws at that beat in its own scan — `side_frame` scans exactly
    /// this — and a morph follows both sides' animation through the whole window. When
    /// the oscillation carries a local morph, the returned geometry is the morphed one
    /// (`plan.eval(t_eff)`), still before the camera; the cross-cue `morph_frame`
    /// projects each side with its own camera before building its correspondence.
    #[cfg(test)]
    fn osc_geo(&mut self, osc: usize, local_beat: f64) -> Result<Geo, String> {
        let span = self.osc_span(osc);
        self.osc_geo_span(osc, local_beat, span)
    }

    /// [`ProjectEngine::osc_geo`] with an explicit playing-cue span in beats.
    #[cfg(test)]
    fn osc_geo_span(
        &mut self,
        osc: usize,
        local_beat: f64,
        span_beats: f64,
    ) -> Result<Geo, String> {
        Ok(self.side_pre_cam(osc, local_beat, span_beats)?.geo)
    }

    /// `morph`: build the correspondence between the two pre-camera geometries (each
    /// local-morphed first and then projected with its own camera), interpolate, then
    /// scan with the incoming side's parameters.
    ///
    /// Each geometry is read with its own side's motion at its own local beat (`out_local`
    /// for the outgoing cue, `in_local` for the incoming one), so both sides keep animating
    /// through the window. The cross-cue morph composes **after** each side's local morph:
    /// `osc_geo`/`side_pre_cam` apply the local morph first and `projected_side_geo`
    /// projects with that side's camera before the cross-cue correspondence is built.
    ///
    /// The correspondence itself is cached in two levels (issue #42): the **topology**
    /// decides the [`Correspondence`] (stroke pairing, direction, seam), solved once from
    /// the pair's canonical pose, and the **pose** decides the plan geometry built from it
    /// ([`ProjectEngine::morph_plan_for`]). A static pair therefore builds one plan for the
    /// whole window, and a pair with a swaying side keeps one correspondence for the whole
    /// window while its geometry follows the motion — the seam cannot flip frame to frame,
    /// because the frame no longer re-runs the search. A seek (or a loop wrap) that lands on
    /// the same pair may reuse both: neither level depends on the beat, only the `amount`
    /// and the scan parameters do.
    ///
    /// At the exact endpoints (`amount <= 0` / `>= 1`) no correspondence is built (and the
    /// cache is neither read nor written): the side's own pre-camera geometry — motion and
    /// local morph included — is projected with its own camera and scanned, exactly like a
    /// cut. That keeps `a = 0` the scan of A's `Geo` at `out_local` and `a = 1` the scan of
    /// B's at `in_local`, i.e. the same shape that side's own frame has at the same beat;
    /// `MorphPlan` resamples both sides to a common point count, which is right inside the
    /// window but would make the endpoints differ from the sides' own frames (the scanner's
    /// largest-remainder allocation is sensitive to point counts). The frame index stays the
    /// incoming side's, since the project frame belongs to the cue being entered.
    fn morph_frame(
        &mut self,
        incoming_cue: usize,
        outgoing_cue: usize,
        in_local: f64,
        out_local: f64,
        amount: f64,
    ) -> Result<Frame, String> {
        let in_osc = self.cue_osc[incoming_cue];
        let out_osc = self.cue_osc[outgoing_cue];
        let frame_index = self.frame_index(in_osc, in_local);
        let params = self.oscs[in_osc].scan.clone();
        let in_span = self.project.cues[incoming_cue].length_beats;
        let out_span = self.project.cues[outgoing_cue].length_beats;
        if amount <= 0.0 {
            let geo = self.projected_side_geo(out_osc, out_local, out_span)?;
            return Ok(scan_frame(&geo, &params, frame_index, 0));
        }
        if amount >= 1.0 {
            let geo = self.projected_side_geo(in_osc, in_local, in_span)?;
            return Ok(scan_frame(&geo, &params, frame_index, 0));
        }
        let a_geo = self.projected_side_geo(out_osc, out_local, out_span)?;
        let b_geo = self.projected_side_geo(in_osc, in_local, in_span)?;
        let canon = CanonicalPair::Cross {
            out_osc,
            out_span,
            in_osc,
            in_span,
        };
        let plan =
            self.morph_plan_for(MorphSlot::Cross, &a_geo, &b_geo, MorphMode::Auto, &canon)?;
        let geo = plan.eval(amount);
        Ok(scan_frame(&geo, &params, frame_index, 0))
    }
}

/// One side's local-morph result before projection: its pre-camera geometry and the
/// camera that applies to it, if any.
struct SideGeo {
    geo: Geo,
    camera: Option<Camera>,
}

/// Weighted sample selection: `amount` of the output samples come from `b`, the rest from
/// `a` (Bresenham accumulator, so the split is exact and deterministic).
///
/// `amount = 0` is `a` byte-for-byte, `amount = 1` is `b` byte-for-byte; at `0.5` the
/// samples alternate `a, b, a, b, …` starting with `a`. Both frames must hold the same `n`
/// (a project validates that every oscillation scans one length). A frame's optional `z`
/// rides along with the sample it belongs to; if only one side carries `z` the result drops
/// it rather than mixing blanking semantics.
pub fn blend_frames(a: &Frame, b: &Frame, amount: f64) -> Result<Frame, String> {
    if a.n != b.n {
        return Err(format!(
            "blend: frames differ in length ({} vs {} samples)",
            a.n, b.n
        ));
    }
    let n = a.n as usize;
    if a.xy.len() != 2 * n || b.xy.len() != 2 * n {
        return Err(format!(
            "blend: frame buffers do not hold 2 x {n} samples ({} and {})",
            a.xy.len(),
            b.xy.len()
        ));
    }
    let amount = if amount.is_nan() {
        0.0
    } else {
        amount.clamp(0.0, 1.0)
    };
    let mut z = match (&a.z, &b.z) {
        (Some(za), Some(zb)) if za.len() == n && zb.len() == n => Some(Vec::with_capacity(n)),
        _ => None,
    };
    let mut xy = Vec::with_capacity(2 * n);
    let mut accumulator = 0.0f64;
    for i in 0..n {
        accumulator += amount;
        let take_b = accumulator >= 1.0;
        if take_b {
            accumulator -= 1.0;
        }
        let source = if take_b { b } else { a };
        xy.push(source.xy[2 * i]);
        xy.push(source.xy[2 * i + 1]);
        if let Some(out) = z.as_mut() {
            let side = if take_b { b.z.as_ref() } else { a.z.as_ref() };
            out.push(side.map_or(0.0, |values| values[i]));
        }
    }
    Ok(Frame {
        index: b.index,
        n: a.n,
        xy,
        z,
        generation: b.generation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motion::{MotionPreset, MotionTrack, TrackMode, TrackSource};
    use crate::osc::{
        parse_osc, to_osc_json, MixLaw, MixSource, MotionMode, OscCamera, OscCameraMode, OscMix,
        OscMorph, OscMorphMode, OscMorphSweep, OscMorphTarget, OscMotion, Oscillation,
    };
    use crate::project::{Cue, Ease, ProjectSettings, Transition, TransitionKind};
    use owb_control::modulate::{Lfo, LfoShape};
    use owb_graph::{Graph, Node};
    use std::collections::BTreeMap;

    /// A small, fixed frame budget the tests can reason about.
    const N: f64 = 128.0;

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

    fn project(cues: Vec<Cue>, looping: bool) -> Project {
        Project {
            name: "engine-test".into(),
            bpm: 120.0,
            meter: [4, 4],
            clock: "internal".into(),
            looping,
            settings: ProjectSettings::default(),
            oscillations: vec![osc("a", "A", 0.0), osc("b", "B", 0.3)],
            scenes: Vec::new(),
            cues,
            triggers: Vec::new(),
            automation: Vec::new(),
            tap_modulators: Vec::new(),
        }
    }

    fn cue(name: &str, length: f64, transition: Transition) -> Cue {
        Cue::new(name, length, transition)
    }

    fn cut() -> Transition {
        Transition::cut()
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
            ease: Ease::Linear,
        }
    }

    fn mean_distance(a: &Geo, b: &Geo) -> f64 {
        assert_eq!(a.strokes.len(), b.strokes.len(), "stroke topology differs");
        let mut sum = 0.0;
        let mut count = 0usize;
        for (sa, sb) in a.strokes.iter().zip(&b.strokes) {
            assert_eq!(sa.pts.len(), sb.pts.len(), "point counts differ");
            for (pa, pb) in sa.pts.iter().zip(&sb.pts) {
                let dx = pa[0] - pb[0];
                let dy = pa[1] - pb[1];
                let dz = pa[2] - pb[2];
                sum += (dx * dx + dy * dy + dz * dz).sqrt();
                count += 1;
            }
        }
        if count == 0 {
            0.0
        } else {
            sum / count as f64
        }
    }

    /// Minimal SHA-256 (FIPS 180-4), test-only: the crate takes no dependencies and a pin
    /// needs one stable digest of the frame bytes. Checked against the published vectors in
    /// `sha256_matches_the_published_vectors`.
    fn sha256_hex(bytes: &[u8]) -> String {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut h: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];
        let mut msg = bytes.to_vec();
        let bits = (bytes.len() as u64) * 8;
        msg.push(0x80);
        while msg.len() % 64 != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bits.to_be_bytes());
        for chunk in msg.chunks_exact(64) {
            let mut w = [0u32; 64];
            for i in 0..16 {
                w[i] = u32::from_be_bytes([
                    chunk[4 * i],
                    chunk[4 * i + 1],
                    chunk[4 * i + 2],
                    chunk[4 * i + 3],
                ]);
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16]
                    .wrapping_add(s0)
                    .wrapping_add(w[i - 7])
                    .wrapping_add(s1);
            }
            let mut a = h;
            for i in 0..64 {
                let s1 = a[4].rotate_right(6) ^ a[4].rotate_right(11) ^ a[4].rotate_right(25);
                let ch = (a[4] & a[5]) ^ (!a[4] & a[6]);
                let t1 = a[7]
                    .wrapping_add(s1)
                    .wrapping_add(ch)
                    .wrapping_add(K[i])
                    .wrapping_add(w[i]);
                let s0 = a[0].rotate_right(2) ^ a[0].rotate_right(13) ^ a[0].rotate_right(22);
                let maj = (a[0] & a[1]) ^ (a[0] & a[2]) ^ (a[1] & a[2]);
                let t2 = s0.wrapping_add(maj);
                a[7] = a[6];
                a[6] = a[5];
                a[5] = a[4];
                a[4] = a[3].wrapping_add(t1);
                a[3] = a[2];
                a[2] = a[1];
                a[1] = a[0];
                a[0] = t1.wrapping_add(t2);
            }
            for i in 0..8 {
                h[i] = h[i].wrapping_add(a[i]);
            }
        }
        h.iter().map(|v| format!("{v:08x}")).collect()
    }

    #[test]
    fn sha256_matches_the_published_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    /// Stable digest of a frame's bytes (index, n, interleaved XY, optional Z, generation).
    fn frame_digest(frame: &Frame) -> String {
        let mut bytes = Vec::with_capacity(24 + 4 * frame.xy.len());
        bytes.extend_from_slice(&frame.index.to_le_bytes());
        bytes.extend_from_slice(&frame.n.to_le_bytes());
        bytes.extend_from_slice(&(frame.xy.len() as u64).to_le_bytes());
        for v in &frame.xy {
            bytes.extend_from_slice(&v.to_bits().to_le_bytes());
        }
        match &frame.z {
            Some(z) => {
                bytes.push(1);
                bytes.extend_from_slice(&(z.len() as u64).to_le_bytes());
                for v in z {
                    bytes.extend_from_slice(&v.to_bits().to_le_bytes());
                }
            }
            None => bytes.push(0),
        }
        bytes.extend_from_slice(&frame.generation.to_le_bytes());
        sha256_hex(&bytes)
    }

    /// Bit-exact frame equality: `Frame: PartialEq` compares `f32` by value, where
    /// `0.0 == -0.0`, so a byte-level comparison checks `to_bits()` per sample.
    fn frames_bit_equal(a: &Frame, b: &Frame) -> bool {
        a.index == b.index
            && a.n == b.n
            && a.generation == b.generation
            && a.xy.len() == b.xy.len()
            && a.xy
                .iter()
                .zip(&b.xy)
                .all(|(x, y)| x.to_bits() == y.to_bits())
            && match (&a.z, &b.z) {
                (None, None) => true,
                (Some(x), Some(y)) => {
                    x.len() == y.len() && x.iter().zip(y).all(|(u, v)| u.to_bits() == v.to_bits())
                }
                _ => false,
            }
    }

    fn assert_frames_bit_identical(got: &Frame, want: &Frame, what: &str) {
        assert_eq!(got.index, want.index, "{what}: frame index");
        assert_eq!(got.n, want.n, "{what}: sample count");
        assert_eq!(got.generation, want.generation, "{what}: generation");
        assert_eq!(got.xy.len(), want.xy.len(), "{what}: xy length");
        for (i, (a, b)) in got.xy.iter().zip(&want.xy).enumerate() {
            assert_eq!(a.to_bits(), b.to_bits(), "{what}: sample {i}: {a} != {b}");
        }
        match (&got.z, &want.z) {
            (None, None) => {}
            (Some(a), Some(b)) => {
                assert_eq!(a.len(), b.len(), "{what}: z length");
                for (i, (x, y)) in a.iter().zip(b).enumerate() {
                    assert_eq!(x.to_bits(), y.to_bits(), "{what}: z sample {i}: {x} != {y}");
                }
            }
            other => panic!("{what}: one frame has a z channel, the other does not: {other:?}"),
        }
    }

    /// The morph path used to compile a second plan over the pre-scan node's ancestor
    /// subgraph and evaluate it separately; it now reads that `Geo` from the same evaluation
    /// through `Plan::node_value`. These SHA-256 digests of the frame bytes were first
    /// captured from the engine **before** that change (branch base `1ae1134`), so the
    /// rewrite had to reproduce them bit for bit; they were re-captured after #38 re-laid
    /// the scan (cyclic tour, stroke reversal, distance-sized gaps — a deliberate output
    /// change), and again after #42 made the `Auto` pairing a minimum-cost assignment: on
    /// this fixture's three glyph strokes the exact assignment (a0-b0, a1-b1, a2-b2, cost
    /// 0.43) beats the greedy nearest-centroid one it replaces (a0-b0, a1-b2, a2-b1, cost
    /// 0.79), so the mid-window frame is a different — better-paired — morph. `a = 0` and
    /// `a = 1` are untouched: they scan one side's own geometry and build no
    /// correspondence.
    #[test]
    fn engine_morph_frames_match_the_pre_change_engine() {
        let p = project(vec![cue("a", 4.0, cut()), cue("b", 8.0, morph(4.0))], false);
        let mut engine = ProjectEngine::new(&p).expect("the project loads");
        let mut seen: Vec<&str> = Vec::new();
        for (label, beat, digest) in [
            (
                "a = 0",
                4.0,
                "fcfa1a4e305ba7c8acfd6380fb1e404904b002d5a5e288f9c608e40f598d47a1",
            ),
            (
                "a = 0.5",
                6.0,
                "6d0fa1292e6454158ffd9d12293f12b095df406fd45328cb54e5954bf51d15bc",
            ),
            (
                "a = 1",
                8.0,
                "10475744ef871877ec72128911ca2616ae13d5bd42137288ff85fb93ed2add51",
            ),
        ] {
            let frame = engine.frame_at(beat).expect("the frame renders");
            assert_eq!(
                frame_digest(&frame),
                digest,
                "{label}: the morph frame changed"
            );
            seen.push(digest);
        }
        // The three frames are distinct — the fixture really does span the window — so the
        // digests above cannot all pass by hashing the same frame.
        assert_ne!(seen[0], seen[1]);
        assert_ne!(seen[1], seen[2]);
    }

    /// A cue names its oscillation; the order of the oscillation list is not a contract
    /// (`cue_osc` maps cue → oscillation index). A cross-cue morph used to pass the
    /// already-resolved oscillation indices into `morph_frame`, which indexes `cue_osc`
    /// again — so with the list not in cue order the frame came from the wrong side (or
    /// panicked). Reordering the list must not change one bit.
    #[test]
    fn morph_is_resolved_by_cue_not_by_oscillation_order() {
        let cues = vec![cue("a", 4.0, cut()), cue("b", 8.0, morph(4.0))];
        let plain = project(cues, false);
        let mut swapped = plain.clone();
        swapped.oscillations.swap(0, 1);
        let mut a = ProjectEngine::new(&plain).expect("the project loads");
        let mut b = ProjectEngine::new(&swapped).expect("the reordered project loads");
        // Pre-cue, the cut at 4.0, the morph window and the endpoint: every branch of
        // `frame_at`.
        for beat in [0.5, 3.9, 4.0, 5.0, 6.0, 7.0, 8.0] {
            let fa = a.frame_at(beat).expect("plain frame");
            let fb = b.frame_at(beat).expect("reordered frame");
            assert_eq!(
                frame_digest(&fa),
                frame_digest(&fb),
                "beat {beat}: the oscillation list order changed the frame"
            );
        }
    }

    /// The panic class the report hit on the natural `piece.owb`
    /// (`engine.rs:1256: index out of bounds: len 6 index 7`): more oscillations than cues,
    /// so the oscillation index used as a cue index is out of range for `cue_osc`.
    /// Three oscillations, two cues → `cue_osc = [1, 2]`; `frame_at` in the morph window
    /// must render, not panic.
    #[test]
    fn morph_with_more_oscillations_than_cues_does_not_panic() {
        let mut p = project(vec![cue("b", 4.0, cut()), cue("c", 8.0, morph(4.0))], false);
        p.oscillations.push(osc("c", "C", 0.6));
        let mut engine = ProjectEngine::new(&p).expect("the project loads");
        for beat in [4.0, 5.0, 6.0, 7.9] {
            let frame = engine.frame_at(beat).expect("the morph window renders");
            assert_eq!(frame.n, 128, "the fixture's frame budget");
        }
    }

    /// A morph window reads each side's geometry with that side's own beat-driven motion at
    /// its own local beat (`out_local` for the outgoing cue, `in_local` for the incoming one),
    /// so the two sides keep animating while the correspondence is built — issue #35.
    ///
    /// This test used to pin the opposite rule (`engine_morph_geometry_ignores_motion_…`):
    /// the geometry was read from the plan as compiled and `a = 0` / `a = 0.5` reproduced the
    /// motion-off digests below. Those two digests are kept here as the "frozen" values the
    /// frames must now *differ* from; the third, `a = 1`, is still the incoming side's own
    /// motion-driven scan, so it is unchanged (`a5222ee0…`).
    ///
    /// The cut frame is evaluated first, so the plan really is holding animated transform
    /// parameters when the morph begins — the read must set them per side, not inherit them.
    #[test]
    fn engine_morph_geometry_follows_motion() {
        // The motion-off ("read as compiled") digests for this fixture, re-captured after
        // #38 re-laid the scan: the swaying frame must still differ from these.
        const FROZEN_AT_0: &str =
            "fcfa1a4e305ba7c8acfd6380fb1e404904b002d5a5e288f9c608e40f598d47a1";
        const FROZEN_AT_HALF: &str =
            "8de184a97ff3bb6e64429943ea87947dc10f14720e0001b2c0163052a06bb8b6";

        let mut p = project(vec![cue("a", 4.0, cut()), cue("b", 8.0, morph(4.0))], false);
        for osc in &mut p.oscillations {
            osc.motion = crate::motion::MotionSpec::from_legacy(OscMotion {
                mode: MotionMode::Sway,
                period_beats: 2.0,
                amp: 0.10,
                phase: 0.0,
            });
        }
        let mut engine = ProjectEngine::new(&p).expect("the project loads");
        let _ = engine.frame_at(3.9).expect("the frame renders");
        for (label, beat, frozen, digest) in [
            (
                "a = 0",
                4.0,
                FROZEN_AT_0,
                "d9ac87b08c7b7fe04a2bcb306638e981cf4258312939f4c2050f3df8056253d3",
            ),
            (
                "a = 0.5",
                6.0,
                FROZEN_AT_HALF,
                "7cafd1c1dc77f85137c491d0bd42a00b449cc7a4994521817a347777230cf4f4",
            ),
        ] {
            let frame = engine.frame_at(beat).expect("the frame renders");
            let got = frame_digest(&frame);
            assert_eq!(got, digest, "{label}: the moving morph frame changed");
            assert_ne!(
                got, frozen,
                "{label}: the morph geometry froze at the compiled transform"
            );
        }
        // The window's end is the incoming side's own motion-driven scan (re-captured
        // after #38, like the other pins in this file).
        assert_eq!(
            frame_digest(&engine.frame_at(8.0).expect("the frame renders")),
            "c995a3da6e13bd7c87575d413c87d56e783aa112632505f800e389a5186bf966",
            "the window's end is the incoming side's own motion-driven scan"
        );
        // The moving read stays a pure function of the beat: the second evaluation of a
        // window frame, after a seek backwards, is the same frame.
        let mid = engine.frame_at(6.0).expect("the frame renders");
        let _ = engine.frame_at(5.0).expect("the frame renders");
        assert_eq!(
            engine.frame_at(6.0).expect("the frame renders"),
            mid,
            "the motion read must not depend on evaluation order"
        );
    }

    /// Mean distance between two frames' sample positions (xy only; `n` must match).
    fn mean_xy_distance(a: &Frame, b: &Frame) -> f64 {
        assert_eq!(a.n, b.n, "frame lengths differ");
        assert_eq!(a.xy.len(), b.xy.len(), "frame buffers differ");
        let mut sum = 0.0;
        let mut count = 0usize;
        for (pa, pb) in a.xy.chunks_exact(2).zip(b.xy.chunks_exact(2)) {
            let dx = f64::from(pa[0]) - f64::from(pb[0]);
            let dy = f64::from(pa[1]) - f64::from(pb[1]);
            sum += (dx * dx + dy * dy).sqrt();
            count += 1;
        }
        if count == 0 {
            0.0
        } else {
            sum / count as f64
        }
    }

    /// Issue #35: a `morph` window keeps both sides' beat-driven motion.
    ///
    /// Spec (docs/project.md §3): each side is evaluated at its own **local beat**, so the
    /// pre-scan geometry the correspondence is built from carries that side's motion
    /// (`out_local` for the outgoing cue, `in_local` for the incoming one) instead of the
    /// plan's compiled transform parameters. The two sides sway out of step, so a frozen
    /// read is visible even at the same beat.
    #[test]
    fn issue_35_morph_geometry_follows_motion() {
        fn fixture() -> Project {
            project(vec![cue("a", 4.0, cut()), cue("b", 8.0, morph(4.0))], false)
        }
        let mut moving = fixture();
        moving.oscillations[0].motion = crate::motion::MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 3.0,
            amp: 0.10,
            phase: 0.0,
        });
        moving.oscillations[1].motion = crate::motion::MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 2.5,
            amp: 0.10,
            phase: 0.125,
        });
        let still = fixture();
        assert_eq!(still.oscillations[0].motion.preset, MotionPreset::Off);
        assert_eq!(still.oscillations[1].motion.preset, MotionPreset::Off);

        let mut engine = ProjectEngine::new(&moving).expect("the moving project loads");
        let mut frozen = ProjectEngine::new(&still).expect("the motion-off project loads");

        // 1. Both sides' pre-scan geometry moves between two local beats of the window
        // (a = 0.25 -> beat 5, a = 0.75 -> beat 7): out_local is 5 / 7, in_local 1 / 3.
        let out_25 = engine
            .osc_geo(0, 5.0)
            .expect("the outgoing geometry renders");
        let out_75 = engine
            .osc_geo(0, 7.0)
            .expect("the outgoing geometry renders");
        let in_25 = engine
            .osc_geo(1, 1.0)
            .expect("the incoming geometry renders");
        let in_75 = engine
            .osc_geo(1, 3.0)
            .expect("the incoming geometry renders");
        let out_move = mean_distance(&out_25, &out_75);
        let in_move = mean_distance(&in_25, &in_75);
        assert!(
            out_move > 1e-3,
            "the outgoing side's pre-scan geometry must move in the window: {out_move}"
        );
        assert!(
            in_move > 1e-3,
            "the incoming side's pre-scan geometry must move in the window: {in_move}"
        );

        // 2. The scanned frames move with it, and differ from the motion-off transition.
        let f25 = engine.frame_at(5.0).expect("the frame renders");
        let f50 = engine.frame_at(6.0).expect("the frame renders");
        let f75 = engine.frame_at(7.0).expect("the frame renders");
        let span = mean_xy_distance(&f25, &f75);
        assert!(
            span > 1e-3,
            "a = 0.25 and a = 0.75 must differ in geometry, not just in a digest: {span}"
        );
        assert_ne!(f25.xy, f75.xy);
        for (label, beat, mid) in [("a = 0.25", 5.0, &f25), ("a = 0.5", 6.0, &f50)] {
            let off = frozen.frame_at(beat).expect("the frame renders");
            let diff = mean_xy_distance(mid, &off);
            assert!(
                diff > 1e-3,
                "{label}: motion must reach the morph geometry, motion-off differs by {diff}"
            );
        }

        // 3. The endpoints are that side's own frame at the same local beat, motion
        // included — the project frame index stays the incoming side's (docs §3).
        let at0 = engine.frame_at(4.0).expect("a = 0 renders");
        let out_own = engine
            .side_frame(0, 4.0)
            .expect("the outgoing side renders");
        assert_eq!(
            at0.xy, out_own.xy,
            "a = 0 must be the outgoing side's own geometry at out_local"
        );
        assert_ne!(
            at0.xy,
            frozen.side_frame(0, 4.0).unwrap().xy,
            "a = 0 must keep the outgoing side's motion"
        );
        let at1 = engine.frame_at(8.0).expect("a = 1 renders");
        let in_own = engine
            .side_frame(1, 4.0)
            .expect("the incoming side renders");
        assert_eq!(at1, in_own, "a = 1 must be the incoming side's own frame");
        assert_ne!(
            at1.xy,
            frozen.side_frame(1, 4.0).unwrap().xy,
            "a = 1 must keep the incoming side's motion"
        );
    }

    /// The morph recipe computed from scratch — read both sides' pre-scan geometry, build the
    /// correspondence, evaluate at `amount`, scan — i.e. what `morph_frame` does on a miss.
    /// A cached frame has to match this byte for byte.
    fn morph_reference(
        engine: &mut ProjectEngine,
        (out_osc, out_local): (usize, f64),
        (in_osc, in_local): (usize, f64),
        amount: f64,
    ) -> Frame {
        let a_geo = engine
            .osc_geo(out_osc, out_local)
            .expect("the outgoing geo");
        let b_geo = engine.osc_geo(in_osc, in_local).expect("the incoming geo");
        let plan = MorphPlan::build(&a_geo, &b_geo, MorphMode::Auto);
        let params = engine.oscs[in_osc].scan.clone();
        let frame_index = engine.frame_index(in_osc, in_local);
        scan_frame(&plan.eval(amount), &params, frame_index, 0)
    }

    /// Issue #49: with **static** sides the correspondence is built once for the whole window
    /// and every later frame reuses it — and a reused plan renders exactly the frame a rebuild
    /// would have, so output is unchanged (the digests below are the pre-cache ones).
    ///
    /// Fixture: the motion-off project from `engine_morph_frames_match_the_pre_change_engine`
    /// (`cue0` cut at beat 0, `cue1` morph over beats 4..8). Every frame here is strictly
    /// inside the window (`0 < amount < 1`), so each one takes the correspondence path rather
    /// than an endpoint's own-geometry scan.
    #[test]
    fn issue_49_morph_plan_is_reused_for_static_sides() {
        let p = project(vec![cue("a", 4.0, cut()), cue("b", 8.0, morph(4.0))], false);
        for osc in &p.oscillations {
            assert_eq!(
                osc.motion.preset,
                MotionPreset::Off,
                "the fixture's sides must be static for this test"
            );
        }
        let mut engine = ProjectEngine::new(&p).expect("the project loads");

        // Six frames inside the window (N >= 5), none at an endpoint.
        let beats: Vec<f64> = (0..6).map(|i| 4.5 + 0.5 * f64::from(i)).collect();
        let before = engine.morph_plan_builds();
        let mut frames = Vec::new();
        for &beat in &beats {
            frames.push(engine.frame_at(beat).expect("the frame renders"));
        }
        assert_eq!(
            engine.morph_plan_builds() - before,
            1,
            "static sides must build the plan once for {} frames",
            beats.len()
        );
        assert_eq!(
            engine.morph_correspondence_solves(),
            1,
            "static sides must solve the correspondence once"
        );

        // Every frame is the uncached recipe's frame, byte for byte.
        for (&beat, frame) in beats.iter().zip(&frames) {
            let in_local = beat - 4.0;
            let expected = morph_reference(&mut engine, (0, beat), (1, in_local), in_local / 4.0);
            assert_eq!(
                *frame, expected,
                "beat {beat}: a reused plan must render the rebuilt plan's frame"
            );
        }

        // The frames really do span the window, so "one build" is not one frame six times.
        for (i, frame) in frames.iter().enumerate() {
            for (j, other) in frames.iter().enumerate().skip(i + 1) {
                assert_ne!(
                    frame.xy, other.xy,
                    "beats {} and {} must be different frames",
                    beats[i], beats[j]
                );
            }
        }

        // The a = 0.5 frame keeps its post-#38 digest (measured with the plan rebuilt every
        // frame): the cache changed the cost, not the output.
        let mid = beats
            .iter()
            .position(|&beat| beat == 6.0)
            .expect("the sweep includes a = 0.5");
        assert_eq!(
            frame_digest(&frames[mid]),
            "6d0fa1292e6454158ffd9d12293f12b095df406fd45328cb54e5954bf51d15bc",
            "the cached mid-morph frame changed"
        );

        // A seventh, unseen beat inside the window is still a hit.
        let _ = engine.frame_at(7.5).expect("the frame renders");
        assert_eq!(
            engine.morph_plan_builds() - before,
            1,
            "a new beat with the same geometry pair must reuse the plan"
        );
        // The window's endpoints never build a correspondence (they scan one side's own geo).
        let _ = engine.frame_at(4.0).expect("the frame renders");
        let _ = engine.frame_at(8.0).expect("the frame renders");
        assert_eq!(
            engine.morph_plan_builds() - before,
            1,
            "endpoint scans must not build a correspondence"
        );
    }

    /// Reference recipe with the correspondence solved on the **canonical** pose (issue
    /// #42): each side read at its own local beat 0 — the pose `morph_frame` solves from —
    /// then applied to the current pose with `build_with`. A frame rendered from the cache
    /// has to match this byte for byte.
    fn morph_reference_canonical(
        engine: &mut ProjectEngine,
        (out_osc, out_span, out_local): (usize, f64, f64),
        (in_osc, in_span, in_local): (usize, f64, f64),
        amount: f64,
    ) -> Frame {
        let a_canon = engine
            .projected_side_geo(out_osc, 0.0, out_span)
            .expect("the canonical outgoing geo");
        let b_canon = engine
            .projected_side_geo(in_osc, 0.0, in_span)
            .expect("the canonical incoming geo");
        let corr = MorphPlan::correspondence(&a_canon, &b_canon, MorphMode::Auto);
        let a_geo = engine
            .projected_side_geo(out_osc, out_local, out_span)
            .expect("the current outgoing geo");
        let b_geo = engine
            .projected_side_geo(in_osc, in_local, in_span)
            .expect("the current incoming geo");
        let plan = MorphPlan::build_with(&a_geo, &b_geo, MorphMode::Auto, &corr)
            .expect("the canonical correspondence fits this pose");
        let params = engine.oscs[in_osc].scan.clone();
        let frame_index = engine.frame_index(in_osc, in_local);
        scan_frame(&plan.eval(amount), &params, frame_index, 0)
    }

    /// Issue #42 (the done-when pin): a morph with a **swaying** side keeps **one**
    /// correspondence for the whole window.
    ///
    /// The correspondence is keyed on the pair's topology and solved once from the
    /// canonical pose, so a window whose sides move re-reads only the geometry: the seam
    /// and the direction cannot flip from frame to frame, the search runs once, and the
    /// frame is still the current pose.
    #[test]
    fn issue_42_morph_with_a_swaying_side_keeps_one_correspondence() {
        // The swaying fixture from `engine_morph_geometry_follows_motion`.
        let mut p = project(vec![cue("a", 4.0, cut()), cue("b", 8.0, morph(4.0))], false);
        for osc in &mut p.oscillations {
            osc.motion = MotionSpec::from_legacy(OscMotion {
                mode: MotionMode::Sway,
                period_beats: 2.0,
                amp: 0.10,
                phase: 0.0,
            });
        }
        let mut engine = ProjectEngine::new(&p).expect("the project loads");

        // Irregular spacing, so no two frames land on the same motion phase (a sway period is
        // 2 beats: beats exactly 2 apart would legitimately be identical geometry).
        let beats = [4.1, 4.3, 4.6, 4.9, 5.2, 5.7, 6.0];
        let solves_before = engine.morph_correspondence_solves();
        let builds_before = engine.morph_plan_builds();
        let mut frames = Vec::new();
        for &beat in &beats {
            frames.push(engine.frame_at(beat).expect("the frame renders"));
        }
        assert_eq!(
            engine.morph_correspondence_solves() - solves_before,
            1,
            "a swaying window must solve ONE correspondence for {} frames",
            beats.len()
        );
        assert_eq!(
            engine.morph_plan_builds() - builds_before,
            beats.len() as u64,
            "the geometry is the pose, so it is rebuilt once per frame"
        );

        // Every frame is the canonical-correspondence recipe at that pose, byte for byte.
        for (&beat, frame) in beats.iter().zip(&frames) {
            let in_local = beat - 4.0;
            let expected = morph_reference_canonical(
                &mut engine,
                (0, 4.0, beat),
                (1, 8.0, in_local),
                in_local / 4.0,
            );
            assert_eq!(
                *frame, expected,
                "beat {beat}: the cached correspondence must be the canonical one"
            );
        }

        // The frames really do follow the sway (not one frame repeated), and the window's
        // a = 0.5 frame is pinned at its post-#42 digest.
        for (i, frame) in frames.iter().enumerate() {
            for (j, other) in frames.iter().enumerate().skip(i + 1) {
                assert_ne!(
                    frame.xy, other.xy,
                    "beats {} and {} must be different frames",
                    beats[i], beats[j]
                );
            }
        }
        let mid = beats
            .iter()
            .position(|&beat| beat == 6.0)
            .expect("the sweep includes a = 0.5");
        assert_eq!(
            frame_digest(&frames[mid]),
            "7cafd1c1dc77f85137c491d0bd42a00b449cc7a4994521817a347777230cf4f4",
            "the moving morph frame changed"
        );

        // Re-rendering the same beat with the same geometry is still a hit at both levels.
        let (builds, solves) = (
            engine.morph_plan_builds(),
            engine.morph_correspondence_solves(),
        );
        let again = engine.frame_at(6.0).expect("the frame renders");
        assert_eq!(again, frames[mid]);
        assert_eq!(
            engine.morph_plan_builds(),
            builds,
            "same geometry, same plan"
        );
        assert_eq!(
            engine.morph_correspondence_solves(),
            solves,
            "the topology did not change"
        );

        // A backwards seek onto a beat already rendered reproduces its frame exactly: the
        // correspondence is a function of the document, not of the visit order.
        assert_eq!(
            engine.frame_at(4.6).expect("the frame renders"),
            frames[2],
            "a backwards seek must reproduce the frame"
        );
        let mut fresh = ProjectEngine::new(&p).expect("the project loads");
        assert_eq!(
            fresh.frame_at(6.0).expect("the frame renders"),
            frames[mid],
            "a cold engine at the same beat must render the same frame"
        );
        assert_eq!(fresh.morph_correspondence_solves(), 1);
    }

    /// Issue #49: the cached plan is valid across seeks. A morph window is re-entered at
    /// 0.25, left for 0.75 and re-entered at 0.25 — the pair is unchanged, so the plan is
    /// reused and the frames are the same as on the first visit.
    #[test]
    fn issue_49_morph_plan_cache_survives_a_seek() {
        let p = project(vec![cue("a", 4.0, cut()), cue("b", 8.0, morph(4.0))], true);
        let mut engine = ProjectEngine::new(&p).expect("the project loads");

        let quarter = engine.frame_at(5.0).expect("a = 0.25 renders");
        assert_eq!(engine.morph_plan_builds(), 1, "the first frame builds");
        let three_quarters = engine.frame_at(7.0).expect("a = 0.75 renders");
        assert_eq!(
            engine.morph_plan_builds(),
            1,
            "a = 0.75 is the same geometry pair, so it must reuse the plan"
        );
        assert_ne!(quarter, three_quarters, "the two amounts differ");

        let seeked_back = engine.frame_at(5.0).expect("a = 0.25 renders again");
        assert_eq!(
            seeked_back, quarter,
            "a backwards seek must reproduce the frame"
        );
        assert_eq!(
            engine.morph_plan_builds(),
            1,
            "a backwards seek onto the same pair must reuse the plan"
        );
        assert_eq!(
            engine.frame_at(7.0).expect("a = 0.75 renders again"),
            three_quarters
        );
        assert_eq!(engine.morph_plan_builds(), 1);

        // A loop wrap lands on the same pair too (total = 12 beats).
        assert_eq!(
            engine.frame_at(17.0).expect("the wrapped beat renders"),
            quarter
        );
        assert_eq!(
            engine.morph_plan_builds(),
            1,
            "a loop wrap onto the same pair must reuse the plan"
        );

        // Out of order, from cold: the plan is a function of the pair, not of the visit order.
        let mut fresh = ProjectEngine::new(&p).expect("the project loads");
        assert_eq!(fresh.frame_at(7.0).expect("a = 0.75"), three_quarters);
        assert_eq!(fresh.frame_at(5.0).expect("a = 0.25"), quarter);
        assert_eq!(fresh.morph_plan_builds(), 1);
    }

    /// Issue #49: the fingerprint separates every change `MorphPlan::build` would see, and
    /// ignores what is not geometry (`Geo::version`), so a "hit" cannot be a stale plan.
    #[test]
    fn issue_49_morph_fingerprint_separates_geometry_changes() {
        use owb_core::geo::{Stroke, StrokeId};

        fn geo() -> Geo {
            let mut geo = Geo::new();
            geo.strokes.push(Stroke {
                pts: vec![[0.0, 0.0, 0.0], [1.0, 0.5, 0.0], [2.0, 0.0, 0.25]],
                weight: 1.0,
                id: StrokeId(7),
                group: 1,
                closed: false,
            });
            geo
        }

        let base = geo();
        // Content, not identity: a second, separately built value fingerprints the same.
        assert_eq!(fingerprint(&base), fingerprint(&geo()));
        // `Geo::version` is a mutation counter, not geometry: it must not force a rebuild.
        let mut bumped = geo();
        let _ = bumped.bump();
        assert_ne!(bumped.version, base.version);
        assert_eq!(fingerprint(&bumped), fingerprint(&base));

        // One coordinate bit, in x and in z.
        let mut bit = geo();
        bit.strokes[0].pts[1][0] = f64::from_bits(1.0f64.to_bits() ^ 1);
        assert_ne!(fingerprint(&bit), fingerprint(&base), "one x bit");
        let mut bit_z = geo();
        bit_z.strokes[0].pts[2][2] = f64::from_bits(0.25f64.to_bits() ^ 1);
        assert_ne!(fingerprint(&bit_z), fingerprint(&base), "one z bit");

        // One more point.
        let mut longer = geo();
        longer.strokes[0].pts.push([3.0, 0.0, 0.0]);
        assert_ne!(fingerprint(&longer), fingerprint(&base), "one point");
        // The same point count, redistributed over two strokes.
        let mut split = geo();
        let last = split.strokes[0].pts.pop().expect("the stroke has a point");
        split.strokes.push(Stroke {
            pts: vec![last],
            weight: 1.0,
            id: StrokeId(8),
            group: 1,
            closed: false,
        });
        assert_ne!(fingerprint(&split), fingerprint(&base), "stroke split");

        // One closed flag, one weight ULP, one group, one stroke id.
        let mut closed = geo();
        closed.strokes[0].closed = true;
        assert_ne!(fingerprint(&closed), fingerprint(&base), "closed");
        let mut weight = geo();
        weight.strokes[0].weight = f32::from_bits(1.0f32.to_bits() + 1);
        assert_ne!(fingerprint(&weight), fingerprint(&base), "weight");
        let mut group = geo();
        group.strokes[0].group = 2;
        assert_ne!(fingerprint(&group), fingerprint(&base), "group");
        let mut id = geo();
        id.strokes[0].id = StrokeId(9);
        assert_ne!(fingerprint(&id), fingerprint(&base), "stroke id");

        // The mode is part of the cached key, so a mode change cannot reuse a plan either.
        let key = |mode| MorphKey {
            mode,
            a: topology(&base),
            b: topology(&geo()),
        };
        assert_eq!(key(MorphMode::Auto), key(MorphMode::Auto));
        assert_ne!(key(MorphMode::Auto), key(MorphMode::Pair));

        // Issue #42: the **topology** key is what the correspondence is cached on. It is
        // blind to coordinates — that is the point: a sway must keep the correspondence —
        // and separates every structural change the plan's shape depends on.
        assert_eq!(topology(&base), topology(&geo()));
        let mut moved = geo();
        moved.strokes[0].pts[0] = [9.0, -3.0, 4.0];
        moved.strokes[0].pts[1][1] = f64::from_bits(moved.strokes[0].pts[1][1].to_bits() ^ 1);
        assert_eq!(
            topology(&moved),
            topology(&base),
            "a coordinate must not change the topology"
        );
        assert_ne!(
            fingerprint(&moved),
            fingerprint(&base),
            "the pose fingerprint must separate a moved point"
        );
        assert_ne!(topology(&longer), topology(&base), "one point");
        assert_ne!(topology(&split), topology(&base), "stroke split");
        assert_ne!(topology(&closed), topology(&base), "closed");
        assert_ne!(topology(&group), topology(&base), "group");
        assert_ne!(topology(&id), topology(&base), "stroke id");
        // Weight is drawing style: the correspondence never reads it, the plan geometry
        // copies it from `a` — so the pose fingerprint separates it and the topology does
        // not.
        assert_eq!(topology(&weight), topology(&base), "weight is not topology");
        assert_ne!(
            fingerprint(&weight),
            fingerprint(&base),
            "weight reaches the plan"
        );
        // `Geo::version` is neither geometry nor topology.
        assert_eq!(topology(&bumped), topology(&base));
    }

    #[test]
    fn engine_cut_switches_exactly_at_the_boundary() {
        let p = project(vec![cue("a", 4.0, cut()), cue("b", 4.0, cut())], false);
        let mut engine = ProjectEngine::new(&p).expect("the project loads");
        let eps = 1e-6;
        let a = engine.side_frame(0, 4.0 - eps).unwrap();
        let b = engine.side_frame(1, 0.0).unwrap();
        let before = engine.frame_at(4.0 - eps).unwrap();
        let at = engine.frame_at(4.0).unwrap();
        assert_eq!(before, a, "just before the boundary is still cue 0's frame");
        assert_eq!(at, b, "the boundary is cue 1's first frame");
        assert_ne!(before.xy, at.xy);
    }

    #[test]
    fn engine_blend_alternates_samples_and_hits_both_endpoints() {
        let p = project(vec![cue("a", 4.0, cut()), cue("b", 8.0, blend(2.0))], false);
        let mut engine = ProjectEngine::new(&p).expect("the project loads");
        let n = engine.samples_per_frame() as usize;
        assert_eq!(n, N as usize);

        let a = engine.side_frame(0, 5.0).unwrap();
        let b = engine.side_frame(1, 1.0).unwrap();
        let mid = engine.frame_at(5.0).unwrap();
        assert_eq!(mid.n, a.n, "blend must keep the frame length");
        for i in 0..n {
            let got = (mid.xy[2 * i], mid.xy[2 * i + 1]);
            let from_a = (a.xy[2 * i], a.xy[2 * i + 1]);
            let from_b = (b.xy[2 * i], b.xy[2 * i + 1]);
            assert_ne!(from_a, from_b, "sample {i} cannot tell the sides apart");
            if i % 2 == 0 {
                assert_eq!(got, from_a, "sample {i} must come from A at a = 0.5");
            } else {
                assert_eq!(got, from_b, "sample {i} must come from B at a = 0.5");
            }
        }

        // a = 0 draws A's samples byte for byte (the frame index stays the incoming
        // side's, since the project frame belongs to the incoming cue).
        let start = engine.frame_at(4.0).unwrap();
        let a_at_4 = engine.side_frame(0, 4.0).unwrap();
        assert_eq!(start.xy, a_at_4.xy);
        assert_eq!(start.n, a_at_4.n);
        assert_eq!(start.index, 0, "frame index is the incoming local beat's");
        // The end of the window is B's frame at its local beat.
        let end = engine.frame_at(6.0).unwrap();
        assert_eq!(end, engine.side_frame(1, 2.0).unwrap());
        // Repeatable.
        assert_eq!(engine.frame_at(5.0).unwrap(), mid);
    }

    #[test]
    fn blend_frames_endpoints_alternation_and_length_check() {
        let a = Frame::from_xy(3, 4, vec![0.0, 0.0, 1.0, 0.0, 2.0, 0.0, 3.0, 0.0]);
        let b = Frame::from_xy(4, 4, vec![10.0, 0.0, 11.0, 0.0, 12.0, 0.0, 13.0, 0.0]);
        assert_eq!(blend_frames(&a, &b, 0.0).unwrap().xy, a.xy);
        assert_eq!(blend_frames(&a, &b, 1.0).unwrap().xy, b.xy);
        let mid = blend_frames(&a, &b, 0.5).unwrap();
        assert_eq!(mid.index, b.index, "the incoming frame owns the index");
        assert_eq!(mid.xy, vec![0.0, 0.0, 11.0, 0.0, 2.0, 0.0, 13.0, 0.0]);
        assert!(blend_frames(&a, &Frame::new(0, 5), 0.5).is_err());
    }

    #[test]
    fn engine_morph_matches_the_documented_pipeline_and_sits_between() {
        let p = project(vec![cue("a", 4.0, cut()), cue("b", 8.0, morph(4.0))], false);
        let mut engine = ProjectEngine::new(&p).expect("the project loads");

        // The pre-scan geometries at the transition's two local beats.
        let a_geo = engine.osc_geo(0, 4.0).unwrap();
        let b_geo = engine.osc_geo(1, 0.0).unwrap();
        let params = engine.oscs[1].scan.clone();

        // a = 0: the scan of A's own geometry (no correspondence is built at the edge).
        let idx0 = engine.frame_index(1, 0.0);
        let got0 = engine.frame_at(4.0).unwrap();
        let raw_a = scan_frame(&a_geo, &params, idx0, 0);
        assert_eq!(got0, raw_a, "a = 0 must be the scan of A's geometry");

        // a = 1: the exact end of the window is the scan of B's geometry.
        let idx1 = engine.frame_index(1, 4.0);
        let got1 = engine.frame_at(8.0).unwrap();
        let raw_b = scan_frame(&b_geo, &params, idx1, 0);
        assert_eq!(got1, raw_b, "a = 1 must be the scan of B's geometry");

        // Midway the engine scans MorphPlan::eval(0.5) of the two geometries.
        let plan = MorphPlan::build(&a_geo, &b_geo, MorphMode::Auto);
        let idx_mid = engine.frame_index(1, 2.0);
        let expected_mid = scan_frame(&plan.eval(0.5), &params, idx_mid, 0);
        let mid = engine.frame_at(6.0).unwrap();
        assert_eq!(
            mid, expected_mid,
            "the mid-morph frame must be the morphed geometry"
        );
        assert_ne!(mid.xy, got0.xy);
        assert_ne!(mid.xy, got1.xy);

        // Its geometry lies between the two sides.
        let mid_geo = plan.eval(0.5);
        let a_side = plan.eval(0.0);
        let b_side = plan.eval(1.0);
        let to_a = mean_distance(&mid_geo, &a_side);
        let to_b = mean_distance(&mid_geo, &b_side);
        let span = mean_distance(&a_side, &b_side);
        assert!(span > 1e-3, "the two shapes must actually differ: {span}");
        assert!(
            to_a < span && to_b < span,
            "morph midpoint must sit between: {to_a} and {to_b} vs {span}"
        );
    }

    #[test]
    fn engine_applies_motion_to_the_transform_node() {
        let mut p = project(vec![cue("a", 8.0, cut())], false);
        p.oscillations[0].motion = crate::motion::MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 2.0,
            amp: 0.10,
            phase: 0.0,
        });
        let mut engine = ProjectEngine::new(&p).expect("the project loads");
        let base = engine.oscs[0]
            .xform
            .as_ref()
            .expect("the fixture has a transform")
            .base
            .clone();
        let wanted = crate::motion::transform_params(&p.oscillations[0].motion, &base, 0.5);
        let _ = engine.side_frame(0, 0.5).unwrap();
        assert_eq!(
            engine.oscs[0].plan.params("xform").unwrap(),
            wanted.as_slice(),
            "the plan must hold the beat-driven transform parameters"
        );
        let other = crate::motion::transform_params(&p.oscillations[0].motion, &base, 1.0);
        assert_ne!(wanted, other, "two local beats in a period must differ");
    }

    /// The pre-change legacy motion formula, inlined so the target-routed engine writes are
    /// compared against exactly what `OscMotion::transform_params` computed before s2b-09.
    fn legacy_motion_params(motion: OscMotion, base: &[f64], local_beat: f64) -> Vec<f64> {
        let mut p = base.to_vec();
        while p.len() < 5 {
            p.push(match p.len() {
                0..=2 => 0.0,
                _ => 1.0,
            });
        }
        if motion.mode == MotionMode::Off {
            return p;
        }
        let period = if motion.period_beats.is_finite() && motion.period_beats > 0.0 {
            motion.period_beats
        } else {
            1.0
        };
        let beat = if local_beat.is_finite() {
            local_beat
        } else {
            0.0
        };
        let theta = (beat / period + motion.phase).rem_euclid(1.0) * std::f64::consts::TAU;
        match motion.mode {
            MotionMode::Off => {}
            MotionMode::Sway => {
                p[2] += 90.0 * motion.amp * theta.sin();
                p[1] += 0.18 * motion.amp * (2.0 * theta).sin();
                p[4] *= 1.0 + 0.4 * motion.amp * (theta + 0.7).sin();
            }
            MotionMode::Spin => {
                p[2] += 360.0 * (beat / period + motion.phase).rem_euclid(1.0);
            }
            MotionMode::Pulse => {
                let s = 1.0 - 1.4 * motion.amp * (0.5 - 0.5 * theta.cos());
                p[3] *= s;
                p[4] *= s;
            }
        }
        p
    }

    #[test]
    fn engine_motion_tracks_write_through_param_targets() {
        let cases = [
            (MotionMode::Sway, "sway"),
            (MotionMode::Spin, "spin"),
            (MotionMode::Pulse, "pulse"),
        ];
        for (mode, label) in cases {
            let mut p = project(vec![cue("a", 8.0, cut())], false);
            p.oscillations[0].motion = MotionSpec::from_legacy(OscMotion {
                mode,
                period_beats: 2.0,
                amp: 0.10,
                phase: 0.0,
            });
            let base = {
                let mut off = p.clone();
                off.oscillations[0].motion = crate::motion::MotionSpec::default();
                let engine = ProjectEngine::new(&off).expect("the off project loads");
                engine.oscs[0]
                    .xform
                    .as_ref()
                    .expect("the fixture has a transform")
                    .base
                    .clone()
            };
            let mut reference = p.clone();
            reference.oscillations[0].motion = crate::motion::MotionSpec::default();
            let mut reference_engine = ProjectEngine::new(&reference).expect("reference loads");
            let mut engine = ProjectEngine::new(&p).expect("the moving project loads");
            for beat in [0.0, 0.5, 1.0] {
                let wanted = legacy_motion_params(
                    OscMotion {
                        mode,
                        period_beats: 2.0,
                        amp: 0.10,
                        phase: 0.0,
                    },
                    &base,
                    beat,
                );
                let got = engine.side_frame(0, beat).expect("the frame renders");
                assert_eq!(
                    engine.oscs[0].plan.params("xform").unwrap(),
                    wanted.as_slice(),
                    "{label}: transform parameters at beat {beat} must match the old formula"
                );
                // The frame is bit-identical to the pre-change engine: a motion-off engine
                // with the old formula written straight to the plan.
                reference_engine.oscs[0]
                    .plan
                    .set_params("xform", &wanted)
                    .expect("write old formula params");
                let frame_index = reference_engine.frame_index(0, beat);
                let fs = reference_engine.oscs[0].profile.fs;
                let n = reference_engine.n;
                let ctx = FrameCtx::new(frame_index, n, fs);
                let expected = reference_engine.oscs[0]
                    .plan
                    .eval_frame(&ctx)
                    .expect("reference frame renders");
                assert_frames_bit_identical(
                    &got,
                    &expected,
                    &format!("{label} beat {beat} legacy frame"),
                );
            }
        }
    }

    #[test]
    fn engine_motion_off_restores_the_base_transform() {
        let mut p = project(vec![cue("a", 8.0, cut())], false);
        p.oscillations[0].motion = MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 2.0,
            amp: 0.10,
            phase: 0.0,
        });
        let mut engine = ProjectEngine::new(&p).expect("the moving project loads");
        let base = engine.oscs[0]
            .xform
            .as_ref()
            .expect("the fixture has a transform")
            .base
            .clone();
        let _moving = engine.frame_at(0.5).expect("the moving frame renders");
        assert_ne!(
            engine.oscs[0].plan.params("xform").unwrap(),
            base.as_slice(),
            "the moving frame must actually move the transform"
        );
        // Switching the compiled spec off on the same plan (which still holds the loud
        // params) must rewrite the transform back to its base.
        engine.oscs[0].motion = crate::motion::MotionSpec::default();
        let _ = engine.side_frame(0, 0.25).expect("the off frame renders");
        assert_eq!(
            engine.oscs[0].plan.params("xform").unwrap(),
            base.as_slice(),
            "motion off must restore the base transform exactly"
        );
        let mut off = p.clone();
        off.oscillations[0].motion = crate::motion::MotionSpec::default();
        let mut off_engine = ProjectEngine::new(&off).expect("the off project loads");
        let expected = off_engine.frame_at(0.25).expect("the off frame renders");
        let got = engine.frame_at(0.25).expect("the off frame renders again");
        assert_frames_bit_identical(&got, &expected, "motion off after a moving frame");
    }

    #[test]
    fn engine_motion_custom_tracks_do_not_disturb_the_scan() {
        let p = project(vec![cue("a", 4.0, cut())], false);
        let mut custom = ProjectEngine::new(&p).expect("the project loads");
        custom.oscs[0].motion = MotionSpec {
            preset: MotionPreset::Custom,
            period_beats: 2.0,
            amp: 0.1,
            phase: 0.0,
            loop_: true,
            tracks: vec![MotionTrack {
                target: "xform.rx".into(),
                source: TrackSource::Lfo(Lfo {
                    shape: LfoShape::Sine,
                    rate_hz: 1.0,
                    depth: 1.0,
                    offset: 0.0,
                    phase: 0.0,
                }),
                amount: 45.0,
                offset: 0.0,
                period_beats: 2.0,
                phase: 0.0,
                mode: TrackMode::Add,
            }],
            legacy_mode: None,
        };
        let mut still = ProjectEngine::new(&p).expect("the project loads");
        let beat = 0.5;
        let got = custom.frame_at(beat).expect("the custom frame renders");
        let base = still.frame_at(beat).expect("the static frame renders");
        let xform = custom.oscs[0]
            .xform
            .as_ref()
            .expect("the fixture has a transform")
            .id
            .clone();
        let ids: Vec<String> = custom.oscs[0]
            .graph
            .nodes
            .iter()
            .map(|node| node.id.clone())
            .collect();
        for id in ids {
            let a = custom.oscs[0].plan.params(&id).expect("custom plan params");
            let b = still.oscs[0].plan.params(&id).expect("static plan params");
            if id == xform {
                assert_ne!(a, b, "the custom xform track must change the transform");
            } else {
                assert_eq!(a, b, "node {id:?} must not be disturbed by motion");
            }
        }
        assert_ne!(got.xy, base.xy, "the transform track must reach the scan");
        assert_eq!(
            custom.oscs[0].scan, still.oscs[0].scan,
            "scan parameters must be unchanged"
        );
    }

    #[test]
    fn engine_frame_at_is_repeatable_and_seek_safe() {
        let p = project(
            vec![
                cue("a", 4.0, cut()),
                cue("b", 6.0, blend(2.0)),
                cue("a", 6.0, morph(3.0)),
            ],
            true,
        );
        let mut engine = ProjectEngine::new(&p).expect("the project loads");
        let beats: Vec<f64> = (0..40).map(|i| i as f64 * 0.41).collect();
        let forward: Vec<Frame> = beats
            .iter()
            .map(|&beat| engine.frame_at(beat).unwrap())
            .collect();
        let backward: Vec<Frame> = beats
            .iter()
            .rev()
            .map(|&beat| engine.frame_at(beat).unwrap())
            .collect();
        for (i, &beat) in beats.iter().enumerate() {
            assert_eq!(
                forward[i],
                backward[beats.len() - 1 - i],
                "beat {beat} depends on evaluation order"
            );
        }
        assert_eq!(engine.frame_at(beats[7]).unwrap(), forward[7]);

        // A loop is exactly periodic in the beat: b and b + total are the same pose.
        let total = engine.project().total_beats();
        for &beat in beats.iter().take(10) {
            assert_eq!(
                engine.frame_at(beat).unwrap(),
                engine.frame_at(beat + total).unwrap(),
                "loop wrap changed the pose at beat {beat}"
            );
        }
    }

    #[test]
    fn engine_rejects_mixed_frame_lengths() {
        let mut p = project(vec![cue("a", 4.0, cut())], false);
        p.oscillations[1].graph.nodes[3].params = vec![256.0];
        let err = ProjectEngine::new(&p).expect_err("mixed budgets must not load");
        assert!(err.contains("128") && err.contains("256"), "{err}");
        assert!(err.contains("a") && err.contains("b"), "{err}");
    }

    #[test]
    fn engine_rejects_a_non_scan_sink() {
        let mut g = Graph::new();
        let text = g.add_node(Node::new("t", "text").with_text("A"));
        let fit = g.add_node(Node::new("fit", "fit"));
        g.connect((text, 0), (fit, 0));
        let mut p = project(vec![cue("a", 4.0, cut())], false);
        p.oscillations = vec![Oscillation::new("a", g)];
        let err = ProjectEngine::new(&p).expect_err("a geometry sink cannot be played");
        assert!(err.contains("not a scan node"), "{err}");
    }

    #[test]
    fn engine_rejects_motion_without_a_transform_node() {
        let mut g = Graph::new();
        let text = g.add_node(Node::new("t", "text").with_text("A"));
        let scan = g.add_node(Node::new("s", "scan").with_params(vec![N]));
        g.connect((text, 0), (scan, 0));
        let mut p = project(vec![cue("a", 4.0, cut())], false);
        p.oscillations = vec![Oscillation::new("a", g)];
        p.oscillations[0].motion.preset = MotionPreset::Sway;
        let err = ProjectEngine::new(&p).expect_err("sway needs a transform");
        assert!(err.contains("transform node"), "{err}");
    }

    #[test]
    fn engine_rejects_a_non_finite_beat_without_panicking() {
        let p = project(vec![cue("a", 4.0, cut())], false);
        let mut engine = ProjectEngine::new(&p).unwrap();
        assert!(engine.frame_at(f64::NAN).is_err());
        assert!(engine.frame_at(f64::INFINITY).is_err());
        // Negative beats clamp to the start rather than failing.
        let first = engine.frame_at(0.0).unwrap();
        assert_eq!(engine.frame_at(-2.0).unwrap(), first);
    }

    /// One oscillation named `a`, one 8-beat cue at 120 bpm.
    fn single_osc(osc: Oscillation) -> Project {
        let mut p = project(vec![cue("a", 8.0, cut())], false);
        p.oscillations = vec![osc];
        p
    }

    fn render_osc(osc: Oscillation, beat: f64) -> Frame {
        let p = single_osc(osc);
        let mut engine = ProjectEngine::new(&p).expect("the camera project loads");
        engine.frame_at(beat).expect("the frame renders")
    }

    /// A `text -> fit -> transform -> project -> scan` graph whose `project` node carries
    /// its own (identity) camera.
    fn graph_with_project_node(text: &str) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let xform =
            g.add_node(Node::new("xform", "transform").with_params(vec![0.0, 0.0, 0.0, 1.0, 1.0]));
        let project = g.add_node(Node::new("cam", "project"));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![N]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (xform, 0));
        g.connect((xform, 0), (project, 0));
        g.connect((project, 0), (scan, 0));
        g
    }

    #[test]
    fn osc_camera_identity_renders_byte_identically() {
        let base = osc("a", "A", 0.0);
        assert!(base.camera.is_none());
        let mut identity = base.clone();
        identity.camera = Some(OscCamera::default());
        assert!(OscCamera::default().is_identity());

        // The same `.osc` written with `"camera": {}` (all fields defaulted).
        let json = to_osc_json(&base).expect("the fixture serialises");
        let mut value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        value
            .as_object_mut()
            .expect("an object")
            .insert("camera".into(), serde_json::json!({}));
        let with_empty_json = serde_json::to_string(&value).expect("serialises");
        let from_empty = parse_osc(&with_empty_json).expect("the camera: {} document parses");
        assert_eq!(from_empty.camera, Some(OscCamera::default()));

        let without = render_osc(base, 1.0);
        assert!(
            without.xy.iter().any(|&v| v != 0.0),
            "the fixture draws something"
        );
        let with_identity = render_osc(identity, 1.0);
        let with_empty = render_osc(from_empty, 1.0);
        assert_frames_bit_identical(&with_identity, &without, "Some(identity) camera");
        assert_frames_bit_identical(&with_empty, &without, "camera `{}` JSON");
    }

    #[test]
    fn osc_camera_move_changes_the_wav() {
        let base = osc("a", "A", 0.0);
        let identity_frame = render_osc(base.clone(), 1.0);

        // Yaw 30: the engine injects a `project` node with the camera's params, and the
        // samples change deterministically.
        let mut yawed = base.clone();
        yawed.camera = Some(OscCamera {
            yaw: 30.0,
            ..OscCamera::default()
        });
        let p = single_osc(yawed);
        let mut engine = ProjectEngine::new(&p).expect("the yaw project loads");
        let geo_id = engine.oscs[0]
            .camera_node
            .clone()
            .expect("the injected project node is the scan's geometry feed");
        assert_eq!(
            geo_id, "camera",
            "the injected project node feeds the scan's geometry port"
        );
        assert_eq!(
            engine.oscs[0].plan.params(&geo_id).unwrap()[3],
            30.0,
            "the injected node carries the camera yaw"
        );
        let yaw_a = engine.frame_at(1.0).expect("the frame renders");
        let yaw_b = engine.frame_at(1.0).expect("the frame renders again");
        assert_frames_bit_identical(&yaw_a, &yaw_b, "yaw 30 repeated render");
        let yaw_fresh = render_osc(p.oscillations[0].clone(), 1.0);
        assert_frames_bit_identical(&yaw_a, &yaw_fresh, "yaw 30 fresh engine");
        assert!(
            !frames_bit_equal(&yaw_a, &identity_frame),
            "yaw 30 must change the sample bits"
        );

        // Perspective mode likewise changes the render and is deterministic.
        let mut persp = base;
        persp.camera = Some(OscCamera {
            mode: OscCameraMode::Persp,
            ..OscCamera::default()
        });
        let persp_a = render_osc(persp.clone(), 1.0);
        let persp_b = render_osc(persp, 1.0);
        assert_frames_bit_identical(&persp_a, &persp_b, "persp repeated render");
        assert!(
            !frames_bit_equal(&persp_a, &identity_frame),
            "persp mode must change the sample bits"
        );
        assert!(
            !frames_bit_equal(&persp_a, &yaw_a),
            "persp and yaw 30 must be different views"
        );
    }

    #[test]
    fn osc_camera_ignored_when_graph_has_a_project_node() {
        let base = Oscillation::new("a", graph_with_project_node("A"));
        assert!(base.camera.is_none());
        let mut posed = base.clone();
        posed.camera = Some(OscCamera {
            yaw: 30.0,
            ..OscCamera::default()
        });

        let p = single_osc(posed);
        let mut engine = ProjectEngine::new(&p).expect("the project loads");
        assert_eq!(
            engine.oscs[0].camera_node.as_deref(),
            Some("cam"),
            "the graph's own project node stays wired to the scan"
        );
        assert_eq!(
            engine.oscs[0].plan.params("cam").unwrap()[3],
            0.0,
            "the graph's own camera parameters are untouched"
        );
        let with_camera = engine.frame_at(1.0).expect("the frame renders");
        let without = render_osc(base, 1.0);
        assert_frames_bit_identical(
            &with_camera,
            &without,
            "oscillation camera ignored when graph has a project node",
        );
    }

    // ------------------------------------------------------------- oscillation morph (s2b-06)

    /// `text -> fit -> warp-bend -> xform -> scan`.
    fn graph_warp(text: &str, tx: f64) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let warp = g.add_node(Node::new("warp", "warp-bend"));
        let xform =
            g.add_node(Node::new("xform", "transform").with_params(vec![tx, 0.0, 0.0, 1.0, 1.0]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![N]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (warp, 0));
        g.connect((warp, 0), (xform, 0));
        g.connect((xform, 0), (scan, 0));
        g
    }

    /// `text -> fit -> xform -> project (yaw) -> scan`.
    fn graph_with_camera(text: &str, yaw: f64) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let xform =
            g.add_node(Node::new("xform", "transform").with_params(vec![0.0, 0.0, 0.0, 1.0, 1.0]));
        let camera = g
            .add_node(Node::new("cam", "project").with_params(vec![0.0, 1.0, 50.0, yaw, 0.0, 5.0]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![N]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (xform, 0));
        g.connect((xform, 0), (camera, 0));
        g.connect((camera, 0), (scan, 0));
        g
    }

    fn overrides(pairs: &[(&str, f64)]) -> BTreeMap<String, f64> {
        pairs
            .iter()
            .map(|(id, value)| ((*id).to_string(), *value))
            .collect()
    }

    fn morph_variant(
        t: f64,
        xform: BTreeMap<String, f64>,
        warp: BTreeMap<String, f64>,
        cam: BTreeMap<String, f64>,
    ) -> OscMorph {
        OscMorph {
            target: OscMorphTarget::Variant {
                fit: BTreeMap::new(),
                xform,
                warp,
                cam,
            },
            mode: OscMorphMode::Auto,
            t,
            sweep: None,
            t_override: None,
        }
    }

    /// One cue of `length` beats (with `transition`) playing the oscillation `played`,
    /// over `oscs`.
    fn project_playing(
        oscs: Vec<Oscillation>,
        played: &str,
        length: f64,
        transition: Transition,
    ) -> Project {
        let mut p = project(vec![cue(played, length, transition)], false);
        p.oscillations = oscs;
        p
    }

    fn xy_bits(frame: &Frame) -> Vec<u32> {
        frame.xy.iter().map(|v| v.to_bits()).collect()
    }

    #[test]
    fn morph_t_zero_is_byte_identical_to_no_morph() {
        let base = Oscillation::new("a", graph_warp("A", 0.0));
        let base_frame = render_osc(base.clone(), 1.0);

        // Variant (xform + warp) at t = 0.
        let mut variant = base.clone();
        variant.morph = Some(morph_variant(
            0.0,
            overrides(&[("xform.tx", 0.4), ("xform.rz", 20.0)]),
            overrides(&[("warp.amount", 0.5)]),
            BTreeMap::new(),
        ));
        let got = render_osc(variant, 1.0);
        assert_frames_bit_identical(&got, &base_frame, "variant morph at t = 0");

        // Sweep with from = 0 at local beat 0 (t_eff = 0), with a non-zero static t that
        // the sweep must ignore.
        let mut swept = base.clone();
        let mut sweep_morph = morph_variant(
            0.9,
            overrides(&[("xform.tx", 0.4)]),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        sweep_morph.sweep = Some(OscMorphSweep {
            from: 0.0,
            to: 1.0,
            ease: Ease::InOut,
        });
        swept.morph = Some(sweep_morph);
        let got = render_osc(swept, 0.0);
        let base_at_zero = render_osc(base.clone(), 0.0);
        assert_frames_bit_identical(&got, &base_at_zero, "sweep morph at from = 0");

        // Oscillation target at t = 0.
        let mut targeting = base.clone();
        targeting.morph = Some(OscMorph {
            target: OscMorphTarget::Oscillation { name: "b".into() },
            mode: OscMorphMode::Auto,
            t: 0.0,
            sweep: None,
            t_override: None,
        });
        let morph_project = project_playing(vec![targeting, osc("b", "B", 0.3)], "a", 8.0, cut());
        let mut engine = ProjectEngine::new(&morph_project).expect("the morph project loads");
        let got = engine.frame_at(1.0).expect("the frame renders");
        assert_frames_bit_identical(&got, &base_frame, "oscillation-target morph at t = 0");
    }

    #[test]
    fn morph_t_one_equals_the_overridden_oscillation() {
        // Variant with xform + warp overrides at t = 1 equals the same overrides written
        // into the graph with `targets::write` and no morph.
        let base = Oscillation::new("a", graph_warp("A", 0.0));
        let mut morphing = base.clone();
        morphing.morph = Some(morph_variant(
            1.0,
            overrides(&[("xform.tx", 0.4), ("xform.rz", 25.0)]),
            overrides(&[("warp.amount", 0.5)]),
            BTreeMap::new(),
        ));
        let mut written_graph = graph_warp("A", 0.0);
        crate::targets::write(&mut written_graph, "xform.tx", 0.4).expect("xform.tx writes");
        crate::targets::write(&mut written_graph, "xform.rz", 25.0).expect("xform.rz writes");
        crate::targets::write(&mut written_graph, "warp.amount", 0.5).expect("warp.amount writes");
        let written = Oscillation::new("a", written_graph);
        let got = render_osc(morphing, 1.0);
        let want = render_osc(written, 1.0);
        assert_frames_bit_identical(&got, &want, "variant t = 1 equals the overridden graph");

        // cam.yaw variant at t = 1 equals an oscillation carrying that camera.
        let cam_base = Oscillation::new("a", graph("A", 0.0));
        let mut cam_morph = cam_base.clone();
        cam_morph.morph = Some(morph_variant(
            1.0,
            BTreeMap::new(),
            BTreeMap::new(),
            overrides(&[("cam.yaw", 40.0)]),
        ));
        let mut cam_osc = cam_base;
        cam_osc.camera = Some(OscCamera {
            yaw: 40.0,
            ..OscCamera::default()
        });
        let got = render_osc(cam_morph, 1.0);
        let want = render_osc(cam_osc, 1.0);
        assert_frames_bit_identical(&got, &want, "cam.yaw variant at t = 1");

        // Oscillation target: t = 1 equals the named oscillation's own frame at the same
        // beat (same scan parameters, same camera).
        let b_osc = osc("b", "B", 0.3);
        let mut a_osc = osc("a", "A", 0.0);
        a_osc.morph = Some(OscMorph {
            target: OscMorphTarget::Oscillation { name: "b".into() },
            mode: OscMorphMode::Auto,
            t: 1.0,
            sweep: None,
            t_override: None,
        });
        let morph_project = project_playing(vec![a_osc, b_osc.clone()], "a", 8.0, cut());
        let mut morph_engine = ProjectEngine::new(&morph_project).expect("morph project loads");
        let got = morph_engine.frame_at(2.0).expect("the frame renders");
        let own_project = project_playing(vec![b_osc], "b", 8.0, cut());
        let mut own_engine = ProjectEngine::new(&own_project).expect("own project loads");
        let want = own_engine.frame_at(2.0).expect("the frame renders");
        assert_frames_bit_identical(
            &got,
            &want,
            "oscillation target t = 1 equals the named oscillation",
        );
    }

    #[test]
    fn morph_sweep_is_deterministic_and_follows_the_ease() {
        let eases = [Ease::Linear, Ease::In, Ease::Out, Ease::InOut];
        let span = 4.0;
        let fractions = [0.0, 0.25, 0.5, 0.75, 1.0];
        for ease in eases {
            let sweep = OscMorphSweep {
                from: 0.2,
                to: 0.8,
                ease,
            };
            for &fraction in &fractions {
                let expected = 0.2 + (0.8 - 0.2) * ease.apply(fraction);
                let got = sweep.t_at(fraction * span, span);
                assert!(
                    (got - expected).abs() < 1e-12,
                    "ease {ease:?} at {fraction}: {got} vs {expected}"
                );
            }
            let morph = OscMorph {
                target: OscMorphTarget::Variant {
                    fit: BTreeMap::new(),
                    xform: overrides(&[("xform.tx", 0.4)]),
                    warp: BTreeMap::new(),
                    cam: BTreeMap::new(),
                },
                mode: OscMorphMode::Auto,
                t: 0.95,
                sweep: Some(sweep),
                t_override: None,
            };
            // The static t is ignored while a sweep is present.
            let expected = 0.2 + (0.8 - 0.2) * ease.apply(0.25);
            assert!((morph.t_at(span * 0.25, span) - expected).abs() < 1e-12);

            let base = Oscillation::new("a", graph("A", 0.0));
            let mut swept = base.clone();
            swept.morph = Some(morph.clone());
            let p = single_osc(swept);
            let mut sweep_engine = ProjectEngine::new(&p).expect("sweep project loads");
            let mut second_engine = ProjectEngine::new(&p).expect("sweep project loads");
            for &fraction in &fractions {
                let beat = fraction * 8.0;
                let t_eff = morph.t_at(beat, 8.0);
                let mut static_osc = base.clone();
                let mut static_morph = morph.clone();
                static_morph.sweep = None;
                static_morph.t = t_eff;
                static_osc.morph = Some(static_morph);
                let mut static_engine =
                    ProjectEngine::new(&single_osc(static_osc)).expect("static project loads");
                let first = sweep_engine.frame_at(beat).expect("the frame renders");
                let second = second_engine.frame_at(beat).expect("the frame renders");
                let static_frame = static_engine.frame_at(beat).expect("the frame renders");
                assert_frames_bit_identical(&first, &second, "sweep two runs");
                assert_frames_bit_identical(&first, &static_frame, "sweep t_eff equals static t");
            }
        }
    }

    #[test]
    fn morph_camera_interpolates() {
        let base = Oscillation::new("a", graph("A", 0.0));
        let mut morph_osc = base.clone();
        morph_osc.morph = Some(morph_variant(
            0.5,
            BTreeMap::new(),
            BTreeMap::new(),
            overrides(&[("cam.yaw", 40.0)]),
        ));
        let p = single_osc(morph_osc.clone());
        let mut engine = ProjectEngine::new(&p).expect("the project loads");
        let mid = engine.frame_at(1.0).expect("the frame renders");
        let node = engine.oscs[0]
            .camera_node
            .clone()
            .expect("the variant cam group injected a project node");
        assert_eq!(
            engine.oscs[0].plan.params(&node).expect("camera params")[3],
            20.0,
            "yaw is linearly interpolated at t = 0.5"
        );

        let mut at_one = morph_osc.clone();
        at_one.morph.as_mut().unwrap().t = 1.0;
        let mut one_engine = ProjectEngine::new(&single_osc(at_one)).expect("the project loads");
        let end = one_engine.frame_at(1.0).expect("the frame renders");
        let one_node = one_engine.oscs[0].camera_node.clone().expect("camera node");
        assert_eq!(
            one_engine.oscs[0]
                .plan
                .params(&one_node)
                .expect("camera params")[3],
            40.0,
            "at t = 1 the camera is exactly the target"
        );

        let mut at_zero = morph_osc.clone();
        at_zero.morph.as_mut().unwrap().t = 0.0;
        let start = render_osc(at_zero, 1.0);
        assert!(
            !frames_bit_equal(&mid, &start),
            "t = 0.5 differs from t = 0"
        );
        assert!(!frames_bit_equal(&mid, &end), "t = 0.5 differs from t = 1");
        assert!(!frames_bit_equal(&start, &end), "t = 0 differs from t = 1");
        assert!(
            mean_xy_distance(&mid, &start) > 1e-3,
            "the camera move must change the samples, not just bits"
        );
        assert!(mean_xy_distance(&mid, &end) > 1e-3);

        let mid_again = engine.frame_at(1.0).expect("the frame renders");
        assert_frames_bit_identical(&mid, &mid_again, "the mid frame repeats");
        let mut fresh = ProjectEngine::new(&p).expect("the project loads");
        let fresh_mid = fresh.frame_at(1.0).expect("the frame renders");
        assert_frames_bit_identical(&mid, &fresh_mid, "the mid frame is deterministic");
    }

    #[test]
    fn morph_plan_cache_builds_once_for_a_static_variant() {
        // Static geometry (motion off), constant t: one correspondence for every frame.
        let mut static_osc = Oscillation::new("a", graph("A", 0.0));
        static_osc.morph = Some(morph_variant(
            0.5,
            overrides(&[("xform.tx", 0.4)]),
            BTreeMap::new(),
            BTreeMap::new(),
        ));
        let mut engine = ProjectEngine::new(&single_osc(static_osc)).expect("the project loads");
        let beats = [0.25, 0.75, 1.25, 1.75, 2.25, 2.75];
        let before = engine.morph_plan_builds();
        for &beat in &beats {
            let _ = engine.frame_at(beat).expect("the frame renders");
        }
        let static_builds = engine.morph_plan_builds() - before;
        assert_eq!(
            static_builds,
            1,
            "a static variant at constant t must build ONE plan for {} frames",
            beats.len()
        );
        let _ = engine.frame_at(1.5).expect("the frame renders");
        assert_eq!(
            engine.morph_plan_builds() - before,
            1,
            "a new beat with the same geometry pair must reuse the plan"
        );

        // A swept morph on a moving oscillation changes geometry every frame and so
        // rebuilds the correspondence per frame.
        let mut swept_osc = Oscillation::new("a", graph("A", 0.0));
        swept_osc.motion = MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 2.0,
            amp: 0.10,
            phase: 0.0,
        });
        let mut swept_morph = morph_variant(
            0.0,
            overrides(&[("xform.tx", 0.4)]),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        swept_morph.sweep = Some(OscMorphSweep {
            from: 0.0,
            to: 1.0,
            ease: Ease::Linear,
        });
        swept_osc.morph = Some(swept_morph);
        let mut swept_engine =
            ProjectEngine::new(&single_osc(swept_osc)).expect("the project loads");
        let swept_beats = [0.3, 0.7, 1.1, 1.5, 1.9];
        let before = swept_engine.morph_plan_builds();
        for &beat in &swept_beats {
            let _ = swept_engine.frame_at(beat).expect("the frame renders");
        }
        let swept_builds = swept_engine.morph_plan_builds() - before;
        assert_eq!(
            swept_builds,
            swept_beats.len() as u64,
            "a swept moving morph rebuilds the plan geometry per frame"
        );
        assert_ne!(static_builds, swept_builds);
        // ... but its correspondence is solved once: the topology never changed (issue #42).
        assert_eq!(
            engine.morph_correspondence_solves(),
            1,
            "the static variant solved one correspondence"
        );
        assert_eq!(
            swept_engine.morph_correspondence_solves(),
            1,
            "the swept moving morph keeps ONE correspondence for the whole window"
        );
    }

    #[test]
    fn cross_cue_morph_composes_after_local_morph() {
        let mut a = Oscillation::new("a", graph_warp("A", 0.0));
        a.morph = Some(morph_variant(
            0.5,
            overrides(&[("xform.tx", 0.25)]),
            overrides(&[("warp.amount", 0.4)]),
            BTreeMap::new(),
        ));
        let mut b = Oscillation::new("b", graph_warp("B", 0.3));
        b.morph = Some(morph_variant(
            0.7,
            overrides(&[("xform.tx", -0.2)]),
            overrides(&[("warp.amount", 0.6)]),
            BTreeMap::new(),
        ));
        let mut p = project(vec![cue("a", 4.0, cut()), cue("b", 8.0, morph(4.0))], false);
        p.oscillations = vec![a.clone(), b.clone()];
        let mut engine = ProjectEngine::new(&p).expect("the project loads");
        let at_zero = engine.frame_at(4.0).expect("a = 0 renders");
        let at_one = engine.frame_at(8.0).expect("a = 1 renders");
        let mid = engine.frame_at(6.0).expect("a = 0.5 renders");

        // Outgoing endpoint: its own local-morph frame at out_local = 4.
        let mut out_engine =
            ProjectEngine::new(&single_osc(a)).expect("the outgoing project loads");
        let out_own = out_engine
            .frame_at(4.0)
            .expect("the outgoing frame renders");
        assert_eq!(
            xy_bits(&at_zero),
            xy_bits(&out_own),
            "a = 0 equals the outgoing side's own local-morph frame"
        );

        // Incoming endpoint: its own local-morph frame at in_local = 4.
        let in_project = project_playing(vec![b], "b", 8.0, cut());
        let mut in_engine = ProjectEngine::new(&in_project).expect("the incoming project loads");
        let in_own = in_engine.frame_at(4.0).expect("the incoming frame renders");
        assert_eq!(at_one, in_own, "a = 1 equals the incoming side's own frame");

        assert_ne!(at_zero.xy, at_one.xy, "the two endpoints differ");
        assert_ne!(mid.xy, at_zero.xy, "the middle differs from a = 0");
        assert_ne!(mid.xy, at_one.xy, "the middle differs from a = 1");
    }

    #[test]
    fn morph_split_projection_matches_eval_frame() {
        // A graph with its own `project` node (yaw 30), no local morph and no cross-cue
        // morph: the split pre-camera read + explicit projection + scan must reproduce
        // `plan.eval_frame` bit for bit.
        let osc = Oscillation::new("a", graph_with_camera("A", 30.0));
        let p = single_osc(osc);
        let mut engine = ProjectEngine::new(&p).expect("the project loads");
        let frame = engine.frame_at(1.0).expect("the frame renders");
        let geo = engine.osc_geo(0, 1.0).expect("pre-camera geometry");
        let camera = camera_for(
            engine.oscs[0]
                .camera_base
                .as_ref()
                .expect("the project node has camera params"),
        );
        let projected = owb_geom::project::project(&geo, &camera);
        let params = engine.oscs[0].scan.clone();
        let index = engine.frame_index(0, 1.0);
        let manual = scan_frame(&projected, &params, index, 0);
        assert_frames_bit_identical(&frame, &manual, "project-node graph split equivalence");

        // The same equivalence for an injected `Oscillation.camera` (no graph project node).
        let mut injected = Oscillation::new("a", graph("A", 0.0));
        injected.camera = Some(OscCamera {
            yaw: 30.0,
            ..OscCamera::default()
        });
        let p = single_osc(injected);
        let mut engine = ProjectEngine::new(&p).expect("the project loads");
        let frame = engine.frame_at(1.0).expect("the frame renders");
        let geo = engine.osc_geo(0, 1.0).expect("pre-camera geometry");
        let camera = camera_for(
            engine.oscs[0]
                .camera_base
                .as_ref()
                .expect("the injected camera has params"),
        );
        let projected = owb_geom::project::project(&geo, &camera);
        let params = engine.oscs[0].scan.clone();
        let index = engine.frame_index(0, 1.0);
        let manual = scan_frame(&projected, &params, index, 0);
        assert_frames_bit_identical(&frame, &manual, "injected-camera graph split equivalence");
    }

    // ---- document mixer (`Oscillation.mix`): `frame_at` applies a file mix before the tube --

    /// `ideal-dc` stream rate and the fixed frame budget `N` put frame `k`'s centre at
    /// `beat_of_frame(k)` (frame index `floor(beat * 60/bpm * fs / N)`).
    fn beat_of_frame(k: u64) -> f64 {
        let fs = ScopeProfile::by_name("ideal-dc")
            .expect("ideal-dc exists")
            .fs;
        let beats_per_frame = (N / fs) * (120.0 / 60.0);
        (k as f64 + 0.5) * beats_per_frame
    }

    /// Write a 16-bit PCM stereo WAV at `rate` with `pairs` deterministic sample pairs.
    fn write_stereo_wav(path: &std::path::Path, rate: u32, pairs: usize) {
        let data_len = pairs * 4;
        let mut out = Vec::with_capacity(44 + data_len);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&2u16.to_le_bytes()); // stereo
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 4).to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data_len as u32).to_le_bytes());
        for i in 0..pairs {
            let l = ((i % 101) as f32 / 128.0 - 0.39) * 32767.0;
            let r = (0.4 - (i % 97) as f32 / 128.0) * 32767.0;
            out.extend_from_slice(&(l.round() as i16).to_le_bytes());
            out.extend_from_slice(&(r.round() as i16).to_le_bytes());
        }
        std::fs::write(path, out).expect("write the test bed");
    }

    /// A stereo bed of `pairs` samples at the `ideal-dc` rate in its own temp directory,
    /// removed on drop.
    struct MixBed(std::path::PathBuf);

    impl MixBed {
        fn new(tag: &str, pairs: usize) -> Self {
            let dir =
                std::env::temp_dir().join(format!("owb-engine-mix-{}-{tag}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("temp dir");
            let path = dir.join("bed.wav");
            let fs = ScopeProfile::by_name("ideal-dc")
                .expect("ideal-dc exists")
                .fs;
            write_stereo_wav(&path, fs.round() as u32, pairs);
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }

        fn text(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }

    impl Drop for MixBed {
        fn drop(&mut self) {
            if let Some(dir) = self.0.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    /// The plain fixture oscillation `a` with `mix` attached.
    fn osc_with_mix(mix: OscMix) -> Oscillation {
        let mut osc = osc("a", "A", 0.0);
        osc.mix = Some(mix);
        osc
    }

    fn plain_engine() -> ProjectEngine {
        ProjectEngine::new(&single_osc(osc("a", "A", 0.0))).expect("the plain project compiles")
    }

    #[test]
    fn frame_at_without_mix_or_with_the_default_mix_is_bit_identical() {
        let mut plain = plain_engine();
        let mut defaulted = ProjectEngine::new(&single_osc(osc_with_mix(OscMix::default())))
            .expect("a default mix compiles");

        for k in [0u64, 1, 5] {
            let beat = beat_of_frame(k);
            let a = plain.frame_at(beat).expect("plain frame");
            let b = defaulted.frame_at(beat).expect("default-mix frame");
            assert_frames_bit_identical(&a, &b, &format!("default mix at frame {k}"));
        }
        // No mix block at all is the same engine as the default block.
        let mut none = ProjectEngine::new(&single_osc(osc("a", "A", 0.0))).expect("compiles");
        let beat = beat_of_frame(2);
        let a = none.frame_at(beat).expect("no mix frame");
        let b = defaulted.frame_at(beat).expect("default mix frame");
        assert_frames_bit_identical(&a, &b, "no mix equals the default block");
    }

    #[test]
    fn frame_at_with_a_file_mix_equals_hand_computed_mix_into_for_every_law() {
        let n = N as u32;
        let bed = MixBed::new("file-mix", 4 * n as usize);
        let fs = ScopeProfile::by_name("ideal-dc")
            .expect("ideal-dc exists")
            .fs;
        let loaded = MusicBed::load(bed.path(), fs).expect("load the bed");
        let mut plain = plain_engine();

        for (law, dsp_law) in [
            (MixLaw::Linear, owb_dsp::mix::FaderLaw::Linear),
            (MixLaw::EqualPower, owb_dsp::mix::FaderLaw::EqualPower),
            (MixLaw::Smooth, owb_dsp::mix::FaderLaw::Smooth),
        ] {
            let mix = OscMix {
                source: MixSource::File,
                path: Some(bed.text()),
                device: None,
                law,
                gain_a: -6.0,
                gain_b: 0.0,
                xfade: 0.5,
                mute: false,
            };
            let project = single_osc(osc_with_mix(mix));
            let mut engine = ProjectEngine::new(&project).expect("the mixed project compiles");
            let gains = owb_dsp::mix::rack_gains(-6.0, 0.0, 0.5, dsp_law, true, false);

            for k in [0u64, 1, 3] {
                let beat = beat_of_frame(k);
                let mixed = engine.frame_at(beat).expect("the mixed frame renders");
                let plain_frame = plain.frame_at(beat).expect("the plain frame renders");
                let mut expected = plain_frame.clone();
                let samples = loaded.frame(k, expected.n);
                mix_into(&mut expected.xy, samples, gains);
                assert_frames_bit_identical(
                    &mixed,
                    &expected,
                    &format!("{law:?} frame {k} vs hand-computed mix_into"),
                );
                assert_ne!(
                    mixed.xy, plain_frame.xy,
                    "{law:?} frame {k}: the file bed must change the frame"
                );
            }
        }
    }

    #[test]
    fn frame_at_applies_the_channel_a_gain_and_ignores_the_fader_without_channel_b() {
        // (mix, the frame must differ from the plain one)
        let mixes = [
            (
                OscMix {
                    source: MixSource::None,
                    gain_a: -6.0,
                    gain_b: 6.0,
                    xfade: 0.0,
                    mute: false,
                    ..OscMix::default()
                },
                true,
            ),
            // Channel B absent: the fader has nothing to cross to, so its position is
            // ignored (a = 1) and the frame stays the plain one.
            (
                OscMix {
                    source: MixSource::None,
                    gain_a: 0.0,
                    gain_b: 0.0,
                    xfade: 0.5,
                    mute: false,
                    ..OscMix::default()
                },
                false,
            ),
        ];
        let fader_law = owb_dsp::mix::FaderLaw::Smooth;
        for (mix, changes) in mixes {
            let gains = owb_dsp::mix::rack_gains(
                mix.gain_a as f32,
                mix.gain_b as f32,
                mix.xfade as f32,
                fader_law,
                false,
                false,
            );
            assert_eq!(gains.music, [0.0, 0.0], "channel B absent ignores gain_b");
            let mut engine = ProjectEngine::new(&single_osc(osc_with_mix(mix.clone())))
                .expect("the channel-A mix compiles");
            let mut plain = plain_engine();
            for k in [0u64, 2] {
                let beat = beat_of_frame(k);
                let frame = engine.frame_at(beat).expect("frame renders");
                let plain_frame = plain.frame_at(beat).expect("plain frame renders");
                let mut expected = plain_frame.clone();
                mix_into(&mut expected.xy, &[], gains);
                assert_frames_bit_identical(
                    &frame,
                    &expected,
                    &format!("channel A through {:?} with no channel B", mix),
                );
                if changes {
                    assert_ne!(
                        frame.xy, plain_frame.xy,
                        "{:?}: the channel-A gain / law must change the frame",
                        mix
                    );
                } else {
                    assert_eq!(
                        frame.xy, plain_frame.xy,
                        "{:?}: the fader is ignored with channel B absent",
                        mix
                    );
                }
            }
        }
    }

    #[test]
    fn frame_at_ignores_a_stream_mix_and_notes_it_once() {
        let mix = OscMix {
            source: MixSource::Stream,
            device: Some("alsa:hw:1,0".into()),
            ..OscMix::default()
        };
        let mut engine =
            ProjectEngine::new(&single_osc(osc_with_mix(mix))).expect("the stream mix compiles");
        assert_eq!(engine.mix_notes().len(), 1, "{:?}", engine.mix_notes());
        assert_eq!(
            engine.mix_notes().first().map(String::as_str),
            Some(
                "project: oscillation \"a\" mix source \"stream\" is Rack-only — channel B silent"
            ),
            "one note for the stream source"
        );

        let mut plain = plain_engine();
        for k in [0u64, 2] {
            let beat = beat_of_frame(k);
            let frame = engine.frame_at(beat).expect("stream frame renders");
            let plain_frame = plain.frame_at(beat).expect("plain frame renders");
            assert_frames_bit_identical(&frame, &plain_frame, "stream renders channel A only");
        }
        assert_eq!(
            engine.mix_notes().len(),
            1,
            "noted once per project, not per frame"
        );
    }

    #[test]
    fn frame_at_with_mute_zeroes_the_frame_and_keeps_the_note() {
        let bed = MixBed::new("mute", N as usize * 2);
        let mut plain = plain_engine();
        let beat = beat_of_frame(1);
        let plain_frame = plain.frame_at(beat).expect("plain frame renders");
        assert!(
            plain_frame.xy.iter().any(|&v| v != 0.0),
            "the generator frame still evaluates"
        );

        for source in [MixSource::File, MixSource::None] {
            let mix = OscMix {
                source,
                path: if source == MixSource::File {
                    Some(bed.text())
                } else {
                    None
                },
                device: None,
                law: MixLaw::Smooth,
                gain_a: 0.0,
                gain_b: 6.0,
                xfade: 0.5,
                mute: true,
            };
            let mut engine = ProjectEngine::new(&single_osc(osc_with_mix(mix)))
                .expect("the muted project compiles");
            let muted = engine.frame_at(beat).expect("the muted frame renders");
            assert_eq!(muted.index, plain_frame.index);
            assert_eq!(muted.n, plain_frame.n);
            assert!(
                muted.xy.iter().all(|&v| v.to_bits() == 0),
                "{source:?}: mute must be bit-exact silence: {:?}",
                muted
                    .xy
                    .iter()
                    .filter(|&&v| v != 0.0)
                    .take(3)
                    .collect::<Vec<_>>()
            );
            assert!(
                engine
                    .mix_notes()
                    .iter()
                    .any(|note| note == "note: oscillation \"a\" mix mute on — output silent"),
                "the mute note: {:?}",
                engine.mix_notes()
            );
        }
    }

    #[test]
    fn frame_at_applies_the_incoming_mix_through_blend_and_morph_transitions() {
        // Two cues: `a` (4 beats), then `b` with a 2-beat transition; `b` is muted, so a
        // frame through its mixer is exact zeros whatever the bed path says.
        let beat = 5.0; // one beat into `b` => amount 0.5
        for transition in [blend(2.0), morph(2.0)] {
            let kind = transition.kind;
            let mut p = project(vec![cue("a", 4.0, cut()), cue("b", 4.0, transition)], false);
            p.oscillations[1].mix = Some(OscMix {
                source: MixSource::File,
                path: Some("/nonexistent/owb-engine-mix-bed.wav".into()),
                mute: true,
                ..OscMix::default()
            });
            let mut engine = ProjectEngine::new(&p).expect("the transition project compiles");
            let frame = engine.frame_at(beat).expect("the transition frame renders");
            if kind == TransitionKind::Morph {
                assert!(
                    frame.xy.iter().all(|&v| v.to_bits() == 0),
                    "the morph frame is the incoming side's scan through its muted mixer"
                );
            } else {
                let mut plain_a =
                    ProjectEngine::new(&single_osc(osc("a", "A", 0.0))).expect("a compiles");
                let a_frame = plain_a
                    .frame_at(beat)
                    .expect("the outgoing side's wrapped local beat");
                let mut b_project = project(vec![cue("b", 8.0, cut())], false);
                b_project.oscillations = vec![osc("b", "B", 0.3)];
                let mut plain_b = ProjectEngine::new(&b_project).expect("b compiles");
                let b_frame = plain_b
                    .frame_at(1.0)
                    .expect("the incoming side's local beat");
                let mut zeros = b_frame.clone();
                for v in &mut zeros.xy {
                    *v = 0.0;
                }
                let expected = blend_frames(&a_frame, &zeros, 0.5).expect("the blend builds");
                assert_frames_bit_identical(&frame, &expected, "blend of plain a and muted b");
            }
        }
    }

    #[test]
    fn frame_at_with_a_missing_bed_errors_naming_the_oscillation() {
        let mix = OscMix {
            source: MixSource::File,
            path: Some("/nonexistent/owb-engine-mix-bed.wav".into()),
            ..OscMix::default()
        };
        let mut engine = ProjectEngine::new(&single_osc(osc_with_mix(mix)))
            .expect("the project compiles (the bed is checked at load by prepare_project)");
        let err = engine
            .frame_at(beat_of_frame(0))
            .expect_err("a missing bed must fail the frame");
        assert!(err.contains("oscillation \"a\""), "{err}");
        assert!(err.contains("owb-engine-mix-bed.wav"), "{err}");
        assert!(err.contains("cannot read"), "{err}");
    }

    #[test]
    fn engine_new_rejects_an_invalid_mix_block() {
        let mix = OscMix {
            source: MixSource::File,
            path: Some("bed.wav".into()),
            gain_a: 99.0,
            ..OscMix::default()
        };
        let err = ProjectEngine::new(&single_osc(osc_with_mix(mix)))
            .expect_err("an out-of-range gain must fail validation");
        assert!(err.contains("mix.gain_a"), "{err}");
        assert!(err.contains("oscillation \"a\""), "{err}");
    }

    // ---- cue scene overrides reach the frame (docs/project.md §3 step 6) ----

    fn scene_with(name: &str, oscillation: Option<&str>) -> crate::Scene {
        let mut scene = crate::Scene::new(name);
        scene.oscillation = oscillation.map(str::to_string);
        scene
    }

    /// A cue without a scene, and a cue whose scene overrides nothing the frame reads
    /// (empty `params`/`motion`, or only screen-class ids like `look.*`), render the same
    /// frame bits as the project with no scene at all.
    #[test]
    fn cue_without_scene_or_with_an_empty_scene_is_byte_identical() {
        let cues = vec![
            cue("a", 4.0, cut()),
            cue("b", 6.0, blend(2.0)),
            cue("a", 4.0, morph(2.0)),
        ];
        let plain = project(cues, true);
        let mut scened = plain.clone();
        let mut looky = scene_with("looky", Some("a"));
        looky.params.insert("look.exposure".into(), 4.0);
        looky.look = Some(crate::OscLook {
            exposure: 2.0,
            ..crate::OscLook::default()
        });
        scened.scenes = vec![scene_with("empty", Some("a")), looky];
        scened.cues[1].scene = Some("empty".into());
        scened.cues[2].scene = Some("looky".into());
        assert!(scened.validate().is_ok(), "{:?}", scened.validate());

        let mut a = ProjectEngine::new(&plain).expect("plain loads");
        let mut b = ProjectEngine::new(&scened).expect("scened loads");
        // Every cue, both transition windows and a loop wrap.
        for beat in [0.0, 1.5, 4.0, 4.5, 5.0, 6.5, 9.0, 10.5, 11.0, 13.5, 15.5] {
            let fa = a.frame_at(beat).expect("plain frame");
            let fb = b.frame_at(beat).expect("scened frame");
            assert_frames_bit_identical(&fa, &fb, &format!("inert scene at beat {beat}"));
        }
        // The inert scenes compile no variant: every cue reuses a base oscillation.
        for cue_index in 0..3 {
            assert!(
                b.cue_osc[cue_index] < b.project.oscillations.len(),
                "cue {cue_index} must reuse a base-compiled oscillation"
            );
        }
    }

    /// A scene `params` graph id (`fit.margin`) reaches the frame as if the oscillation's
    /// node held that value, and a cue scene variant does not leak into neighbouring cues
    /// that share the same oscillation.
    #[test]
    fn cue_scene_param_changes_the_frame_and_matches_the_graph_write() {
        let cues = vec![
            cue("a", 4.0, cut()),
            cue("a", 4.0, cut()),
            cue("a", 4.0, cut()),
        ];
        let plain = project(cues, false);
        let mut scened = plain.clone();
        let mut wide = scene_with("wide", Some("a"));
        wide.params.insert("fit.margin".into(), 0.35);
        scened.scenes = vec![wide];
        scened.cues[1].scene = Some("wide".into());
        assert!(scened.validate().is_ok(), "{:?}", scened.validate());

        // Reference: the same value written into oscillation `a`'s own `fit` margin.
        let mut reference = plain.clone();
        let fit_index = reference.oscillations[0]
            .graph
            .node_index("fit")
            .expect("the fixture has a fit node");
        reference.oscillations[0].graph.nodes[fit_index].params[0] = 0.35;

        let mut base = ProjectEngine::new(&plain).expect("plain loads");
        let mut engine = ProjectEngine::new(&scened).expect("scened loads");
        let mut ref_engine = ProjectEngine::new(&reference).expect("reference loads");

        // Cue 1 (beats 4..8) renders the scene's graph value bit-for-bit...
        for beat in [4.0, 5.0, 7.5] {
            let got = engine.frame_at(beat).expect("scene frame");
            let want = ref_engine.frame_at(beat).expect("reference frame");
            assert_frames_bit_identical(&got, &want, &format!("scene fit.margin at beat {beat}"));
            let plain_frame = base.frame_at(beat).expect("plain frame");
            assert_ne!(
                got.xy, plain_frame.xy,
                "beat {beat}: the scene's fit.margin must reach the frame"
            );
        }
        // ...and cues 0 and 2 stay byte-identical to the no-scene project, before and
        // after the scene cue has rendered.
        for beat in [0.0, 1.5, 8.0, 9.5] {
            let got = engine.frame_at(beat).expect("neighbour frame");
            let want = base.frame_at(beat).expect("plain frame");
            assert_frames_bit_identical(&got, &want, &format!("no-scene cue at beat {beat}"));
        }
        assert!(engine.cue_osc[1] >= 2, "cue 1 compiled a scene variant");
        assert_eq!(engine.cue_osc[0], 0);
        assert_eq!(engine.cue_osc[2], 0);
    }

    /// `Scene.motion` replaces the oscillation's motion for that cue, matching an
    /// oscillation whose own `motion` holds the override bit-for-bit.
    #[test]
    fn cue_scene_motion_override_changes_motion_and_matches_the_oscillation_motion() {
        let plain = project(vec![cue("a", 8.0, cut())], false);
        let sway = MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 2.0,
            amp: 0.20,
            phase: 0.0,
        });
        let mut scened = plain.clone();
        let mut scene = scene_with("sway", Some("a"));
        scene.motion = Some(sway.clone());
        scened.scenes = vec![scene];
        scened.cues[0].scene = Some("sway".into());
        assert!(scened.validate().is_ok(), "{:?}", scened.validate());

        let mut reference = plain.clone();
        reference.oscillations[0].motion = sway;

        let mut base = ProjectEngine::new(&plain).expect("plain loads");
        let mut engine = ProjectEngine::new(&scened).expect("scened loads");
        let mut ref_engine = ProjectEngine::new(&reference).expect("reference loads");
        for beat in [0.0, 0.25, 0.5, 1.0, 2.5] {
            let got = engine.frame_at(beat).expect("scene frame");
            let want = ref_engine.frame_at(beat).expect("reference frame");
            assert_frames_bit_identical(&got, &want, &format!("scene motion at beat {beat}"));
            let still = base.frame_at(beat).expect("plain frame");
            assert_ne!(
                got.xy, still.xy,
                "beat {beat}: the scene's motion must reach the frame"
            );
        }
        // A scene whose motion equals the oscillation's own compiles no variant.
        let mut same = plain.clone();
        let mut same_scene = scene_with("same", Some("a"));
        same_scene.motion = Some(crate::motion::MotionSpec::default());
        same.scenes = vec![same_scene];
        same.cues[0].scene = Some("same".into());
        let same_engine = ProjectEngine::new(&same).expect("same loads");
        assert_eq!(
            same_engine.cue_osc[0], 0,
            "an equal-motion scene reuses the base oscillation"
        );
    }

    /// `motion.*` entries in a scene's `params` route into the cue's motion spec (not a
    /// graph node): `motion.preset` starts a preset bundle, the three numbers refine it,
    /// and `motion.loop` is accepted scene data with no frame effect.
    #[test]
    fn cue_scene_motion_params_route_into_the_motion_spec() {
        let plain = project(vec![cue("a", 8.0, cut())], false);
        let mut scened = plain.clone();
        let mut scene = scene_with("signal", Some("a"));
        scene.params.insert("motion.preset".into(), 1.0); // sway
        scene.params.insert("motion.amp".into(), 0.5);
        scene.params.insert("motion.period_beats".into(), 4.0);
        scene.params.insert("motion.phase".into(), 0.25);
        scene.params.insert("motion.loop".into(), 90.0);
        scened.scenes = vec![scene];
        scened.cues[0].scene = Some("signal".into());
        assert!(scened.validate().is_ok(), "{:?}", scened.validate());

        // The preset bundle started by `motion.preset` plus the three numbers equals the
        // same sway as the oscillation's own motion.
        let mut reference = plain.clone();
        reference.oscillations[0].motion = MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 4.0,
            amp: 0.5,
            phase: 0.25,
        });
        let mut base = ProjectEngine::new(&plain).expect("plain loads");
        let mut engine = ProjectEngine::new(&scened).expect("scened loads");
        let mut ref_engine = ProjectEngine::new(&reference).expect("reference loads");
        for beat in [0.0, 0.5, 1.0, 3.0] {
            let got = engine.frame_at(beat).expect("scene frame");
            let want = ref_engine.frame_at(beat).expect("reference frame");
            assert_frames_bit_identical(&got, &want, &format!("motion params at beat {beat}"));
            assert_ne!(
                got.xy,
                base.frame_at(beat).expect("plain frame").xy,
                "beat {beat}: motion.* scene params must move the frame"
            );
        }

        // `motion.loop` is inert: removing it is byte-identical.
        let mut without_loop = scened.clone();
        without_loop.scenes[0].params.remove("motion.loop");
        let mut a = ProjectEngine::new(&scened).expect("loads");
        let mut b = ProjectEngine::new(&without_loop).expect("loads");
        for beat in [0.0, 0.5, 1.0] {
            assert_frames_bit_identical(
                &a.frame_at(beat).expect("with loop"),
                &b.frame_at(beat).expect("without loop"),
                "motion.loop is inert",
            );
        }

        // A preset the `OscMotion` record cannot spell (`spin_x`) also reaches the frame.
        let mut spun = plain.clone();
        let mut spin_scene = scene_with("spin", Some("a"));
        spin_scene.params.insert("motion.preset".into(), 2.0); // spin_x
        spun.scenes = vec![spin_scene];
        spun.cues[0].scene = Some("spin".into());
        let mut spun_engine = ProjectEngine::new(&spun).expect("spin loads");
        let mut base = ProjectEngine::new(&plain).expect("plain loads");
        assert_ne!(
            spun_engine.frame_at(0.5).expect("spin frame").xy,
            base.frame_at(0.5).expect("plain frame").xy,
            "the spin_x preset bundle reaches the frame"
        );
    }

    /// During a transition each side's scene overrides apply at that side's own local beat:
    /// the scened project is bit-identical to one with the overrides baked into the two
    /// oscillations, for both blend and morph windows.
    #[test]
    fn cue_scene_overrides_apply_to_each_side_of_a_transition_at_its_own_beat() {
        for transition in [blend(2.0), morph(2.0)] {
            let kind = transition.kind;
            let plain = project(vec![cue("a", 4.0, cut()), cue("b", 4.0, transition)], false);
            let sway = MotionSpec::from_legacy(OscMotion {
                mode: MotionMode::Sway,
                period_beats: 2.0,
                amp: 0.30,
                phase: 0.0,
            });
            let mut scened = plain.clone();
            let mut warm = scene_with("warm", Some("a"));
            warm.motion = Some(sway.clone());
            let mut wide = scene_with("wide", Some("b"));
            wide.params.insert("fit.margin".into(), 0.42);
            scened.scenes = vec![warm, wide];
            scened.cues[0].scene = Some("warm".into());
            scened.cues[1].scene = Some("wide".into());
            assert!(
                scened.validate().is_ok(),
                "{kind:?}: {:?}",
                scened.validate()
            );

            // Baked reference: the overrides written into the two oscillations instead.
            let mut baked = plain.clone();
            baked.oscillations[0].motion = sway;
            let fit_index = baked.oscillations[1]
                .graph
                .node_index("fit")
                .expect("the fixture has a fit node");
            baked.oscillations[1].graph.nodes[fit_index].params[0] = 0.42;
            baked.scenes.clear();
            for cue in &mut baked.cues {
                cue.scene = None;
            }

            let mut engine = ProjectEngine::new(&scened).expect("scened loads");
            let mut ref_engine = ProjectEngine::new(&baked).expect("baked loads");
            for beat in [3.5, 4.0, 4.5, 5.0, 5.5, 5.999, 6.0, 7.5] {
                let got = engine.frame_at(beat).expect("scened frame");
                let want = ref_engine.frame_at(beat).expect("baked frame");
                assert_frames_bit_identical(
                    &got,
                    &want,
                    &format!("{kind:?} scene overrides at beat {beat}"),
                );
            }
            assert!(
                engine.cue_osc[0] >= 2 && engine.cue_osc[1] >= 2,
                "{kind:?}: both cues compiled scene variants"
            );
            assert_eq!(ref_engine.cue_osc[0], 0);
            assert_eq!(ref_engine.cue_osc[1], 1);
        }
    }

    /// A cue that names only a scene borrows the scene's oscillation: the engine compiles
    /// and renders it with the scene's overrides, bit-identical to the baked oscillation.
    #[test]
    fn cue_naming_only_a_scene_renders_through_its_scene() {
        let plain = project(vec![cue("a", 4.0, cut())], false);
        let mut scened = plain.clone();
        let mut only = scene_with("only", Some("b"));
        only.params.insert("fit.margin".into(), 0.3);
        scened.scenes = vec![only];
        scened.cues[0] = Cue::new("", 4.0, cut()).with_scene("only");
        assert!(scened.validate().is_ok(), "{:?}", scened.validate());

        // Reference: cue `b` with the scene's fit margin baked into oscillation `b`.
        let mut reference = plain.clone();
        reference.cues[0].oscillation = "b".into();
        let fit_index = reference.oscillations[1]
            .graph
            .node_index("fit")
            .expect("the fixture has a fit node");
        reference.oscillations[1].graph.nodes[fit_index].params[0] = 0.3;

        let mut engine = ProjectEngine::new(&scened).expect("scened loads");
        let mut ref_engine = ProjectEngine::new(&reference).expect("reference loads");
        for beat in [0.0, 1.0, 3.5] {
            let got = engine.frame_at(beat).expect("scene-supplied frame");
            let want = ref_engine.frame_at(beat).expect("reference frame");
            assert_frames_bit_identical(
                &got,
                &want,
                &format!("scene-supplied oscillation at beat {beat}"),
            );
        }
        assert!(
            engine.cue_osc[0] >= 2,
            "the scene override compiled a variant of oscillation `b`"
        );
    }

    /// `set_transport` is the preview editor's unsaved bpm / loop override: it moves the
    /// engine's transport without touching the cue list, and refuses a bad bpm.
    #[test]
    fn set_transport_sets_bpm_and_looping_and_rejects_a_bad_bpm() {
        let mut engine = plain_engine();
        engine.set_transport(90.0, true).expect("a valid bpm");
        assert_eq!(engine.project.bpm, 90.0);
        assert!(engine.project.looping);
        engine.set_transport(140.0, false).expect("a valid bpm");
        assert_eq!(engine.project.bpm, 140.0);
        assert!(!engine.project.looping);
        assert!(engine.set_transport(0.0, true).is_err());
        assert!(engine.set_transport(f64::NAN, true).is_err());
        assert!(engine.set_transport(f64::INFINITY, true).is_err());
        assert_eq!(
            engine.project.bpm, 140.0,
            "a refused override changes nothing"
        );
        assert!(!engine.project.looping);
    }
    // ---- recorded control track (issue #24) -------------------------------------------

    /// `project(cues, looping)` with `a`'s transform at `tx` and a one-project take.
    fn automated(moves: Vec<crate::project::AutoMove>) -> Project {
        let mut p = project(vec![cue("a", 8.0, cut())], false);
        p.automation = moves;
        p.validate().expect("a recorded take is valid");
        p
    }

    #[test]
    fn a_recorded_move_reaches_the_frame_like_a_graph_value() {
        // `xform.tx` recorded as 0.4 at the top of the show == the same graph compiled with
        // tx 0.4, bit for bit — the automation rides the node the registry maps it to.
        let plain = project(vec![cue("a", 8.0, cut())], false);
        let mut moved = plain.clone();
        moved.oscillations[0] = osc("a", "A", 0.4);
        let mut moved_engine = ProjectEngine::new(&moved).expect("compiles");

        let mut auto_engine = ProjectEngine::new(&automated(vec![crate::project::AutoMove::new(
            0, "xform.tx", 0.4,
        )]))
        .expect("compiles");

        for beat in [0.0, 0.25, 1.0, 3.5] {
            let want = moved_engine.frame_at(beat).expect("moved frame");
            let got = auto_engine.frame_at(beat).expect("automated frame");
            assert_frames_bit_identical(
                &got,
                &want,
                &format!("xform.tx automation at beat {beat}"),
            );
        }
    }

    #[test]
    fn a_recorded_move_lands_on_its_sample_and_holds_until_the_next() {
        // 96 kHz grid, 120 bpm: beat 1.0 is sample 48 000.
        let mut engine = ProjectEngine::new(&automated(vec![
            crate::project::AutoMove::new(0, "xform.tx", 0.4),
            crate::project::AutoMove::new(48_000, "xform.tx", -0.4),
        ]))
        .expect("compiles");
        let mut first = ProjectEngine::new(&{
            let mut p = automated(Vec::new());
            p.oscillations[0] = osc("a", "A", 0.4);
            p
        })
        .expect("compiles");
        let mut second = ProjectEngine::new(&{
            let mut p = automated(Vec::new());
            p.oscillations[0] = osc("a", "A", -0.4);
            p
        })
        .expect("compiles");

        // Before the second move the take holds the first value...
        for beat in [0.0, 0.5, 0.9] {
            let got = engine.frame_at(beat).expect("frame");
            let want = first.frame_at(beat).expect("frame");
            assert_frames_bit_identical(&got, &want, &format!("hold at beat {beat}"));
        }
        // ...and from its own sample on, the second one.
        for beat in [1.0, 1.5, 3.0] {
            let got = engine.frame_at(beat).expect("frame");
            let want = second.frame_at(beat).expect("frame");
            assert_frames_bit_identical(&got, &want, &format!("second move at beat {beat}"));
        }
    }

    #[test]
    fn a_move_the_graph_has_no_node_for_touches_no_frame() {
        // `look.exposure` is a registry id with no graph slot: a take may hold it, and the
        // frame is still exactly the plain one.
        let mut plain_engine =
            ProjectEngine::new(&project(vec![cue("a", 8.0, cut())], false)).expect("compiles");
        let mut auto_engine = ProjectEngine::new(&automated(vec![crate::project::AutoMove::new(
            0,
            "look.exposure",
            3.0,
        )]))
        .expect("compiles");
        for beat in [0.0, 1.25, 4.0] {
            let want = plain_engine.frame_at(beat).expect("plain frame");
            let got = auto_engine.frame_at(beat).expect("automated frame");
            assert_frames_bit_identical(&got, &want, &format!("inert id at beat {beat}"));
        }
    }

    #[test]
    fn param_overrides_write_the_plan_and_release_restores_the_authored_value() {
        let mut engine =
            ProjectEngine::new(&project(vec![Cue::new("a", 8.0, Transition::cut())], false))
                .expect("the project compiles");
        let base = engine.frame_at(0.0).expect("the base frame renders");

        let mut overrides = BTreeMap::new();
        overrides.insert("xform.tx".to_string(), 0.45);
        engine
            .apply_param_overrides(&overrides)
            .expect("the override writes");
        assert_eq!(engine.param_override_ids(), 1);
        let driven = engine.frame_at(0.0).expect("the overridden frame renders");
        assert_ne!(base.xy, driven.xy, "xform.tx shifts the scanned signal");

        // The same map again is a no-op: the plan cache is not invalidated per frame.
        engine
            .apply_param_overrides(&overrides)
            .expect("a steady override is accepted");
        assert_eq!(engine.frame_at(0.0).expect("steady").xy, driven.xy);

        // Releasing the id restores the authored slot: the base frame, sample for sample.
        engine
            .apply_param_overrides(&BTreeMap::new())
            .expect("the release restores");
        assert_eq!(engine.param_override_ids(), 0);
        let released = engine.frame_at(0.0).expect("the released frame renders");
        assert_eq!(base.xy, released.xy, "release restores the authored value");

        // An id with no graph slot is accepted and changes nothing.
        let mut no_home = BTreeMap::new();
        no_home.insert("look.exposure".to_string(), 2.0);
        engine
            .apply_param_overrides(&no_home)
            .expect("an id with no graph slot is ignored");
        assert_eq!(
            engine.frame_at(0.0).expect("the no-home frame renders").xy,
            base.xy
        );
    }
}
