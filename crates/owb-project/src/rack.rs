//! rack.rs — the Rack's single-oscillation graph from registry values.
//!
//! [`rack_graph`] builds the one graph the Rack previews and the instrument plays: the
//! single-oscillation signal stack of `docs/live-design.md` §4.2 assembled from the
//! registry values (`owb-params` ids, the app's `get_params` map) at one frame's beat.
//!
//! # Chain
//!
//! ```text
//! source → reflect → fit → xform → warp → project → scan
//! ```
//!
//! One port-0 edge per hop; node ids `source`, `reflect`, `fit`, `xform`, `warp`,
//! `project`, `scan`. `source` is a `text` node carrying the string (a text source also
//! carries its `height`), or the import kind named by [`RackSource::File`] carrying the
//! file path. `reflect` (`y → -y`) is always present: every importer in `owb-import`
//! (text and the `import-*` kinds alike) hands **y-up** geometry, while the frame is
//! screen-space **y-down** (`owb_sim` maps `+y` to the lower image rows), so the reflect
//! is the one bridge that makes text, PNG/SVG/DXF/G-code/mesh sources render upright
//! (the same reflection `owb render` applies with `to_screen`). Without it a file source
//! renders vertically mirrored. `xform` is a `transform` node — the id **must** stay `xform`: the
//! `xform.*` registry ids resolve through [`crate::targets`] by the engine's transform
//! rule (node id `xform` first, else the last `transform` node), and the GUI engine's
//! legacy animation looks the transform node up by that id. `warp` is the kind
//! `warp-` + `WARP_KINDS[idx]` for `warp.kind` (bend / twist / taper / spherize — there
//! is no "none" kind: `warp.amount = 0` is the identity), `project` is the camera node
//! and `scan` the frame sink.
//!
//! # Identity contract
//!
//! With every registry id at its default the graph is the old 2D path: `fit` → identity
//! `transform` (its twelve defaults are the exact identity) → `warp-bend` at amount 0
//! (which returns the geometry untouched) → the identity camera (`ortho`, `ortho_h = 1`)
//! → `scan`. No parameter is invented: every node starts at its module defaults and the
//! registry values fill the slots through [`crate::targets::write`]. Ids with no target
//! in this graph — `look.*`, `motion.*`, `inst.*`, `morph.*`, hatch/resample/select ids,
//! `warp.axis` on a `warp-spherize` node and unknown ids — are ignored rather than
//! failing the build.
//!
//! # No morph node
//!
//! The Rack is a single oscillation: there is no `morph` node and no second shape, so
//! `morph.*` ids are ignored here (`morph.t` / `morph.mode` would need a `morph` node
//! this graph does not carry).
//!
//! # Patching a bound graph
//!
//! [`patch_rack_graph`] is the write-back of the SEQ ↔ Rack binding: the Rack edits an
//! oscillation whose graph may hold nodes its chain never builds (`hatch`, `resample`,
//! `select-group`, `morph`), and a full rebuild would drop them. It rewrites what the Rack
//! controls and leaves everything else alone — the source node ([`source_node_index`])
//! takes the request's source kind and text, the first warp node's kind follows
//! `warp.kind`, and every registry id with a target in the graph is written through
//! [`crate::targets::write`] (a slot that already reads back the value is not touched).
//! [`graph_values`] is the read direction: the registry values a graph carries, the
//! inverse of the registry pass of [`rack_graph`].
//!
//! # Motion and the beat
//!
//! Motion (`docs/live-design.md` §4.2.1) is the preset bundle (`motion.preset`, one of
//! `MOTION_PRESETS`) expanded into tracks by [`crate::motion::preset_tracks`] with
//! `motion.amp` / `motion.period_beats` / `motion.phase`, evaluated at the frame's beat:
//!
//! ```text
//! n = scan.samples (resolved through its registry spec) when >= 1, else `samples`
//! beats_per_frame = (n / fs) * (bpm / 60)
//! beat = frame * beats_per_frame
//! ```
//!
//! `n` mirrors the scan module's own budget rule (`n >= 1` → that rounded sample count,
//! otherwise the `FrameCtx` budget fallback `req.samples`). Each evaluated track
//! `(id, value, mode)` is applied on top of the target's base value (`Add`: base +
//! value, `Set`: value) and written through [`crate::targets::write`], with the same
//! "ignore ids without a target" rule as the registry pass. `motion.preset = off`
//! (index 0) expands to no tracks, so the frame is the static graph bit for bit;
//! `custom` (index 13) evaluates [`RackRequest::motion_tracks`] — the oscillation's own
//! tracks, which the GUI's Motion Tracks sheet edits and the document stores.
//!
//! # Errors
//!
//! Only the request's own shape can fail: an empty/whitespace-only `text`, an empty file
//! `path` or `node_kind`, a non-finite `height`, and a non-finite or non-positive `fs` /
//! `bpm`. Every registry value is total: it clamps through the registry spec (a
//! non-finite value resolves to the spec default), exactly like the rest of the engine.

use std::collections::BTreeMap;

use owb_dsp::mix::{FaderLaw, MixGains};
use owb_graph::{Graph, Node, Registry};
use owb_params::table::{registry, MIX_LAWS, MOTION_PRESETS, WARP_KINDS};
use serde::{Deserialize, Serialize};

use crate::motion::{eval_tracks, preset_tracks, MotionPreset, MotionTrack, TrackMode};
use crate::osc::MixSource;
use crate::targets;

/// Where the Rack's single shape comes from (the app's source tab).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RackSource {
    /// Hershey single-stroke text (`text` node), drawn at `height`.
    #[serde(rename_all = "camelCase")]
    Text { text: String, height: f64 },
    /// A file importer node (`node_kind` e.g. `"import-svg"`; `path` = the file).
    #[serde(rename_all = "camelCase")]
    File { node_kind: String, path: String },
}

/// The Rack request's optional channel-B mixer block (`docs/rack-mixer.md` §7).
///
/// Absent on [`RackRequest`] = source `none` with `mute = false`, so old payloads are
/// unchanged. The four registry ids (`mix.gain_a`, `mix.gain_b`, `mix.xfade`, `mix.law`)
/// travel in [`RackRequest::values`] like every other Rack fader.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RackMix {
    /// Channel B source; absent = `none`.
    #[serde(default)]
    pub source: MixSource,
    /// `source = file`: the stereo WAV bed path (the CLI resolves it against its CWD).
    #[serde(default)]
    pub path: Option<String>,
    /// `source = stream`: host-local cpal device id; absent = the default input.
    #[serde(default)]
    pub device: Option<String>,
    /// Monitor mute; `true` makes the output silence.
    #[serde(default)]
    pub mute: bool,
}

/// One Rack render request: the source, every registry id with its current value, and
/// the frame to evaluate motion at.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RackRequest {
    pub source: RackSource,
    /// Every registry id with its current value (the app's `get_params` map).
    pub values: BTreeMap<String, f64>,
    /// Frame index the graph is built for (motion evaluates at the frame's beat).
    pub frame: u64,
    #[serde(default = "default_samples")]
    pub samples: u32,
    #[serde(default = "default_fs")]
    pub fs: f64,
    #[serde(default = "default_bpm")]
    pub bpm: f64,
    /// Optional channel-B mixer block; absent = none with `mute = false`.
    #[serde(default)]
    pub mix: Option<RackMix>,
    /// Audio-tap modulators of the Rack document (`Oscillation::tap_modulators`,
    /// `docs/live.md` §tap): registry ids driven by the live channel-B music input
    /// (pre-mix, one tap frame per video frame). The Rack play thread latches them once per
    /// tap frame over its registry values (`Layer::Track`, under the CC automation layer);
    /// the graph builder ignores them, [`rack_graph`] only validates them. Absent or empty
    /// writes no key, so old payloads are unchanged (`deny_unknown_fields` still rejects a
    /// stray key).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tap_modulators: Vec<crate::tap_mod::TapModulator>,
    /// The `custom` preset's own tracks ([`MotionTrack`], `docs/live-design.md` §4.2.1).
    ///
    /// Absent = no custom motion: the Rack has no track list of its own, so the request
    /// carries the oscillation's tracks. Read only when `motion.preset` resolves to
    /// `custom`; every other preset expands its own bundle and ignores this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion_tracks: Option<Vec<MotionTrack>>,
}

fn default_samples() -> u32 {
    1600
}

fn default_fs() -> f64 {
    96_000.0
}

fn default_bpm() -> f64 {
    120.0
}

/// Build the Rack's oscillation graph at `req.frame` (see the module docs for the chain
/// and the rules). Node ids: `source`, `reflect`, `fit`, `xform`, `warp`,
/// `project`, `scan` — `xform` MUST be the transform node id (the GUI engine's legacy
/// animation looks it up by id).
pub fn rack_graph(req: &RackRequest) -> Result<Graph, String> {
    // Rule 4: only the request's own shape is an error.
    check_source(&req.source)?;
    crate::tap_mod::validate_tap_modulators(&registry(), &req.tap_modulators)
        .map_err(|err| format!("rack: {err}"))?;
    if !req.fs.is_finite() || req.fs <= 0.0 {
        return Err(format!(
            "rack: sample rate fs must be finite and > 0, got {}",
            req.fs
        ));
    }
    if !req.bpm.is_finite() || req.bpm <= 0.0 {
        return Err(format!(
            "rack: tempo bpm must be finite and > 0, got {}",
            req.bpm
        ));
    }

    // Rule 1: the chain, every node at its module defaults.
    let mut graph = Graph::new();
    let source_node = match &req.source {
        RackSource::Text { text, .. } => Node::new("source", "text").with_text(text.clone()),
        RackSource::File { node_kind, path } => {
            Node::new("source", node_kind.clone()).with_text(path.clone())
        }
    };
    let mut prev = graph.add_node(source_node);
    // Always reflect: every owb-import source is y-up, the frame is screen y-down.
    let reflect = graph.add_node(Node::new("reflect", "reflect"));
    graph.connect((prev, 0), (reflect, 0));
    prev = reflect;
    let fit = graph.add_node(Node::new("fit", "fit"));
    graph.connect((prev, 0), (fit, 0));
    let xform = graph.add_node(Node::new("xform", "transform"));
    graph.connect((fit, 0), (xform, 0));

    let warp_idx = discrete_index(&req.values, "warp.kind", WARP_KINDS.len() - 1);
    let warp = graph.add_node(Node::new("warp", format!("warp-{}", WARP_KINDS[warp_idx])));
    graph.connect((xform, 0), (warp, 0));
    let project = graph.add_node(Node::new("project", "project"));
    graph.connect((warp, 0), (project, 0));
    let scan = graph.add_node(Node::new("scan", "scan"));
    graph.connect((project, 0), (scan, 0));

    // The text source's own height, before the registry pass (a `source.height` entry in
    // `values` is the live value and overwrites it below).
    if let RackSource::Text { height, .. } = &req.source {
        let _ = targets::write(&mut graph, "source.height", *height);
    }

    // Rule 2: every registry value is written where it has a target; ids without one
    // (look.*, motion.*, inst.*, morph.*, hatch/resample/select, unknown) are ignored.
    for (id, value) in &req.values {
        let _ = targets::write(&mut graph, id, *value);
    }

    // Rule 3: motion at the frame's beat.
    let n = frame_samples(req);
    let beats_per_frame = (f64::from(n) / req.fs) * (req.bpm / 60.0);
    let beat = req.frame as f64 * beats_per_frame;

    let preset_idx = discrete_index(&req.values, "motion.preset", MOTION_PRESETS.len() - 1);
    let preset = preset_for(MOTION_PRESETS[preset_idx]);
    let amp = registry_value(&req.values, "motion.amp");
    let period = registry_value(&req.values, "motion.period_beats");
    let phase = registry_value(&req.values, "motion.phase");
    let tracks = match preset {
        MotionPreset::Custom => req.motion_tracks.clone().unwrap_or_default(),
        _ => preset_tracks(preset, amp, period, phase),
    };
    for (id, value, mode) in eval_tracks(&tracks, beat) {
        let base = registry_value(&req.values, &id);
        let eff = match mode {
            TrackMode::Add => base + value,
            TrackMode::Set => value,
        };
        let _ = targets::write(&mut graph, &id, eff);
    }

    Ok(graph)
}

/// The request's source must name something to draw: a non-empty glyph string with a
/// finite height, or a non-empty file path and import kind. Shared by [`rack_graph`] and
/// [`patch_rack_graph`].
fn check_source(source: &RackSource) -> Result<(), String> {
    match source {
        RackSource::Text { text, height } => {
            if text.trim().is_empty() {
                return Err("rack: text source is empty".to_string());
            }
            if !height.is_finite() {
                return Err(format!(
                    "rack: text source height must be finite, got {height}"
                ));
            }
        }
        RackSource::File { node_kind, path } => {
            if path.trim().is_empty() {
                return Err("rack: file source path is empty".to_string());
            }
            if node_kind.trim().is_empty() {
                return Err("rack: file source node kind is empty".to_string());
            }
        }
    }
    Ok(())
}

/// The graph's source node: the node with id `source` when its kind is a source kind
/// (`text` or `import-…`), otherwise the first `text` / `import-…` node in graph order.
/// `None` when the graph carries no source node.
pub fn source_node_index(graph: &Graph) -> Option<usize> {
    let is_source = |kind: &str| kind == "text" || kind.starts_with("import-");
    graph
        .nodes
        .iter()
        .position(|node| node.id == "source" && is_source(&node.kind))
        .or_else(|| graph.nodes.iter().position(|node| is_source(&node.kind)))
}

/// First node in graph order whose kind is a `warp-*` module — the node the `warp.*`
/// registry ids resolve to (the same pick as `crate::targets`).
fn first_warp_node(graph: &Graph) -> Option<usize> {
    graph.nodes.iter().position(|node| {
        node.kind
            .strip_prefix("warp-")
            .is_some_and(|kind| WARP_KINDS.contains(&kind))
    })
}

/// The index of the graph's first warp node in [`WARP_KINDS`] (`warp-bend` → 0,
/// `warp-spherize` → 3) — the value the registry's `warp.kind` selector carries. `None`
/// when the graph has no warp node.
pub fn warp_kind_index(graph: &Graph) -> Option<usize> {
    first_warp_node(graph).and_then(|index| {
        let kind = graph.nodes[index].kind.strip_prefix("warp-")?;
        WARP_KINDS.iter().position(|want| *want == kind)
    })
}

/// Read a graph document back into registry values: every registry id with a graph slot
/// (through [`crate::targets::read`]) plus `warp.kind` from the first warp node's kind —
/// the inverse of the registry pass of [`rack_graph`]. Ids the graph has no node for are
/// left out, so a caller applies only the values the graph actually carries.
pub fn graph_values(graph: &Graph) -> BTreeMap<String, f64> {
    let mut values = BTreeMap::new();
    for spec in registry().iter() {
        if let Ok(value) = targets::read(graph, spec.id) {
            values.insert(spec.id.to_string(), value);
        }
    }
    if let Some(index) = warp_kind_index(graph) {
        values.insert("warp.kind".to_string(), index as f64);
    }
    values
}

/// Rewrite one node's kind in place: the node id and every edge stay; the parameter vector
/// becomes the new module's defaults (a longer vector than the module accepts is a
/// compile error, so the old one is never carried over).
fn set_node_kind(graph: &mut Graph, index: usize, kind: &str) {
    let defaults: Vec<f64> = Registry::builtin()
        .describe(kind)
        .map(|desc| desc.params.iter().map(|spec| spec.default).collect())
        .unwrap_or_default();
    let node = &mut graph.nodes[index];
    node.kind = kind.to_string();
    node.params = defaults;
}

/// Patch a graph in place with the Rack's state — the write-back of the SEQ ↔ Rack
/// binding, where [`rack_graph`] would rebuild the chain and drop every node it does not
/// build.
///
/// What the Rack controls is rewritten; everything else survives:
///
/// - the source node ([`source_node_index`]) takes `source`'s kind and text;
/// - the first warp node's kind follows `warp.kind` when `values` carries it;
/// - every registry id in `values` with a target in the graph is written through
///   [`crate::targets::write`], unless the slot already reads back that value (so the
///   document keeps its own encoding: a short parameter vector stays short, a stored
///   out-of-range value is not clamped). Ids with no target are ignored.
///
/// A node whose kind changes is rewritten in place, so its id and edges stay. The kinds
/// written are the registry's own: `text` / `import-…` for the source, `warp-…` for the
/// warp node. Only the source's own shape is an error (same rules as [`rack_graph`]).
pub fn patch_rack_graph(
    graph: &mut Graph,
    source: &RackSource,
    values: &BTreeMap<String, f64>,
) -> Result<(), String> {
    check_source(source)?;
    if let Some(index) = source_node_index(graph) {
        let (kind, text) = match source {
            RackSource::Text { text, .. } => ("text", text.as_str()),
            RackSource::File { node_kind, path } => (node_kind.as_str(), path.as_str()),
        };
        if graph.nodes[index].kind != kind {
            set_node_kind(graph, index, kind);
        }
        graph.nodes[index].text = text.to_string();
    }
    if values.contains_key("warp.kind") {
        let want = format!(
            "warp-{}",
            WARP_KINDS[discrete_index(values, "warp.kind", WARP_KINDS.len() - 1)]
        );
        if let Some(index) = first_warp_node(graph) {
            if graph.nodes[index].kind != want {
                set_node_kind(graph, index, &want);
            }
        }
    }
    for (id, value) in values {
        if matches!(targets::read(graph, id), Ok(current) if current == *value) {
            continue;
        }
        let _ = targets::write(graph, id, *value);
    }
    Ok(())
}

/// Samples per frame for `req`: `scan.samples` (resolved through its registry spec)
/// when it is at least 1, else `req.samples`. The rule the graph, the live engine and
/// [`crate::rack::rack_graph`]'s frame clock all share.
pub fn frame_samples(req: &RackRequest) -> u32 {
    let scan_samples = registry_value(&req.values, "scan.samples");
    if scan_samples >= 1.0 {
        scan_samples.round() as u32
    } else {
        req.samples
    }
}

/// A registry id's value resolved through its spec (the entry in `values`, or the spec
/// default when the key is absent; non-finite input falls back to the default and the
/// result is clamped to the registry range).
fn registry_value(values: &BTreeMap<String, f64>, id: &str) -> f64 {
    let table = registry();
    let Some(spec) = table.get(id) else {
        return values.get(id).copied().unwrap_or(0.0);
    };
    let raw = values.get(id).copied().unwrap_or(spec.default);
    owb_params::resolve(spec, raw)
}

/// The index of a stepped selector in `values`: absent → the spec default, non-finite →
/// the default, then rounded and clamped into `0..=max` (the discrete label table's
/// bounds).
fn discrete_index(values: &BTreeMap<String, f64>, id: &str, max: usize) -> usize {
    let table = registry();
    let default = table.get(id).map_or(0.0, |spec| spec.default);
    let raw = values.get(id).copied().unwrap_or(default);
    let value = if raw.is_finite() { raw } else { default };
    value.round().clamp(0.0, max as f64) as usize
}

/// The mixer gains for `values` with channel B present or absent (`docs/rack-mixer.md` §1).
///
/// Resolves `mix.gain_a`, `mix.gain_b`, `mix.xfade` and `mix.law` through their registry
/// specs (out-of-range clamps, non-finite falls back to the spec default), then builds the
/// [`MixGains`] through [`owb_dsp::mix::rack_gains`]: `has_b = false` forces the channel-B
/// gains to 0 whatever the fader says. The monitor mute is not a registry id — a document
/// or a request carries it (`OscMix.mute` / `RackMix.mute`), and its caller passes `mute`
/// to `rack_gains`.
///
/// With the defaults (`0 dB`, `0 dB`, `xfade = 0`, law `smooth`) the result is
/// [`MixGains::SHAPE_ONLY`] for either value of `has_b` — the identity contract.
pub fn mix_gains(values: &BTreeMap<String, f64>, has_b: bool) -> MixGains {
    let db_a = registry_value(values, "mix.gain_a") as f32;
    let db_b = registry_value(values, "mix.gain_b") as f32;
    let xfade = registry_value(values, "mix.xfade") as f32;
    let law_idx = discrete_index(values, "mix.law", MIX_LAWS.len() - 1);
    let law = match MIX_LAWS[law_idx] {
        "linear" => FaderLaw::Linear,
        "equal_power" => FaderLaw::EqualPower,
        _ => FaderLaw::Smooth,
    };
    owb_dsp::mix::rack_gains(db_a, db_b, xfade, law, has_b, false)
}

/// The `MotionPreset` for a `MOTION_PRESETS` label (every one of the fourteen names).
pub fn preset_for(label: &str) -> MotionPreset {
    match label {
        "sway" => MotionPreset::Sway,
        "spin_x" => MotionPreset::SpinX,
        "spin_y" => MotionPreset::SpinY,
        "spin_z" => MotionPreset::SpinZ,
        "tumble" => MotionPreset::Tumble,
        "orbit" => MotionPreset::Orbit,
        "bob" => MotionPreset::Bob,
        "pulse" => MotionPreset::Pulse,
        "roll" => MotionPreset::Roll,
        "flip_x" => MotionPreset::FlipX,
        "flip_y" => MotionPreset::FlipY,
        "wobble" => MotionPreset::Wobble,
        "custom" => MotionPreset::Custom,
        _ => MotionPreset::Off,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::frame::Frame;
    use owb_graph::{FrameCtx, Registry};

    /// Every registry id at its spec default — the "all defaults" values map.
    fn default_values() -> BTreeMap<String, f64> {
        registry()
            .iter()
            .map(|spec| (spec.id.to_string(), spec.default))
            .collect()
    }

    fn text_request(values: BTreeMap<String, f64>, frame: u64) -> RackRequest {
        RackRequest {
            source: RackSource::Text {
                text: "OWB".to_string(),
                height: 1.0,
            },
            values,
            frame,
            samples: 1600,
            fs: 96_000.0,
            bpm: 120.0,
            mix: None,
            tap_modulators: Vec::new(),
            motion_tracks: None,
        }
    }

    /// The sample budget the graph itself runs at (mirrors the builder's `n` rule).
    fn frame_samples(req: &RackRequest) -> u32 {
        let raw = registry_value(&req.values, "scan.samples");
        if raw >= 1.0 {
            raw.round() as u32
        } else {
            req.samples
        }
    }

    fn eval(req: &RackRequest) -> Frame {
        let graph = rack_graph(req).expect("the rack graph builds");
        let mut plan = graph
            .compile(&Registry::builtin())
            .expect("the rack graph compiles against the built-ins");
        plan.eval_frame(&FrameCtx::new(req.frame, frame_samples(req), req.fs))
            .expect("the rack graph renders")
    }

    /// `(min_x, max_x, min_y, max_y)` of the frame's samples.
    fn ink_bbox(frame: &Frame) -> (f64, f64, f64, f64) {
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for i in 0..frame.n as usize {
            let x = f64::from(frame.xy[2 * i]);
            let y = f64::from(frame.xy[2 * i + 1]);
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        (min_x, max_x, min_y, max_y)
    }

    fn assert_close(got: f64, want: f64, tol: f64, what: &str) {
        assert!(
            (got - want).abs() <= tol,
            "{what}: got {got}, want {want} (tolerance {tol})"
        );
    }

    /// `0.0 == -0.0`, so a byte comparison is stronger than `Frame: PartialEq`.
    fn assert_frames_bit_identical(got: &Frame, want: &Frame, what: &str) {
        assert_eq!(got.index, want.index, "{what}: frame index");
        assert_eq!(got.n, want.n, "{what}: sample count");
        assert_eq!(got.generation, want.generation, "{what}: generation");
        assert_eq!(got.xy.len(), want.xy.len(), "{what}: xy length");
        for (i, (a, b)) in got.xy.iter().zip(&want.xy).enumerate() {
            assert_eq!(a.to_bits(), b.to_bits(), "{what}: sample {i}: {a} != {b}");
        }
    }

    #[test]
    fn rack_graph_defaults_compile_and_carry_ink() {
        let req = text_request(default_values(), 0);
        let graph = rack_graph(&req).expect("the default rack graph builds");
        let mut plan = graph
            .compile(&Registry::builtin())
            .expect("the default rack graph compiles");
        assert_eq!(
            plan.order(),
            vec!["source", "reflect", "fit", "xform", "warp", "project", "scan"]
        );
        assert_eq!(
            graph.nodes[graph.node_index("xform").expect("xform node")].kind,
            "transform"
        );
        assert_eq!(
            graph.nodes[graph.node_index("warp").expect("warp node")].kind,
            "warp-bend"
        );
        assert_eq!(
            graph.nodes[graph.node_index("project").expect("project node")].kind,
            "project"
        );
        let frame = plan
            .eval_frame(&FrameCtx::new(0, 1600, 96_000.0))
            .expect("the default graph renders");
        assert_eq!(frame.n, 1600);
        assert!(
            frame.xy.iter().any(|&v| v != 0.0),
            "the default graph carries ink"
        );
    }

    #[test]
    fn xform_ty_translates_without_changing_the_shape() {
        let mut base_values = default_values();
        base_values.insert("xform.ty".to_string(), 0.0);
        let base = eval(&text_request(base_values.clone(), 0));
        let (bx0, bx1, by0, by1) = ink_bbox(&base);
        assert!(
            bx1 - bx0 > 0.1 && by1 - by0 > 0.1,
            "the fixture has ink: x {}..{bx1}, y {by0}..{by1}",
            bx0
        );
        let base_cx = 0.5 * (bx0 + bx1);
        let base_cy = 0.5 * (by0 + by1);

        // Offset Y = 0.4: both extents unchanged, the y centre shifts by +0.4.
        let mut ty_values = base_values.clone();
        ty_values.insert("xform.ty".to_string(), 0.4);
        let shifted = eval(&text_request(ty_values, 0));
        let (sx0, sx1, sy0, sy1) = ink_bbox(&shifted);
        assert_close(
            sx1 - sx0,
            bx1 - bx0,
            1e-3,
            "ty must not change the x extent",
        );
        assert_close(
            sy1 - sy0,
            by1 - by0,
            1e-3,
            "ty must not change the y extent",
        );
        assert_close(0.5 * (sx0 + sx1), base_cx, 1e-3, "ty must not shift x");
        assert_close(
            0.5 * (sy0 + sy1) - base_cy,
            0.4,
            1e-3,
            "ty = 0.4 must shift the y centre by +0.4",
        );

        // Offset X = 0.4: the x centre shifts by +0.4, both extents unchanged.
        let mut tx_values = base_values;
        tx_values.insert("xform.tx".to_string(), 0.4);
        let shifted_x = eval(&text_request(tx_values, 0));
        let (tx0, tx1, ty0, ty1) = ink_bbox(&shifted_x);
        assert_close(
            tx1 - tx0,
            bx1 - bx0,
            1e-3,
            "tx must not change the x extent",
        );
        assert_close(
            ty1 - ty0,
            by1 - by0,
            1e-3,
            "tx must not change the y extent",
        );
        assert_close(
            0.5 * (tx0 + tx1) - base_cx,
            0.4,
            1e-3,
            "tx = 0.4 must shift the x centre by +0.4",
        );
        assert_close(0.5 * (ty0 + ty1), base_cy, 1e-3, "tx must not shift y");
    }

    /// A file source (`import-*`) goes through the same `reflect` node as text: every
    /// importer hands **y-up** geometry and the frame is screen-space **y-down**, so
    /// without it a PNG/SVG/DXF/… renders vertically mirrored (the reported "mirrored
    /// PNG"). An SVG triangle with its apex up must come out narrow at the top.
    #[test]
    fn file_source_is_reflected_upright() {
        let dir = std::env::temp_dir().join(format!("owb-rack-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("tri.svg");
        std::fs::write(
            &path,
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100" width="100" height="100"><polygon points="50,10 20,70 80,70" fill="none" stroke="#fff" stroke-width="4"/></svg>"##,
        )
        .expect("write the SVG");
        let req = RackRequest {
            source: RackSource::File {
                node_kind: "import-svg".to_string(),
                path: path.to_string_lossy().into_owned(),
            },
            values: default_values(),
            frame: 0,
            samples: 1600,
            fs: 96_000.0,
            bpm: 120.0,
            mix: None,
            tap_modulators: Vec::new(),
            motion_tracks: None,
        };
        let graph = rack_graph(&req).expect("the file rack graph builds");
        let mut plan = graph
            .compile(&Registry::builtin())
            .expect("the file rack graph compiles");
        assert_eq!(
            plan.order(),
            vec!["source", "reflect", "fit", "xform", "warp", "project", "scan"],
            "file sources carry the reflect node too"
        );
        let frame = plan
            .eval_frame(&FrameCtx::new(0, 1600, 96_000.0))
            .expect("the file rack graph renders");
        let (mut top_lo, mut top_hi) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut bot_lo, mut bot_hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for i in 0..frame.n as usize {
            let x = f64::from(frame.xy[2 * i]);
            let y = f64::from(frame.xy[2 * i + 1]);
            if y < 0.0 {
                top_lo = top_lo.min(x);
                top_hi = top_hi.max(x);
            } else {
                bot_lo = bot_lo.min(x);
                bot_hi = bot_hi.max(x);
            }
        }
        assert!(
            top_lo.is_finite() && bot_lo.is_finite(),
            "the triangle must put ink above and below the centre line"
        );
        let top_w = top_hi - top_lo;
        let bot_w = bot_hi - bot_lo;
        assert!(
            top_w < bot_w,
            "upright triangle: top half narrower than the base (top {top_w}, base {bot_w})"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn motion_preset_depends_on_the_frame_beat() {
        // spin_z is index 4; beats_per_frame = (1600 / 96000) * (120 / 60) = 1/30, so
        // frame 15 is beat 0.5 and frame 30 is beat 1.0 (period 4 → 45° and 90° about Z).
        let base = default_values();
        let mut spin_values = base.clone();
        spin_values.insert("motion.preset".to_string(), 4.0);
        spin_values.insert("motion.period_beats".to_string(), 4.0);
        let at_half = eval(&text_request(spin_values.clone(), 15));
        let at_one = eval(&text_request(spin_values, 30));
        assert_ne!(
            at_half.xy, at_one.xy,
            "two beats of spin_z render different frames"
        );
        let still = eval(&text_request(base.clone(), 15));
        assert_ne!(at_half.xy, still.xy, "spin_z moves the frame at beat 0.5");

        // preset off (index 0) is the no-motion build, bit for bit.
        let mut off_values = base.clone();
        off_values.insert("motion.preset".to_string(), 0.0);
        for frame in [15u64, 30] {
            let off = eval(&text_request(off_values.clone(), frame));
            let none = eval(&text_request(base.clone(), frame));
            assert_frames_bit_identical(&off, &none, &format!("motion off at frame {frame}"));
        }
    }

    #[test]
    fn motion_amp_scales_the_preset() {
        // sway is index 1: its xform.rz track is 90 * amp * sin(...), and at frame 15
        // (beat 0.5, period 2) the sine is +1 — amp 0.5 and 1.0 rotate 45° and 90°.
        let base = default_values();
        let mut half = base.clone();
        half.insert("motion.preset".to_string(), 1.0);
        half.insert("motion.amp".to_string(), 0.5);
        let mut full = half.clone();
        full.insert("motion.amp".to_string(), 1.0);
        let half_frame = eval(&text_request(half, 15));
        let full_frame = eval(&text_request(full, 15));
        assert_ne!(
            half_frame.xy, full_frame.xy,
            "amp 0.5 and 1.0 differ at a non-zero beat"
        );

        // amp 0 leaves every track at the base value: the no-motion build.
        let mut zero = base.clone();
        zero.insert("motion.preset".to_string(), 1.0);
        zero.insert("motion.amp".to_string(), 0.0);
        let still = eval(&text_request(zero, 15));
        let none = eval(&text_request(base, 15));
        assert_frames_bit_identical(&still, &none, "amp 0 is the base build");
    }

    #[test]
    fn warp_kind_picks_the_node_kind_and_amount_moves_the_frame() {
        let mut taper = default_values();
        taper.insert("warp.kind".to_string(), 2.0);
        taper.insert("warp.amount".to_string(), 0.0);
        let graph = rack_graph(&text_request(taper.clone(), 0)).expect("the taper graph builds");
        let warp = graph.nodes[graph.node_index("warp").expect("warp node")]
            .kind
            .clone();
        assert_eq!(warp, "warp-taper", "warp.kind 2 selects the taper node");
        let flat = eval(&text_request(taper.clone(), 0));
        assert!(flat.xy.iter().any(|&v| v != 0.0), "the taper graph draws");
        let mut bent = taper;
        bent.insert("warp.amount".to_string(), 1.5);
        let moved = eval(&text_request(bent, 0));
        assert_ne!(
            moved.xy, flat.xy,
            "warp.amount 1.5 moves the frame (amount 0 is the identity)"
        );
    }

    #[test]
    fn camera_perspective_changes_the_projection() {
        let base = default_values();
        let ortho = eval(&text_request(base.clone(), 0));
        assert!(ortho.xy.iter().any(|&v| v != 0.0), "the ortho graph draws");

        let mut persp = base.clone();
        persp.insert("cam.mode".to_string(), 1.0);
        persp.insert("cam.fov".to_string(), 50.0);
        persp.insert("cam.dist".to_string(), 5.0);
        let projected = eval(&text_request(persp, 0));
        assert_ne!(projected.xy, ortho.xy, "perspective changes the projection");

        // ortho defaults + cam.ortho_h 1 is the identity view = the default build.
        let mut identity = base;
        identity.insert("cam.mode".to_string(), 0.0);
        identity.insert("cam.ortho_h".to_string(), 1.0);
        let same = eval(&text_request(identity, 0));
        assert_frames_bit_identical(&same, &ortho, "ortho defaults + ortho_h 1");
    }

    #[test]
    fn ids_without_a_target_are_ignored() {
        let base = default_values();
        let plain = rack_graph(&text_request(base.clone(), 0)).expect("the base graph builds");
        let mut extras = base;
        for (id, value) in [
            ("look.exposure", 4.2),
            ("look.bloom", 0.2),
            ("motion.loop", 60.0),
            ("inst.gain", 0.9),
            ("inst.preview", 0.5),
            ("morph.t", 0.3),
            ("morph.mode", 2.0),
            ("hatch.spacing", 0.2),
            ("resample.max_step", 0.5),
            ("select.group", 3.0),
            ("not.a.real.id", 1.0),
        ] {
            extras.insert(id.to_string(), value);
        }
        let with_extras = rack_graph(&text_request(extras, 0))
            .expect("ids without a target must not fail the build");
        assert_eq!(with_extras, plain, "ignored ids leave the graph unchanged");
    }

    #[test]
    fn bad_source_is_an_error() {
        let values = default_values();

        let mut empty_text = text_request(values.clone(), 0);
        empty_text.source = RackSource::Text {
            text: "   ".to_string(),
            height: 1.0,
        };
        assert!(
            rack_graph(&empty_text).is_err(),
            "whitespace-only text is an error"
        );

        let mut nan_height = text_request(values.clone(), 0);
        nan_height.source = RackSource::Text {
            text: "OWB".to_string(),
            height: f64::NAN,
        };
        assert!(
            rack_graph(&nan_height).is_err(),
            "a non-finite height is an error"
        );

        let mut inf_height = text_request(values.clone(), 0);
        inf_height.source = RackSource::Text {
            text: "OWB".to_string(),
            height: f64::INFINITY,
        };
        assert!(
            rack_graph(&inf_height).is_err(),
            "an infinite height is an error"
        );

        let mut empty_path = text_request(values.clone(), 0);
        empty_path.source = RackSource::File {
            node_kind: "import-svg".to_string(),
            path: "  ".to_string(),
        };
        assert!(
            rack_graph(&empty_path).is_err(),
            "an empty path is an error"
        );

        let mut empty_kind = text_request(values.clone(), 0);
        empty_kind.source = RackSource::File {
            node_kind: String::new(),
            path: "logo.svg".to_string(),
        };
        assert!(
            rack_graph(&empty_kind).is_err(),
            "an empty node_kind is an error"
        );

        // A file source with a kind and a path builds (the asset is read at compile time,
        // not here).
        let mut file = text_request(values.clone(), 0);
        file.source = RackSource::File {
            node_kind: "import-svg".to_string(),
            path: "logo.svg".to_string(),
        };
        assert!(
            rack_graph(&file).is_ok(),
            "a valid file source builds a graph"
        );

        for (fs, bpm) in [
            (0.0, 120.0),
            (-1.0, 120.0),
            (f64::NAN, 120.0),
            (f64::INFINITY, 120.0),
            (96_000.0, 0.0),
            (96_000.0, -60.0),
            (96_000.0, f64::NAN),
            (96_000.0, f64::INFINITY),
        ] {
            let mut bad = text_request(values.clone(), 0);
            bad.fs = fs;
            bad.bpm = bpm;
            assert!(
                rack_graph(&bad).is_err(),
                "fs {fs} / bpm {bpm} must be an error"
            );
        }
    }

    #[test]
    fn rack_request_serde_matches_the_contract() {
        let json = r#"{"source":{"kind":"text","text":"OWB","height":2.0},"values":{"xform.ty":0.4},"frame":7}"#;
        let req: RackRequest = serde_json::from_str(json).expect("the contract JSON parses");
        assert_eq!(
            req.source,
            RackSource::Text {
                text: "OWB".to_string(),
                height: 2.0
            }
        );
        assert_eq!(req.frame, 7);
        assert_eq!(req.samples, 1600);
        assert_eq!(req.fs, 96_000.0);
        assert_eq!(req.bpm, 120.0);
        assert_eq!(req.values.get("xform.ty"), Some(&0.4));

        let file: RackRequest = serde_json::from_str(
            r#"{"source":{"kind":"file","nodeKind":"import-svg","path":"a.svg"},"values":{},"frame":0}"#,
        )
        .expect("a file source parses");
        assert_eq!(
            file.source,
            RackSource::File {
                node_kind: "import-svg".to_string(),
                path: "a.svg".to_string()
            }
        );

        assert!(
            serde_json::from_str::<RackRequest>(
                r#"{"source":{"kind":"text","text":"A","height":1.0},"values":{},"frame":0,"bogus":1}"#
            )
            .is_err(),
            "deny_unknown_fields rejects unknown keys"
        );

        let round = serde_json::to_string(&req).expect("the request serialises");
        let back: RackRequest = serde_json::from_str(&round).expect("the round trip parses");
        assert_eq!(back.frame, req.frame);
        assert_eq!(back.source, req.source);
        assert_eq!(back.values, req.values);
    }

    #[test]
    fn rack_request_tap_modulators_round_trip_and_validate() {
        use crate::tap_mod::{TapFeature, TapModulator};

        // Old payloads have no `tapModulators` key: an empty list, and no key is written
        // back (the request round-trips without it).
        let old = text_request(BTreeMap::new(), 0);
        let json = serde_json::to_string(&old).expect("the request serialises");
        assert!(!json.contains("tapModulators"), "{json}");

        let payload = r#"{"source":{"kind":"text","text":"OWB","height":1.0},"values":{},"frame":0,"tapModulators":[{"target":"fit.margin","feature":"high","amount":1.0,"offset":0.0}]}"#;
        let req: RackRequest = serde_json::from_str(payload).expect("the tap payload parses");
        assert_eq!(
            req.tap_modulators,
            vec![TapModulator {
                target: "fit.margin".into(),
                feature: TapFeature::High,
                amount: 1.0,
                offset: 0.0,
            }]
        );
        let round = serde_json::to_string(&req).expect("the request serialises");
        assert!(round.contains("\"tapModulators\""), "{round}");
        let back: RackRequest = serde_json::from_str(&round).expect("the round trip parses");
        assert_eq!(back.tap_modulators, req.tap_modulators);

        // The graph builder ignores the modulators (the graph is the same with or without)
        // but validates them: an unknown target is refused before anything plays.
        let mut plain = req.clone();
        plain.tap_modulators.clear();
        assert_eq!(
            rack_graph(&req).expect("the tap request builds").to_json(),
            rack_graph(&plain)
                .expect("the plain request builds")
                .to_json(),
            "the graph builder itself does not read the modulators"
        );
        let mut bad = req.clone();
        bad.tap_modulators = vec![TapModulator {
            target: "nope.id".into(),
            feature: TapFeature::Low,
            amount: 1.0,
            offset: 0.0,
        }];
        let err = rack_graph(&bad).expect_err("an unknown target is refused");
        assert!(err.contains("unknown parameter id \"nope.id\""), "{err}");
        assert!(err.starts_with("rack: "), "{err}");
    }

    #[test]
    fn rack_request_mix_block_deserializes_and_old_payloads_are_unchanged() {
        // An old payload has no `mix` key: None, mixer off.
        let old: RackRequest = serde_json::from_str(
            r#"{"source":{"kind":"text","text":"OWB","height":1.0},"values":{"mix.gain_a":0.0,"mix.gain_b":-1.9,"mix.xfade":0.25,"mix.law":2},"frame":12}"#,
        )
        .expect("the old payload parses");
        assert!(old.mix.is_none());
        assert_eq!(old.values.get("mix.gain_b"), Some(&-1.9));

        // A file mix block parses with the camelCase contract.
        let file: RackRequest = serde_json::from_str(
            r#"{"source":{"kind":"text","text":"OWB","height":1.0},"values":{},"frame":0,"mix":{"source":"file","path":"/tmp/bed.wav","mute":true}}"#,
        )
        .expect("the file mix payload parses");
        assert_eq!(
            file.mix,
            Some(RackMix {
                source: MixSource::File,
                path: Some("/tmp/bed.wav".to_string()),
                device: None,
                mute: true,
            })
        );

        // A stream mix carries the device and defaults path/mute.
        let stream: RackRequest = serde_json::from_str(
            r#"{"source":{"kind":"text","text":"OWB","height":1.0},"values":{},"frame":0,"mix":{"source":"stream","device":"alsa:hw:1,0"}}"#,
        )
        .expect("the stream mix payload parses");
        assert_eq!(
            stream.mix,
            Some(RackMix {
                source: MixSource::Stream,
                path: None,
                device: Some("alsa:hw:1,0".to_string()),
                mute: false,
            })
        );

        // An empty mix object is source none, mute false.
        let empty: RackRequest = serde_json::from_str(
            r#"{"source":{"kind":"text","text":"OWB","height":1.0},"values":{},"frame":0,"mix":{}}"#,
        )
        .expect("an empty mix block parses");
        assert_eq!(empty.mix, Some(RackMix::default()));

        // Round trip preserves the block.
        let round = serde_json::to_string(&file).expect("the request serialises");
        let back: RackRequest = serde_json::from_str(&round).expect("round trip parses");
        assert_eq!(back.mix, file.mix);

        // Unknown keys and bad sources inside the block are rejected.
        assert!(
            serde_json::from_str::<RackRequest>(
                r#"{"source":{"kind":"text","text":"OWB","height":1.0},"values":{},"frame":0,"mix":{"source":"file","path":"x.wav","bogus":1}}"#
            )
            .is_err(),
            "RackMix denies unknown fields"
        );
        let err = serde_json::from_str::<RackRequest>(
            r#"{"source":{"kind":"text","text":"OWB","height":1.0},"values":{},"frame":0,"mix":{"source":"mic"}}"#,
        )
        .expect_err("an unknown source must fail");
        assert!(err.to_string().contains("mic"), "{err}");
    }

    #[test]
    fn mix_ids_and_the_request_mix_leave_the_graph_unchanged() {
        let base = default_values();
        let plain = rack_graph(&text_request(base.clone(), 0)).expect("the base graph builds");

        let mut with_mix_ids = base.clone();
        for (id, value) in [
            ("mix.gain_a", -12.0),
            ("mix.gain_b", 6.0),
            ("mix.xfade", 0.5),
            ("mix.law", 0.0),
        ] {
            with_mix_ids.insert(id.to_string(), value);
        }
        let mut req = text_request(with_mix_ids, 0);
        req.mix = Some(RackMix {
            source: MixSource::File,
            path: Some("/tmp/bed.wav".to_string()),
            device: None,
            mute: true,
        });
        let with_extras = rack_graph(&req).expect("the mix ids and block do not fail the build");
        assert_eq!(
            with_extras, plain,
            "mix.* ids and RackRequest.mix are post-scan: the graph is untouched"
        );
    }

    #[test]
    fn mix_gains_defaults_are_shape_only() {
        // Spec pin: the registry defaults (0 dB, 0 dB, xfade 0, law smooth) give the
        // identity contract for either value of `has_b`.
        let defaults = default_values();
        assert_eq!(mix_gains(&defaults, false), MixGains::SHAPE_ONLY);
        assert_eq!(mix_gains(&defaults, true), MixGains::SHAPE_ONLY);
        // Absent keys take the registry defaults too.
        let empty = BTreeMap::new();
        assert_eq!(mix_gains(&empty, false), MixGains::SHAPE_ONLY);
        assert_eq!(mix_gains(&empty, true), MixGains::SHAPE_ONLY);
    }

    #[test]
    fn mix_gains_resolves_the_four_registry_ids() {
        let mut values = default_values();

        // Mid-fader with both gains at 0 dB: the law index picks the curve.
        values.insert("mix.xfade".to_string(), 0.5);
        for (idx, law) in [
            (0.0, FaderLaw::Linear),
            (1.0, FaderLaw::EqualPower),
            (2.0, FaderLaw::Smooth),
        ] {
            values.insert("mix.law".to_string(), idx);
            assert_eq!(
                mix_gains(&values, true),
                owb_dsp::mix::rack_gains(0.0, 0.0, 0.5, law, true, false),
                "law index {idx} selects {law:?}"
            );
            // Channel B absent ignores the fader: the shape gain is channel A's alone.
            let gains = mix_gains(&values, false);
            assert_eq!(gains.music, [0.0, 0.0], "has_b = false: {law:?}");
            assert_eq!(
                gains.shape,
                [1.0, 1.0],
                "has_b = false ignores xfade at 0 dB: {law:?}"
            );
        }

        // Out-of-range values clamp through the registry specs.
        values.insert("mix.gain_a".to_string(), 99.0);
        values.insert("mix.gain_b".to_string(), -99.0);
        values.insert("mix.xfade".to_string(), 5.0);
        values.insert("mix.law".to_string(), 9.0);
        assert_eq!(
            mix_gains(&values, true),
            owb_dsp::mix::rack_gains(12.0, -60.0, 1.0, FaderLaw::Smooth, true, false),
            "clamped to +12 dB / -60 dB / xfade 1 / law smooth"
        );

        // Non-finite values fall back to the spec defaults (0 dB, xfade 0, smooth).
        values.insert("mix.gain_a".to_string(), f64::NAN);
        values.insert("mix.gain_b".to_string(), f64::INFINITY);
        values.insert("mix.xfade".to_string(), f64::NEG_INFINITY);
        values.insert("mix.law".to_string(), f64::NAN);
        assert_eq!(
            mix_gains(&values, true),
            MixGains::SHAPE_ONLY,
            "non-finite values resolve to the defaults"
        );

        // The mute flag is the caller's: `mix_gains` never zeroes the gains by itself.
        let mut shaped = default_values();
        shaped.insert("mix.gain_a".to_string(), -6.0);
        let gains = mix_gains(&shaped, true);
        assert_eq!(
            gains,
            owb_dsp::mix::rack_gains(-6.0, 0.0, 0.0, FaderLaw::Smooth, true, false)
        );
        assert!(
            (gains.shape[0] - 0.501_187_2).abs() < 1e-4,
            "0 dB default fader keeps -6 dB on A: {gains:?}"
        );
    }

    /// A hand-authored graph the Rack did not build: the Rack chain plus a `hatch` node
    /// (`source → reflect → fit → xform → warp → hatch → project → scan`), every slot at a
    /// value that differs from the registry default so a rewritten slot shows. `scan` keeps
    /// a one-parameter vector (a short vector is legal: the rest take the module defaults).
    fn hatch_stack() -> Graph {
        let mut g = Graph::new();
        let source = g.add_node(
            Node::new("source", "text")
                .with_text("OWB")
                .with_params(vec![2.5]),
        );
        let reflect = g.add_node(Node::new("reflect", "reflect"));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.12]));
        let xform = g.add_node(Node::new("xform", "transform").with_params(vec![
            0.1, -0.2, 15.0, 1.2, 0.8, 0.0, 0.0, 0.0, 1.0, 0.05, 0.0, 0.0,
        ]));
        let warp = g.add_node(Node::new("warp", "warp-bend").with_params(vec![0.3, 1.0]));
        let hatch = g.add_node(Node::new("hatch", "hatch").with_params(vec![0.04, 30.0]));
        let project = g.add_node(
            Node::new("project", "project").with_params(vec![0.0, 1.5, 0.0, 0.0, 0.0, 5.0]),
        );
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![2048.0]));
        for (from, to) in [
            (source, reflect),
            (reflect, fit),
            (fit, xform),
            (xform, warp),
            (warp, hatch),
            (hatch, project),
            (project, scan),
        ] {
            g.connect((from, 0), (to, 0));
        }
        g
    }

    /// Issue #9: the Rack writes back into the bound graph in place. A hand-authored graph
    /// with a `hatch` node round-trips the `graph_read_params` pass (`graph_values`), one
    /// Rack edit, and the patch (`patch_rack_graph`) — and only the edited slot differs.
    #[test]
    fn patch_rack_graph_round_trips_a_hatch_graph_through_one_rack_edit() {
        let mut graph = hatch_stack();
        let before = graph.clone();

        // The Rack's registry while bound: the app's whole store (defaults here) with the
        // graph's own values read over it.
        let mut values = default_values();
        for (id, value) in graph_values(&graph) {
            values.insert(id, value);
        }
        // The graph's values came back, not the registry defaults.
        assert_eq!(values["hatch.spacing"], 0.04);
        assert_eq!(values["hatch.angle_deg"], 30.0);
        assert_eq!(values["xform.ty"], -0.2);
        assert_eq!(values["warp.amount"], 0.3);
        assert_eq!(values["warp.axis"], 1.0);
        assert_eq!(values["warp.kind"], 0.0, "warp-bend");
        assert_eq!(values["source.height"], 2.5);
        assert_eq!(values["scan.samples"], 2048.0);
        // Ids with no node in the graph stay out of the read.
        let read = graph_values(&graph);
        assert!(!read.contains_key("morph.t"));
        assert!(!read.contains_key("select.group"));
        assert!(!read.contains_key("resample.max_step"));

        // One Rack edit: Translate Y to 0.4. (The store also carries every non-graph id —
        // look.*, motion.*, mix.*, inst.*, render.* — which the patch must ignore.)
        values.insert("xform.ty".to_string(), 0.4);
        let source = RackSource::Text {
            text: "OWB".to_string(),
            height: 2.5,
        };
        patch_rack_graph(&mut graph, &source, &values).expect("the bound graph patches");

        // Only the edited slot changed: every node, kind, text, parameter vector and edge
        // is as authored (the short scan vector stays short, the hatch node untouched).
        let mut want = before.clone();
        targets::write(&mut want, "xform.ty", 0.4).expect("xform.ty writes");
        assert_eq!(graph, want, "one Rack edit changes exactly one slot");
        assert_eq!(graph.edges, before.edges, "every edge survives");

        // The hatch node still sits between warp and project.
        let hatch = graph.node_index("hatch").expect("the hatch node survives");
        assert_eq!(graph.nodes[hatch].kind, "hatch");
        assert_eq!(graph.nodes[hatch].params, vec![0.04, 30.0]);
        let warp = graph.node_index("warp").expect("warp node");
        let project = graph.node_index("project").expect("project node");
        assert!(graph
            .edges
            .contains(&owb_graph::Edge::new((warp, 0), (hatch, 0))));
        assert!(graph
            .edges
            .contains(&owb_graph::Edge::new((hatch, 0), (project, 0))));

        // The patched graph compiles and renders at the scan's sample count.
        let mut plan = graph
            .compile(&Registry::builtin())
            .expect("the patched graph compiles");
        let frame = plan
            .eval_frame(&FrameCtx::new(0, 2048, 96_000.0))
            .expect("the patched graph renders");
        assert_eq!(frame.n, 2048, "the hatch node still feeds the scan");
    }

    /// `warp.kind` names a node kind, not a slot: the patch swaps the first warp node's
    /// kind in place (id and edges kept, parameters reset to the new module's defaults), and
    /// the read direction reports the node's kind back as `warp.kind`, so a graph whose
    /// selector was never touched round-trips as it was.
    #[test]
    fn patch_rack_graph_swaps_the_warp_kind_in_place() {
        let source = RackSource::Text {
            text: "OWB".to_string(),
            height: 2.5,
        };
        let mut graph = hatch_stack();
        let before = graph.clone();
        let mut values = graph_values(&graph);
        assert_eq!(values["warp.kind"], 0.0, "warp-bend reads back as 0");

        // Untouched: the selector matches the node and nothing moves.
        patch_rack_graph(&mut graph, &source, &values).expect("no-op patch");
        assert_eq!(graph, before, "an untouched warp kind round-trips");

        // The Rack edit: warp.kind -> spherize (index 3) and amount 0.6.
        values.insert("warp.kind".to_string(), 3.0);
        values.insert("warp.amount".to_string(), 0.6);
        patch_rack_graph(&mut graph, &source, &values).expect("warp.kind patches");

        let warp = graph
            .node_index("warp")
            .expect("the warp node keeps its id");
        assert_eq!(graph.nodes[warp].kind, "warp-spherize");
        assert_eq!(
            graph.nodes[warp].params,
            vec![0.6],
            "spherize carries `amount` only, at the Rack's value"
        );
        assert_eq!(graph.edges, before.edges, "the edges are untouched");
        let after = graph_values(&graph);
        assert_eq!(after["warp.kind"], 3.0);
        assert!(
            !after.contains_key("warp.axis"),
            "spherize has no axis slot"
        );
        assert_eq!(
            graph.nodes[graph.node_index("hatch").expect("hatch node")].params,
            vec![0.04, 30.0],
            "the hatch node is untouched"
        );
        graph
            .compile(&Registry::builtin())
            .expect("the swapped graph compiles");

        // And back: twist (index 1) reads `warp.axis` again.
        values.insert("warp.kind".to_string(), 1.0);
        values.insert("warp.axis".to_string(), 2.0);
        patch_rack_graph(&mut graph, &source, &values).expect("warp.kind patches back");
        assert_eq!(graph.nodes[warp].kind, "warp-twist");
        assert_eq!(graph.nodes[warp].params, vec![0.6, 2.0]);
        graph
            .compile(&Registry::builtin())
            .expect("the twist graph compiles");
    }

    /// The Rack's source (text ↔ file) is the graph's source node, not a registry slot: the
    /// patch rewrites the node in place — same id, same edges — and an import kind carries no
    /// parameters while `text` carries its `height` slot.
    #[test]
    fn patch_rack_graph_rewrites_the_source_node_in_place() {
        let mut graph = hatch_stack();
        let before = graph.clone();
        let src = source_node_index(&graph).expect("the text source");
        assert_eq!(graph.nodes[src].id, "source");
        let mut values = default_values();
        for (id, value) in graph_values(&graph) {
            values.insert(id, value);
        }

        // Text -> file: the path goes to the node's text channel, the kind becomes the
        // import module, the height slot is gone.
        let file = RackSource::File {
            node_kind: "import-svg".to_string(),
            path: "assets/logo.svg".to_string(),
        };
        patch_rack_graph(&mut graph, &file, &values).expect("the file source patches");
        assert_eq!(graph.node_index("source"), Some(src), "the id stays");
        assert_eq!(graph.nodes[src].kind, "import-svg");
        assert_eq!(graph.nodes[src].text, "assets/logo.svg");
        assert!(
            graph.nodes[src].params.is_empty(),
            "an import kind has no parameters"
        );
        assert_eq!(graph.edges, before.edges, "the edges stay");
        assert_eq!(graph_values(&graph).get("source.height"), None);
        assert_eq!(source_node_index(&graph), Some(src));

        // File -> text: kind `text`, the glyph string, and the height slot from the registry.
        values.insert("source.height".to_string(), 3.0);
        let text = RackSource::Text {
            text: "HI".to_string(),
            height: 3.0,
        };
        patch_rack_graph(&mut graph, &text, &values).expect("the text source patches");
        assert_eq!(graph.nodes[src].kind, "text");
        assert_eq!(graph.nodes[src].text, "HI");
        assert_eq!(graph.nodes[src].params, vec![3.0]);
        assert_eq!(graph_values(&graph)["source.height"], 3.0);
        assert_eq!(graph.edges, before.edges, "the edges stay");
        graph
            .compile(&Registry::builtin())
            .expect("the rewritten source compiles");

        // A graph with no source node and no warp node patches what it has and never panics.
        let mut bare = Graph::new();
        let scan = bare.add_node(Node::new("scan", "scan"));
        let _ = scan;
        let mut bare_values = default_values();
        bare_values.insert("xform.tx".to_string(), 1.0);
        patch_rack_graph(&mut bare, &text, &bare_values)
            .expect("no source to patch is not an error");
        assert_eq!(bare.nodes.len(), 1, "no node is invented");

        // The source's own shape is still checked (same rules as `rack_graph`).
        let empty = RackSource::Text {
            text: "   ".to_string(),
            height: 1.0,
        };
        assert!(patch_rack_graph(&mut graph, &empty, &values).is_err());
        let empty_path = RackSource::File {
            node_kind: "import-svg".to_string(),
            path: String::new(),
        };
        assert!(patch_rack_graph(&mut graph, &empty_path, &values).is_err());
    }
}
