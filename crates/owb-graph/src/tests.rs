//! Tests for the graph layer: the acceptance pipeline, every compile-time rejection, the
//! memoisation contract, serde round-trips and the module wrappers.

use std::cell::Cell;

use crate::modules::{MergeModule, TransformModule};
use crate::*;
use owb_core::frame::Frame;
use owb_core::geo::{Geo, GeoBuilder};
use owb_import::text::hershey;
use owb_import::ImportOptions;
use owb_scan::{scan_frame, ScanParams};

// ------------------------------------------------------------------------ helpers

fn builtin() -> Registry {
    Registry::builtin()
}

/// 96 kHz / 60 fps = 1600 samples (the design default), at frame `frame`.
fn ctx_at(frame: u64) -> FrameCtx {
    FrameCtx::new(frame, 1600, 96_000.0)
}

/// `text -> fit -> scan`, the acceptance chain.
fn text_fit_scan(text: &str, margin: f64) -> Graph {
    let mut graph = Graph::new();
    let t = graph.add_node(Node::new("text", "text").with_text(text));
    let f = graph.add_node(Node::new("fit", "fit").with_params(vec![margin]));
    let s = graph.add_node(Node::new("scan", "scan"));
    graph.connect((t, 0), (f, 0));
    graph.connect((f, 0), (s, 0));
    graph
}

// ------------------------------------------------------------------- acceptance

#[test]
fn graph_text_fit_scan_matches_the_direct_pipeline() {
    let margin = 0.08;
    let ctx = ctx_at(0);
    let graph = text_fit_scan("OWB", margin);
    let mut plan = graph.compile(&builtin()).expect("the graph compiles");
    assert_eq!(plan.order(), vec!["text", "fit", "scan"]);
    assert_eq!(plan.sink(), "scan");

    let frame = plan.eval_frame(&ctx).expect("the sink produces a frame");

    // The direct pipeline: hershey -> fit(0.08) -> scan_frame, same params, same ctx.
    let geo = hershey("OWB", &ImportOptions::default()).expect("hershey renders");
    let fitted = owb_geom::fit::fit(&geo, margin);
    let direct = scan_frame(&fitted, &ScanParams::new(ctx.n, ctx.fs), ctx.frame, 0);

    assert_eq!(frame.index, direct.index, "frame index");
    assert_eq!(frame.n, direct.n, "sample count");
    assert_eq!(frame.xy, direct.xy, "xy samples");
    assert_eq!(frame.z, direct.z, "z channel");
    assert_eq!(frame.generation, direct.generation, "generation");

    // ... and the comparison is not trivially true.
    assert_eq!(frame.n, 1600);
    assert!(frame.xy.iter().any(|&v| v != 0.0), "the frame carries ink");
}

#[test]
fn graph_scan_follows_the_frame_context() {
    let mut plan = text_fit_scan("OWB", 0.08).compile(&builtin()).unwrap();
    for frame in 0..3u64 {
        let ctx = ctx_at(frame);
        let rendered = plan.eval_frame(&ctx).unwrap();
        assert_eq!(rendered.index, frame);
        assert_eq!(rendered.n, ctx.n);
        // Same geometry, same ctx budget -> the samples are the same every time.
        let geo = hershey("OWB", &ImportOptions::default()).unwrap();
        let direct = scan_frame(
            &owb_geom::fit::fit(&geo, 0.08),
            &ScanParams::new(ctx.n, ctx.fs),
            frame,
            0,
        );
        assert_eq!(rendered, direct);
    }
}

#[test]
fn graph_evaluation_is_deterministic() {
    let mut a_plan = text_fit_scan("OWB", 0.08).compile(&builtin()).unwrap();
    let mut b_plan = text_fit_scan("OWB", 0.08).compile(&builtin()).unwrap();
    let a = a_plan.eval_frame(&ctx_at(7)).unwrap();
    let b = b_plan.eval_frame(&ctx_at(7)).unwrap();
    assert_eq!(a, b, "two identical graphs render identical frames");
    let again = a_plan.eval_frame(&ctx_at(7)).unwrap();
    assert_eq!(a, again, "re-evaluating the same frame is reproducible");
}

// ------------------------------------------------------------------ memoisation

thread_local! {
    /// Evals of [`CountingModule`] on this test thread.
    static COUNTER: Cell<usize> = const { Cell::new(0) };
}

/// `Geo -> Geo` identity that counts how often it ran (to observe memoisation).
struct CountingModule;

static COUNT_PORTS: [PortSpec; 1] = [PortSpec::new("geo", PortType::Geo)];

impl Module for CountingModule {
    fn name(&self) -> &str {
        "count"
    }

    fn ports(&self) -> &[PortSpec] {
        &COUNT_PORTS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], _params: &[f64]) -> Vec<Value> {
        COUNTER.with(|count| count.set(count.get() + 1));
        match inputs.first() {
            Some(value) => vec![value.clone()],
            None => vec![Value::Geo(Geo::new())],
        }
    }
}

#[test]
fn graph_memoises_static_subgraphs_and_rebuilds_the_scanner() {
    COUNTER.with(|count| count.set(0));

    let mut registry = builtin();
    registry.register("count", |_node| Box::new(CountingModule));

    let mut graph = Graph::new();
    let t = graph.add_node(Node::new("text", "text").with_text("OWB"));
    let f = graph.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
    let c = graph.add_node(Node::new("count", "count"));
    let s = graph.add_node(Node::new("scan", "scan"));
    graph.connect((t, 0), (f, 0));
    graph.connect((f, 0), (c, 0));
    graph.connect((c, 0), (s, 0));

    let mut plan = graph.compile(&registry).unwrap();
    let first = plan.eval_frame(&FrameCtx::new(0, 400, 48_000.0)).unwrap();
    assert_eq!(COUNTER.with(Cell::get), 1);
    assert_eq!(first.n, 400);

    // A second frame: the static text -> fit -> count chain is a cache hit, the scanner
    // is not (it reads the frame context).
    let second = plan.eval_frame(&FrameCtx::new(1, 400, 48_000.0)).unwrap();
    assert_eq!(
        COUNTER.with(Cell::get),
        1,
        "a static subgraph must not be recomputed"
    );
    assert_eq!(second.index, 1, "the scanner must follow the frame context");
    assert_ne!(first.index, second.index);

    // A param edit invalidates the edited node and everything downstream of it.
    plan.set_params("fit", &[0.2]).unwrap();
    let third = plan.eval_frame(&FrameCtx::new(2, 400, 48_000.0)).unwrap();
    assert_eq!(
        COUNTER.with(Cell::get),
        2,
        "a param change must reach the downstream node"
    );
    assert_ne!(third.xy, second.xy, "the edit changes the drawing");
}

// --------------------------------------------------------------------- rejections

#[test]
fn graph_empty_and_unknown_kind_are_rejected() {
    let empty = Graph::new();
    assert_eq!(
        empty.compile(&builtin()).unwrap_err(),
        GraphError::EmptyGraph
    );

    let mut graph = Graph::new();
    graph.add_node(Node::new("x", "nope"));
    match graph.compile(&builtin()) {
        Err(GraphError::UnknownKind { node, kind }) => {
            assert_eq!((node.as_str(), kind.as_str()), ("x", "nope"));
        }
        other => panic!("expected UnknownKind, got {other:?}"),
    }
}

#[test]
fn graph_duplicate_id_is_rejected() {
    let mut graph = Graph::new();
    graph.add_node(Node::new("same", "text"));
    graph.add_node(Node::new("same", "text"));
    assert_eq!(
        graph.compile(&builtin()).unwrap_err(),
        GraphError::DuplicateId {
            id: "same".to_string()
        }
    );
}

#[test]
fn graph_cycle_is_rejected() {
    let mut graph = Graph::new();
    let a = graph.add_node(Node::new("a", "fit"));
    let b = graph.add_node(Node::new("b", "fit"));
    graph.connect((a, 0), (b, 0));
    graph.connect((b, 0), (a, 0));
    match graph.compile(&builtin()) {
        Err(GraphError::Cycle { nodes }) => {
            assert_eq!(nodes, vec!["a".to_string(), "b".to_string()])
        }
        other => panic!("expected Cycle, got {other:?}"),
    }
}

#[test]
fn graph_self_edge_is_a_cycle() {
    let mut graph = Graph::new();
    let a = graph.add_node(Node::new("a", "fit"));
    graph.connect((a, 0), (a, 0));
    match graph.compile(&builtin()) {
        Err(GraphError::Cycle { nodes }) => assert_eq!(nodes, vec!["a".to_string()]),
        other => panic!("expected Cycle, got {other:?}"),
    }
}

#[test]
fn graph_type_mismatch_is_rejected() {
    // scan emits a Frame; feeding it into a Geo input must not compile.
    let mut graph = text_fit_scan("A", 0.05);
    let again = graph.add_node(Node::new("again", "fit"));
    graph.connect((2, 0), (again, 0));
    match graph.compile(&builtin()) {
        Err(GraphError::TypeMismatch {
            node,
            port,
            expected,
            found,
        }) => {
            assert_eq!(node, "again");
            assert_eq!(port, "geo");
            assert_eq!(expected, PortType::Geo);
            assert_eq!(found, PortType::Frame);
        }
        other => panic!("expected TypeMismatch, got {other:?}"),
    }
}

/// Producer of the `Scalar` channel, used only to prove the type check covers it.
struct ConstScalar;

impl Module for ConstScalar {
    fn name(&self) -> &str {
        "const"
    }

    fn ports(&self) -> &[PortSpec] {
        &[]
    }

    fn output_type(&self) -> PortType {
        PortType::Scalar
    }

    fn eval(&mut self, _ctx: &FrameCtx, _inputs: &[Value], _params: &[f64]) -> Vec<Value> {
        vec![Value::Scalar(0.5)]
    }
}

#[test]
fn graph_scalar_into_a_geo_port_is_rejected() {
    let mut registry = builtin();
    registry.register("const", |_node| Box::new(ConstScalar));

    let mut graph = Graph::new();
    let k = graph.add_node(Node::new("k", "const"));
    let f = graph.add_node(Node::new("f", "fit"));
    graph.connect((k, 0), (f, 0));
    match graph.compile(&registry) {
        Err(GraphError::TypeMismatch {
            expected, found, ..
        }) => {
            assert_eq!(expected, PortType::Geo);
            assert_eq!(found, PortType::Scalar);
        }
        other => panic!("expected TypeMismatch, got {other:?}"),
    }
}

#[test]
fn graph_missing_input_is_rejected() {
    let mut graph = text_fit_scan("A", 0.05);
    graph.edges.retain(|edge| edge.to != (2, 0));
    match graph.compile(&builtin()) {
        Err(GraphError::MissingInput { node, port }) => {
            assert_eq!((node.as_str(), port.as_str()), ("scan", "geo"));
        }
        other => panic!("expected MissingInput, got {other:?}"),
    }
}

#[test]
fn graph_port_and_index_errors_are_rejected() {
    // Port that does not exist on the target.
    let mut graph = text_fit_scan("A", 0.05);
    graph.connect((0, 0), (1, 1));
    match graph.compile(&builtin()) {
        Err(GraphError::PortMissing { node, port }) => {
            assert_eq!((node.as_str(), port), ("fit", 1));
        }
        other => panic!("expected PortMissing, got {other:?}"),
    }

    // Two edges into one port.
    let mut graph = text_fit_scan("A", 0.05);
    graph.connect((2, 0), (1, 0));
    match graph.compile(&builtin()) {
        Err(GraphError::PortOccupied { node, port }) => {
            assert_eq!((node.as_str(), port), ("fit", 0));
        }
        other => panic!("expected PortOccupied, got {other:?}"),
    }

    // Endpoint that is not a node of the graph.
    let mut graph = text_fit_scan("A", 0.05);
    graph.connect((0, 0), (9, 0));
    assert_eq!(
        graph.compile(&builtin()).unwrap_err(),
        GraphError::NodeIndex { index: 9 }
    );

    // Source port other than 0 (v1 modules have one output).
    let mut graph = text_fit_scan("A", 0.05);
    graph.connect((0, 3), (2, 0));
    assert_eq!(
        graph.compile(&builtin()).unwrap_err(),
        GraphError::PortMissing {
            node: "text".to_string(),
            port: 3
        }
    );
}

#[test]
fn graph_params_are_checked_and_clamped() {
    // Too many params for the module.
    let mut graph = text_fit_scan("A", 0.05);
    graph.nodes[2].params = vec![0.0, 0.0, 0.0, 0.0, 2.0, 9.0];
    match graph.compile(&builtin()) {
        Err(GraphError::ParamCount {
            node,
            expected,
            got,
        }) => assert_eq!((node.as_str(), expected, got), ("scan", 5, 6)),
        other => panic!("expected ParamCount, got {other:?}"),
    }

    // Out-of-range and non-finite values resolve to the clamp / the default.
    let mut graph = text_fit_scan("A", 5.0);
    graph.nodes[1].params = vec![5.0];
    let plan = graph.compile(&builtin()).unwrap();
    assert_eq!(plan.params("fit"), Some(&[0.5][..]));

    graph.nodes[1].params = vec![f64::NAN];
    let plan = graph.compile(&builtin()).unwrap();
    assert_eq!(plan.params("fit"), Some(&[0.08][..]));

    // A short param list means "defaults for the rest".
    graph.nodes[1].params = Vec::new();
    let plan = graph.compile(&builtin()).unwrap();
    assert_eq!(plan.params("fit"), Some(&[0.08][..]));
}

#[test]
fn graph_geo_sink_has_no_frame() {
    let mut graph = Graph::new();
    let t = graph.add_node(Node::new("text", "text").with_text("A"));
    let f = graph.add_node(Node::new("fit", "fit"));
    graph.connect((t, 0), (f, 0));
    let mut plan = graph.compile(&builtin()).unwrap();
    assert_eq!(plan.sink(), "fit");
    assert_eq!(
        plan.eval_frame(&ctx_at(0)).unwrap_err(),
        GraphError::NoFrame {
            node: "fit".to_string()
        }
    );
}

// -------------------------------------------------------------------- serde / json

#[test]
fn graph_json_round_trip() {
    let graph = text_fit_scan("OWB", 0.08);
    let json = graph.to_json().expect("serialises");
    assert!(
        json.contains("\"from\":[0,0]") && json.contains("\"to\":[1,0]"),
        "edges serialise as (node, port) pairs: {json}"
    );
    assert!(
        json.contains("\"text\":\"OWB\""),
        "the text channel: {json}"
    );

    let parsed = Graph::from_json(&json).expect("deserialises");
    assert_eq!(parsed, graph);

    // The round-tripped graph compiles to the same frame.
    let mut original_plan = graph.compile(&builtin()).unwrap();
    let mut parsed_plan = parsed.compile(&builtin()).unwrap();
    assert_eq!(
        original_plan.eval_frame(&ctx_at(0)).unwrap(),
        parsed_plan.eval_frame(&ctx_at(0)).unwrap()
    );

    // Pretty form round-trips too, and malformed JSON is an error, not a panic.
    let pretty = graph.to_json_pretty().unwrap();
    assert_eq!(Graph::from_json(&pretty).unwrap(), graph);
    assert!(matches!(
        Graph::from_json("{ not json"),
        Err(GraphError::Json(_))
    ));
}

// ------------------------------------------------------------------------- scenes

#[test]
fn scene_capture_apply_and_plan_recall() {
    let mut graph = text_fit_scan("OWB", 0.08);
    let tight = Scene::capture("tight", &graph);
    assert_eq!(tight.name, "tight");
    assert_eq!(tight.params.len(), 3);
    assert_eq!(tight.get("fit"), Some(&vec![0.08]));

    // Edit the graph: a different drawing.
    graph.nodes[1].params = vec![0.3];
    let mut plan = graph.compile(&builtin()).unwrap();
    let wide = plan.eval_frame(&ctx_at(0)).unwrap();

    // Recall into the plan: no recompile, and the frame matches a never-edited graph.
    assert_eq!(tight.apply_to_plan(&mut plan).unwrap(), 3);
    let recalled = plan.eval_frame(&ctx_at(0)).unwrap();
    let reference = text_fit_scan("OWB", 0.08)
        .compile(&builtin())
        .unwrap()
        .eval_frame(&ctx_at(0))
        .unwrap();
    assert_eq!(recalled, reference);
    assert_ne!(wide, recalled, "the two scenes render differently");

    // Recall into the graph: writes the params back.
    assert_eq!(tight.apply(&mut graph).unwrap(), 3);
    assert_eq!(graph.nodes[1].params, vec![0.08]);

    // A scene from another graph is a mistake, and it changes nothing.
    let mut foreign = Scene::new("foreign");
    foreign.params.insert("nope".to_string(), vec![1.0]);
    assert_eq!(
        foreign.apply(&mut graph).unwrap_err(),
        GraphError::UnknownSceneNode {
            scene: "foreign".to_string(),
            node: "nope".to_string(),
        }
    );
    assert_eq!(graph.nodes[1].params, vec![0.08]);
    let mut plan = graph.compile(&builtin()).unwrap();
    assert_eq!(
        foreign.apply_to_plan(&mut plan).unwrap_err(),
        GraphError::UnknownSceneNode {
            scene: "foreign".to_string(),
            node: "nope".to_string(),
        }
    );

    // Scene JSON round-trip.
    let json = tight.to_json().unwrap();
    assert_eq!(Scene::from_json(&json).unwrap(), tight);
    assert!(matches!(
        Scene::from_json("[1,2]"),
        Err(GraphError::Json(_))
    ));
}

// ------------------------------------------------------------------------ modules

#[test]
fn registry_describes_the_builtin_catalogue() {
    let registry = builtin();
    assert_eq!(
        registry.kinds(),
        vec![
            "text",
            "fit",
            "transform",
            // project: the camera, the last pre-scan step of the 3D stack (§4.2).
            "project",
            "resample",
            "merge",
            "morph",
            "scan",
            // graph-nodes: importers, warps, hatch, group select.
            "import-svg",
            "import-dxf",
            "import-gcode",
            "import-mesh",
            "import-raster",
            "import-csv",
            "import-parametric",
            "warp-bend",
            "warp-twist",
            "warp-taper",
            "warp-spherize",
            "hatch",
            "select-group",
            // reflect: GUI text graphs flip y-up geometry into the scope frame.
            "reflect"
        ]
    );

    let text = registry.describe("text").unwrap();
    assert!(text.ports.is_empty());
    assert_eq!(text.output, PortType::Geo);
    assert!(!text.frame_dependent);
    assert_eq!(text.params.len(), 1);
    assert_eq!(text.params[0].name, "height");

    let scan = registry.describe("scan").unwrap();
    assert_eq!(scan.output, PortType::Frame);
    assert!(scan.frame_dependent);
    assert_eq!(scan.ports, vec![PortSpec::new("geo", PortType::Geo)]);
    assert_eq!(
        scan.params.iter().map(|p| p.name).collect::<Vec<_>>(),
        vec!["n", "order", "allocation", "blanking", "blank_samples"]
    );

    assert_eq!(registry.describe("merge").unwrap().ports.len(), 2);
    assert_eq!(registry.describe("morph").unwrap().params.len(), 2);

    // Every built-in has a sane spec and can be instantiated.
    for kind in registry.kinds() {
        let desc = registry.describe(kind).unwrap();
        assert!(desc.ports.iter().all(|p| !p.name.is_empty()), "{kind}");
        for spec in &desc.params {
            assert!(!spec.name.is_empty(), "{kind}");
            assert!(spec.min.is_finite() && spec.max.is_finite(), "{kind}");
            assert!(
                spec.min.min(spec.max) <= spec.default && spec.default <= spec.min.max(spec.max),
                "{kind}: {spec:?}"
            );
        }
        assert!(
            registry.build(&Node::new("probe", kind)).is_some(),
            "{kind}"
        );
    }

    assert!(registry.describe("nope").is_none());
    assert!(registry.build(&Node::new("n", "nope")).is_none());
    assert!(Registry::empty().kinds().is_empty());
    assert_eq!(Registry::default().kinds(), registry.kinds());
}

// --------------------------------------------------- registry parity

/// Every module parameter must resolve to an `owb-params` registry entry with the same
/// class (`docs/live-design.md` §4/§4.1), so a knob can never exist without a registry id.
/// The one number that still differs is named, documented and pinned inside the test —
/// it is a later task's to close and must not move here.
#[test]
fn modules_every_param_matches_its_registry_entry() {
    // The one documented exception, by name: a later task's to close, and neither
    // number may move before then — the assertions below pin both sides.
    //
    // `morph.t`: the registry default is 0 (§4.3: t = 0 is "no morph", byte-identical to
    // an oscillation without a `morph` block) while the graph node still defaults to 0.5;
    // S2b-06 moves the node default. The 0..1 range is shared.
    //
    // (`transform.sx` / `.sy` left this list in S2b-01: the module's signed -8..8 range
    // now equals the registry's D22 range, so they fall through to the exact check.)
    const MORPH_DEFAULT_EXCEPTION: [(&str, &str); 1] = [("morph", "t")];

    // The node-only parameters, by name: they have no `owb-params` registry id because they
    // are not host knobs at all. `project`'s raw view vectors are the case D16 decides —
    // "raw `eye`/`target`/`up` live only in the `project` node and the developer drawer's
    // Advanced block" — so the six orbit params (`mode`, `ortho_h`, `fov`, `yaw`, `pitch`,
    // `dist` -> `cam.*`) are mapped and these ten are skipped, deliberately and by name.
    // The list is pinned both ways below: every entry must name a live node parameter, and
    // it must be the complete set of that kind's unmapped params.
    const NODE_ONLY_PARAMS: [(&str, &str); 10] = [
        ("project", "target_x"),
        ("project", "target_y"),
        ("project", "target_z"),
        ("project", "use_raw"),
        ("project", "eye_x"),
        ("project", "eye_y"),
        ("project", "eye_z"),
        ("project", "up_x"),
        ("project", "up_y"),
        ("project", "up_z"),
    ];

    let graph_registry = builtin();
    let params_registry = owb_params::table::registry();

    for kind in graph_registry.kinds() {
        let desc = graph_registry
            .describe(kind)
            .unwrap_or_else(|| panic!("{kind}: registered but not describable"));
        for spec in &desc.params {
            // Node-only: no registry id and no host knob (D16). The class is still
            // checked — every one of them feeds the pre-scan signal.
            if NODE_ONLY_PARAMS.contains(&(kind, spec.name)) {
                assert_eq!(
                    spec.class,
                    owb_params::ParamClass::Signal,
                    "{kind}.{}: a node-only camera vector is signal class",
                    spec.name
                );
                continue;
            }
            let id = crate::modules::registry_id(kind, spec.name).unwrap_or_else(|| {
                panic!(
                    "{kind}.{}: no owb-params registry id (add it to PARAM_REGISTRY_IDS)",
                    spec.name
                )
            });
            let entry = params_registry.get(id).unwrap_or_else(|| {
                panic!(
                    "{kind}.{} -> {id}: no such parameter in the owb-params table",
                    spec.name
                )
            });

            assert_eq!(
                spec.class, entry.class,
                "{kind}.{} -> {id}: module class {:?} != registry class {:?}",
                spec.name, spec.class, entry.class
            );

            if MORPH_DEFAULT_EXCEPTION.contains(&(kind, spec.name)) {
                // The §4.3 default lands in S2b-06; the range already agrees.
                assert_eq!(
                    (spec.min, spec.max),
                    (entry.min, entry.max),
                    "{kind}.t: the module range must equal the registry range"
                );
                assert_eq!(
                    spec.default, 0.5,
                    "{kind}.t: the module default must not move before S2b-06"
                );
                assert_eq!(
                    entry.default, 0.0,
                    "{kind}.t -> {id}: expected the §4.3 \"no morph\" default"
                );
            } else {
                assert_eq!(
                    (spec.min, spec.max, spec.default),
                    (entry.min, entry.max, entry.default),
                    "{kind}.{} -> {id}: numbers differ from the registry",
                    spec.name
                );
            }
        }
    }

    // The mapping cannot rot the other way either: every row names a live kind, a live
    // parameter of that kind, and a registry entry that exists.
    for &(kind, param, id) in crate::modules::PARAM_REGISTRY_IDS {
        let desc = graph_registry
            .describe(kind)
            .unwrap_or_else(|| panic!("PARAM_REGISTRY_IDS names unknown kind {kind:?}"));
        assert!(
            desc.params.iter().any(|p| p.name == param),
            "{kind}.{param} is in PARAM_REGISTRY_IDS but not in the kind's params"
        );
        assert!(
            params_registry.get(id).is_some(),
            "{kind}.{param} -> {id} is not in the owb-params table"
        );
    }

    // ... and the node-only skip list cannot rot either: every entry names a live kind and
    // a live parameter of it, has no registry row, and the list is the *complete* set of
    // the unmapped params of every kind it touches — a new node-only param must be added
    // here on purpose, not fall through the parity check by accident.
    for &(kind, param) in &NODE_ONLY_PARAMS {
        let desc = graph_registry
            .describe(kind)
            .unwrap_or_else(|| panic!("NODE_ONLY_PARAMS names unknown kind {kind:?}"));
        assert!(
            desc.params.iter().any(|p| p.name == param),
            "{kind}.{param} is in NODE_ONLY_PARAMS but not in the kind's params"
        );
        assert!(
            crate::modules::registry_id(kind, param).is_none(),
            "{kind}.{param} is listed as node-only but has a PARAM_REGISTRY_IDS row"
        );
    }
    for kind in graph_registry.kinds() {
        let desc = graph_registry.describe(kind).unwrap();
        let unmapped = desc
            .params
            .iter()
            .filter(|p| crate::modules::registry_id(kind, p.name).is_none())
            .count();
        let skipped = desc
            .params
            .iter()
            .filter(|p| NODE_ONLY_PARAMS.contains(&(kind, p.name)))
            .count();
        assert_eq!(
            unmapped, skipped,
            "{kind}: {unmapped} params have no registry id but only {skipped} are documented node-only"
        );
    }

    // The camera node itself: exactly the six `cam.*` orbit params are mapped, the ten raw
    // view vectors are the documented skip, and nothing else is unmapped.
    let project = graph_registry
        .describe("project")
        .expect("project is registered");
    let mapped: Vec<&str> = project
        .params
        .iter()
        .map(|p| p.name)
        .filter(|name| crate::modules::registry_id("project", name).is_some())
        .collect();
    assert_eq!(
        mapped,
        vec!["mode", "ortho_h", "fov", "yaw", "pitch", "dist"],
        "the camera's registry row is `cam.mode/ortho_h/fov/yaw/pitch/dist`, in order"
    );
    assert_eq!(
        project.params.len(),
        mapped.len() + NODE_ONLY_PARAMS.len(),
        "every project param is either a `cam.*` knob or a documented node-only vector"
    );
}

/// Every point of `geo`, stroke by stroke, in order.
fn geo_points(geo: &Geo) -> Vec<[f64; 3]> {
    geo.strokes
        .iter()
        .flat_map(|s| s.pts.iter().copied())
        .collect()
}

/// A shape with both flat (z = 0) and genuinely 3D points, so a stack that quietly drops
/// `z` cannot pass.
fn test_shape() -> Geo {
    let mut builder = GeoBuilder::new();
    builder.polyline(
        &[(0.0, 0.0), (1.0, 0.5), (-0.75, 1.25), (0.5, -1.0)],
        1.0,
        0,
    );
    builder.stroke(vec![[0.25, -0.5, 0.125], [-1.0, 2.0, -0.25]], 0.5, 1);
    builder.build()
}

/// The flat (z = 0) shape a 2D source produces — the edge-on cases need every point flat.
fn flat_shape() -> Geo {
    let mut builder = GeoBuilder::new();
    builder.polyline(
        &[(0.0, 0.0), (1.0, 0.5), (-0.75, 1.25), (0.5, -1.0)],
        1.0,
        0,
    );
    builder.build()
}

/// The pre-S2b-01 `transform` eval, verbatim: `T(tx, ty) · Rz(rot_deg) · S(sx, sy, 1)`.
fn legacy_2d_matrix(tx: f64, ty: f64, rot_deg: f64, sx: f64, sy: f64) -> owb_geom::transform::Mat4 {
    owb_geom::transform::mul(
        &owb_geom::transform::translate([tx, ty, 0.0]),
        &owb_geom::transform::mul(
            &owb_geom::transform::rotate_axis([0.0, 0.0, 1.0], rot_deg.to_radians()),
            &owb_geom::transform::scale([sx, sy, 1.0]),
        ),
    )
}

/// S2b-01 golden: a node carrying the old five params must render exactly as the old 2D
/// eval did — **bit for bit**, not within a tolerance. The seven 3D params default to the
/// exact identity (`tz = 0`, `rx = ry = 0`, `sz = 1`, shears `0`), so no rounding may creep
/// into the matrix, the points or the scanned frame.
#[test]
fn transform_legacy_five_param_node_is_bit_identical() {
    let geo = test_shape();

    // Old-file settings: identity, a quarter turn with an offset, fractional and
    // negative-free extremes.
    let cases = [
        [0.0, 0.0, 0.0, 1.0, 1.0],
        [0.25, -0.5, 90.0, 2.0, 2.0],
        [-1.125, 0.375, -33.3, 0.5, 1.75],
        [3.0, -2.0, 1234.5, 0.01, 8.0],
    ];

    let mut module = TransformModule;
    let scan = ScanParams::new(64, 96_000.0);
    for case in cases {
        let got = module.eval(&ctx_at(0), &[Value::Geo(geo.clone())], &case);
        let got = got[0].as_geo().unwrap();
        let want = owb_geom::transform::apply(
            &geo,
            &legacy_2d_matrix(case[0], case[1], case[2], case[3], case[4]),
        );

        assert_eq!(got.strokes.len(), want.strokes.len());
        for (a, b) in got.strokes.iter().zip(want.strokes.iter()) {
            assert_eq!(a.pts.len(), b.pts.len());
            for (pa, pb) in a.pts.iter().zip(b.pts.iter()) {
                for k in 0..3 {
                    assert_eq!(
                        pa[k].to_bits(),
                        pb[k].to_bits(),
                        "legacy params {case:?}: {pa:?} != {pb:?} at component {k}"
                    );
                }
            }
        }

        // ... and the rendered frame is byte-identical too (the golden the brief names).
        let direct = scan_frame(&want, &scan, 0, 0);
        let through = scan_frame(got, &scan, 0, 0);
        assert_eq!(through.xy, direct.xy, "legacy params {case:?}: xy");
        assert_eq!(through.z, direct.z, "legacy params {case:?}: z");
    }
}

#[test]
fn transform_defaults_are_a_neutral_identity() {
    // All twelve params at their defaults: the points come back untouched (bit for bit),
    // which pins every default and proves the 3D factors are the exact identity.
    let geo = test_shape();
    let defaults: Vec<f64> = TransformModule.params().iter().map(|p| p.default).collect();
    assert_eq!(defaults.len(), 12);

    let mut module = TransformModule;
    let out = module.eval(&ctx_at(0), &[Value::Geo(geo.clone())], &defaults);
    let out = out[0].as_geo().unwrap();
    for (before, after) in geo_points(&geo).iter().zip(geo_points(out).iter()) {
        for k in 0..3 {
            assert_eq!(
                after[k].to_bits(),
                before[k].to_bits(),
                "{after:?} vs {before:?}"
            );
        }
    }
}

#[test]
fn transform_rotation_about_x_collapses_a_flat_shape_to_a_line() {
    // 90° about X maps (x, y, 0) -> (x, ~0, y): the flat shape is seen edge-on, so the
    // signal's y collapses (to the cosine residue) and z carries the old y.
    let geo = flat_shape();
    let mut module = TransformModule;
    let params = [0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 90.0, 0.0, 1.0, 0.0, 0.0, 0.0];
    let out = module.eval(&ctx_at(0), &[Value::Geo(geo.clone())], &params);
    let out = out[0].as_geo().unwrap();

    let before = geo_points(&geo);
    let after = geo_points(out);
    assert_eq!(before.len(), after.len());
    for (p, q) in before.iter().zip(after.iter()) {
        assert!(q[1].abs() <= 1e-12, "y must collapse, got {q:?} from {p:?}");
        assert!(
            (q[2] - p[1]).abs() <= 1e-12,
            "z must carry the old y: {q:?} from {p:?}"
        );
        assert!(
            (q[0] - p[0]).abs() <= 1e-12,
            "x must survive: {q:?} from {p:?}"
        );
    }
    // Not a no-op: flat points really do leave z = 0.
    assert!(
        after.iter().any(|p| p[2].abs() > 0.5),
        "the shape must tilt"
    );
}

#[test]
fn transform_rotation_about_y_collapses_a_flat_shape_to_a_line() {
    // 90° about Y maps (x, y, 0) -> (~0, y, -x).
    let geo = flat_shape();
    let mut module = TransformModule;
    let params = [0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 90.0, 1.0, 0.0, 0.0, 0.0];
    let out = module.eval(&ctx_at(0), &[Value::Geo(geo.clone())], &params);
    let out = out[0].as_geo().unwrap();

    let before = geo_points(&geo);
    let after = geo_points(out);
    for (p, q) in before.iter().zip(after.iter()) {
        assert!(q[0].abs() <= 1e-12, "x must collapse, got {q:?} from {p:?}");
        assert!(
            (q[1] - p[1]).abs() <= 1e-12,
            "y must survive: {q:?} from {p:?}"
        );
        assert!(
            (q[2] + p[0]).abs() <= 1e-12,
            "z must carry minus the old x: {q:?} from {p:?}"
        );
    }
    assert!(
        after.iter().any(|p| p[2].abs() > 0.5),
        "the shape must tilt"
    );
}

#[test]
fn transform_tz_translates_z_and_leaves_xy_alone() {
    // tz = 0.5 is a pure z translation: x and y stay bit-identical, z shifts exactly.
    let geo = test_shape();
    let mut module = TransformModule;
    let params = [0.0, 0.0, 0.0, 1.0, 1.0, 0.5, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0];
    let out = module.eval(&ctx_at(0), &[Value::Geo(geo.clone())], &params);
    let out = out[0].as_geo().unwrap();

    for (p, q) in geo_points(&geo).iter().zip(geo_points(out).iter()) {
        assert_eq!(q[0].to_bits(), p[0].to_bits(), "x must not move");
        assert_eq!(q[1].to_bits(), p[1].to_bits(), "y must not move");
        assert_eq!(q[2], p[2] + 0.5, "z must shift by exactly tz");
    }
}

#[test]
fn transform_shear_offsets_the_cross_axis() {
    // sh_xy: x += sh_xy·y, sh_xz: x += sh_xz·z, sh_yz: y += sh_yz·z; z untouched.
    let geo = test_shape();
    let mut module = TransformModule;
    let params = [
        0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.5, -0.25, 0.75,
    ];
    let out = module.eval(&ctx_at(0), &[Value::Geo(geo.clone())], &params);
    let out = out[0].as_geo().unwrap();

    for (p, q) in geo_points(&geo).iter().zip(geo_points(out).iter()) {
        let want_x = p[0] + 0.5 * p[1] - 0.25 * p[2];
        let want_y = p[1] + 0.75 * p[2];
        assert!((q[0] - want_x).abs() <= 1e-12, "x shear: {q:?} from {p:?}");
        assert!((q[1] - want_y).abs() <= 1e-12, "y shear: {q:?} from {p:?}");
        assert!((q[2] - p[2]).abs() <= 1e-12, "z must not move: {q:?}");
    }
}

#[test]
fn transform_negative_sx_mirrors_x() {
    // D22: mirror = signed scale. sx = -1 negates x, leaves y and z untouched.
    let geo = test_shape();
    let mut module = TransformModule;
    let params = [0.0, 0.0, 0.0, -1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0];
    let out = module.eval(&ctx_at(0), &[Value::Geo(geo.clone())], &params);
    let out = out[0].as_geo().unwrap();

    let before = geo_points(&geo);
    let after = geo_points(out);
    for (p, q) in before.iter().zip(after.iter()) {
        // Exact, no tolerance. (`-0.0 == 0.0` here: the matrix sum normalises a signed
        // zero to +0.0, exactly as the legacy eval did.)
        assert_eq!(q[0], -p[0], "x must be mirrored, got {q:?} from {p:?}");
        assert_eq!(q[1].to_bits(), p[1].to_bits(), "y must not move");
        assert_eq!(q[2].to_bits(), p[2].to_bits(), "z must not move");
        if p[0] != 0.0 {
            assert_eq!(q[0].to_bits(), (-p[0]).to_bits(), "x must flip bit for bit");
        }
    }
    assert!(
        before.iter().any(|p| p[0].abs() > 0.5),
        "the shape must be wider than 0"
    );

    // Through the graph the signed value survives `ParamSpec::resolve` — it used to clamp
    // to the old 0.01..8 range, so a negative scale could never reach the matrix.
    let mut graph = Graph::new();
    let text = graph.add_node(Node::new("text", "text").with_text("L"));
    let fit = graph.add_node(Node::new("fit", "fit"));
    let xf =
        graph.add_node(Node::new("xf", "transform").with_params(vec![0.0, 0.0, 0.0, -2.0, 1.0]));
    graph.connect((text, 0), (fit, 0));
    graph.connect((fit, 0), (xf, 0));
    let mut plan = graph.compile(&builtin()).expect("the graph compiles");
    let ctx = ctx_at(0);
    assert!(plan.eval_node(&ctx, "xf").is_some());
    let mirrored = plan
        .node_value("xf")
        .and_then(Value::as_geo)
        .unwrap()
        .clone();
    plan.eval_node(&ctx, "fit");
    let fitted = plan
        .node_value("fit")
        .and_then(Value::as_geo)
        .unwrap()
        .clone();
    assert_eq!(geo_points(&mirrored).len(), geo_points(&fitted).len());
    for (p, q) in geo_points(&fitted).iter().zip(geo_points(&mirrored).iter()) {
        assert!(
            (q[0] + 2.0 * p[0]).abs() <= 1e-12,
            "sx = -2 must double-mirror"
        );
        assert!((q[1] - p[1]).abs() <= 1e-12, "sy = 1 must not move y");
    }
}

#[test]
fn transform_module_matches_the_geom_op() {
    let mut builder = GeoBuilder::new();
    builder.polyline(&[(0.0, 0.0), (1.0, 0.5), (2.0, -1.0)], 1.0, 0);
    let geo = builder.build();

    let mut module = TransformModule;
    let out = module.eval(
        &ctx_at(0),
        &[Value::Geo(geo.clone())],
        &[0.25, -0.5, 90.0, 2.0, 2.0],
    );

    // T(tx, ty) . Rz(90 deg) . S(2, 2) — the module documents this order.
    let matrix = owb_geom::transform::mul(
        &owb_geom::transform::translate([0.25, -0.5, 0.0]),
        &owb_geom::transform::mul(
            &owb_geom::transform::rotate_axis([0.0, 0.0, 1.0], 90.0_f64.to_radians()),
            &owb_geom::transform::scale([2.0, 2.0, 1.0]),
        ),
    );
    let expected = owb_geom::transform::apply(&geo, &matrix);

    assert_eq!(out.len(), 1);
    assert_eq!(out[0].as_geo().unwrap(), &expected);
    // Unusable input is empty geometry, not a panic.
    let none = module.eval(&ctx_at(0), &[], &[]);
    assert!(none[0].as_geo().unwrap().is_empty());
}

#[test]
fn merge_and_morph_modules_compose() {
    // merge: unique ids in the result, order preserved.
    let mut a_builder = GeoBuilder::new();
    a_builder.stroke(vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]], 1.0, 0);
    a_builder.stroke(vec![[0.0, 1.0, 0.0], [1.0, 1.0, 0.0]], 1.0, 0);
    let a = a_builder.build();
    let mut b_builder = GeoBuilder::new();
    b_builder.stroke(vec![[2.0, 0.0, 0.0], [3.0, 0.0, 0.0]], 0.5, 1);
    let b = b_builder.build();

    let mut merge = MergeModule;
    let merged = merge.eval(&ctx_at(0), &[Value::Geo(a.clone()), Value::Geo(b)], &[]);
    let merged = merged[0].as_geo().unwrap();
    assert_eq!(merged.strokes.len(), 3);
    assert_eq!(merged.version, a.version + 1);
    let mut ids: Vec<u32> = merged.strokes.iter().map(|s| s.id.0).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 3, "merged ids must stay unique");
    assert_eq!(merged.strokes[2].weight, 0.5);
    assert_eq!(merged.strokes[2].group, 1);

    // morph through a graph: t = 0 draws `a`'s shape, and a frozen morph is memoised.
    let mut graph = Graph::new();
    let na = graph.add_node(Node::new("a", "text").with_text("AB"));
    let nb = graph.add_node(Node::new("b", "text").with_text("CD"));
    let m = graph.add_node(Node::new("m", "morph").with_params(vec![0.0, 1.0]));
    let s = graph.add_node(Node::new("s", "scan"));
    graph.connect((na, 0), (m, 0));
    graph.connect((nb, 0), (m, 1));
    graph.connect((m, 0), (s, 0));

    let mut plan = graph.compile(&builtin()).unwrap();
    let first = plan.eval_frame(&ctx_at(0)).unwrap();
    let second = plan.eval_frame(&ctx_at(1)).unwrap();
    assert_eq!(first.n, 1600);
    assert!(
        first.xy.iter().any(|&v| v != 0.0),
        "the morph draws something"
    );
    assert_eq!(first.xy, second.xy, "a frozen morph redraws the same shape");
    assert_ne!(first.index, second.index);
}

#[test]
fn reflect_is_builtin_and_flips_y() {
    // A GUI-exported graph carries a `reflect` node after `text` (Hershey is y-up);
    // `owb-project` compiles against `Registry::builtin`, so the kind must live there.
    let mut graph = Graph::new();
    let t = graph.add_node(Node::new("text", "text").with_text("L"));
    let r = graph.add_node(Node::new("reflect", "reflect"));
    let s = graph.add_node(Node::new("scan", "scan"));
    graph.connect((t, 0), (r, 0));
    graph.connect((r, 0), (s, 0));
    let mut plan = graph
        .compile(&builtin())
        .expect("reflect is a built-in kind");
    let frame = plan.eval_frame(&ctx_at(0)).unwrap();
    assert!(
        frame.xy.iter().any(|&v| v != 0.0),
        "the reflected text draws"
    );

    // Geometry: y is negated point for point, x and z untouched.
    let mut g2 = Graph::new();
    let t2 = g2.add_node(Node::new("text", "text").with_text("L"));
    let r2 = g2.add_node(Node::new("reflect", "reflect"));
    g2.connect((t2, 0), (r2, 0));
    let mut p2 = g2.compile(&builtin()).unwrap();
    let ctx = ctx_at(0);
    assert!(p2.eval_node(&ctx, "reflect").is_some());
    let refl = p2
        .node_value("reflect")
        .and_then(Value::as_geo)
        .unwrap()
        .clone();
    p2.eval_node(&ctx, "text");
    let orig = p2
        .node_value("text")
        .and_then(Value::as_geo)
        .unwrap()
        .clone();
    assert_eq!(refl.strokes.len(), orig.strokes.len());
    assert!(!orig.strokes.is_empty());
    for (a, b) in orig.strokes.iter().zip(refl.strokes.iter()) {
        assert_eq!(a.pts.len(), b.pts.len());
        for (pa, pb) in a.pts.iter().zip(b.pts.iter()) {
            assert_eq!(pa[0], pb[0]);
            assert_eq!(pa[1], -pb[1]);
            assert_eq!(pa[2], pb[2]);
        }
    }
}

// ------------------------------------------------------- camera (S2b-02, §4.2)

/// `text -> fit -> [project] -> scan`: `Some(params)` inserts the camera node between the
/// fit and the scan, `None` is the same plan without it.
fn camera_chain(params: Option<Vec<f64>>) -> Graph {
    let mut graph = Graph::new();
    let text = graph.add_node(Node::new("text", "text").with_text("OWB"));
    let fit = graph.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
    graph.connect((text, 0), (fit, 0));
    let source = match params {
        Some(params) => {
            let camera = graph.add_node(Node::new("camera", "project").with_params(params));
            graph.connect((fit, 0), (camera, 0));
            camera
        }
        None => fit,
    };
    let scan = graph.add_node(Node::new("scan", "scan"));
    graph.connect((source, 0), (scan, 0));
    graph
}

/// The `project` node's params at their defaults, in declaration order — read from the
/// registry's own description, so the test cannot drift from the node.
fn project_defaults() -> Vec<f64> {
    builtin()
        .describe("project")
        .expect("project is registered")
        .params
        .iter()
        .map(|p| p.default)
        .collect()
}

/// `Frame: PartialEq` compares `f32` by value, where `0.0 == -0.0`; "byte-identical" is
/// stronger than that, so compare the sample bits.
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

/// Same value bit for bit, except that a zero may come back as the other zero: the
/// projection sums three products per component and IEEE says `0.0 + -0.0 = +0.0`.
fn assert_same_component(got: f64, want: f64, what: &str) {
    if want == 0.0 {
        assert_eq!(got, want, "{what}: {got} != {want}");
    } else {
        assert_eq!(got.to_bits(), want.to_bits(), "{what}: {got} != {want}");
    }
}

/// §4.2 identity contract: a plan with an identity `project` node (`ortho`, `ortho_h = 1`,
/// the remaining defaults) renders **byte-identically** to the same plan without it.
///
/// Three shapes of the same node are checked: every default spelled out, only the six
/// `cam.*` params a host would write, and a node carrying no params at all (the specs fill
/// them in). Each must leave the frame and the pre-scan geometry alone.
#[test]
fn project_identity_camera_renders_byte_identically() {
    let ctx = ctx_at(0);
    let mut plain = camera_chain(None)
        .compile(&builtin())
        .expect("the camera-less graph compiles");
    let without = plain
        .eval_frame(&ctx)
        .expect("the camera-less plan renders");
    assert!(
        without.xy.iter().any(|&v| v != 0.0),
        "the fixture draws something"
    );

    let defaults = project_defaults();
    assert_eq!(defaults.len(), 16, "the camera's param count");
    for params in [
        defaults.clone(),
        defaults[..6].to_vec(), // only the `cam.*` row: the rest resolves from defaults
        Vec::new(),             // no params at all
    ] {
        let mut plan = camera_chain(Some(params.clone()))
            .compile(&builtin())
            .expect("the camera graph compiles");
        let with = plan.eval_frame(&ctx).expect("the camera plan renders");
        assert_frames_bit_identical(&with, &without, &format!("project params {params:?}"));

        // The geometry half, read before the scan: stroke identity survives, x and y keep
        // their bits, z is written as +0 (the fixture is flat) — only `version` moves,
        // one bump, exactly like any other op.
        let projected = plan
            .node_value("camera")
            .and_then(Value::as_geo)
            .expect("the camera left a geometry value")
            .clone();
        let fitted = plan
            .node_value("fit")
            .and_then(Value::as_geo)
            .expect("fit left a geometry value")
            .clone();
        assert!(!fitted.strokes.is_empty());
        assert_eq!(projected.strokes.len(), fitted.strokes.len());
        assert_eq!(projected.version, fitted.version + 1, "one op, one bump");
        for (a, b) in fitted.strokes.iter().zip(&projected.strokes) {
            assert_eq!(
                (a.id, a.weight, a.group, a.closed),
                (b.id, b.weight, b.group, b.closed),
                "stroke identity must survive the projection"
            );
            assert_eq!(
                a.pts.len(),
                b.pts.len(),
                "the identity camera drops no point"
            );
            for (p, q) in a.pts.iter().zip(&b.pts) {
                assert_eq!(p[2], 0.0, "the fixture is flat");
                assert_same_component(
                    q[0],
                    p[0],
                    &format!("identity camera: x moved ({p:?} -> {q:?})"),
                );
                assert_same_component(
                    q[1],
                    p[1],
                    &format!("identity camera: y moved ({p:?} -> {q:?})"),
                );
                assert_eq!(q[2], 0.0, "the projection writes z = 0");
            }
        }
    }
}

/// §4.2 orbit: the eye the orbit params compute, fed back through the raw override, must
/// project **exactly** what the orbit does — the raw form is the same camera, not an
/// approximation of it. A changed yaw must also really change the picture, so the orbit is
/// not a no-op.
#[test]
fn project_orbit_equals_the_equivalent_raw_vectors() {
    let geo = test_shape(); // 3D points included: the depth is part of the comparison
    let ctx = ctx_at(0);
    let mut module = crate::modules::ProjectModule;
    let projected = |params: &[f64], module: &mut crate::modules::ProjectModule| {
        module.eval(&ctx, &[Value::Geo(geo.clone())], params)[0]
            .as_geo()
            .expect("project emits geometry")
            .clone()
    };

    let (yaw, pitch, dist) = (30.0, 20.0, 3.0);
    let target = [0.25, -0.5, 0.75];
    let eye = crate::modules::orbit_eye(target, yaw, pitch, dist);

    // `cam.*` params in declaration order: mode, ortho_h, fov, yaw, pitch, dist, target xyz,
    // use_raw, eye xyz, up xyz.
    let orbit = vec![
        0.0, 1.0, 50.0, yaw, pitch, dist, target[0], target[1], target[2], 0.0, 0.0, 0.0, 5.0, 0.0,
        1.0, 0.0,
    ];
    let raw = vec![
        0.0, 1.0, 50.0, 0.0, 0.0, 5.0, target[0], target[1], target[2], 1.0, eye[0], eye[1],
        eye[2], 0.0, 1.0, 0.0,
    ];
    let from_orbit = projected(&orbit, &mut module);
    let from_raw = projected(&raw, &mut module);
    assert_eq!(
        from_orbit, from_raw,
        "the orbit and its raw eye must be the same camera"
    );
    for (a, b) in from_orbit
        .strokes
        .iter()
        .flat_map(|s| s.pts.iter())
        .zip(from_raw.strokes.iter().flat_map(|s| s.pts.iter()))
    {
        assert_eq!(a[0].to_bits(), b[0].to_bits());
        assert_eq!(a[1].to_bits(), b[1].to_bits());
    }

    // ... and the orbit is not the identity: yaw 30° really poses the shape.
    let identity = projected(&project_defaults(), &mut module);
    assert_ne!(
        from_orbit, identity,
        "a posed camera must change the picture"
    );
    assert_eq!(
        from_orbit.strokes[0].pts.len(),
        identity.strokes[0].pts.len(),
        "no point is lost in front of the camera"
    );
}

// ------------------------------------------------- offset-Y regression (app-01)

/// `xform.ty` is a pure translation through the whole pre-scan stack (`text -> reflect ->
/// fit -> transform -> scan`): `ty = 0.4` shifts the frame's ink by +0.4 in y and leaves
/// both bounding-box extents untouched — no scale, rotation or shear sneaks in. Pins the
/// 12-param transform module contract independently of the Rack's graph builder.
#[test]
fn xform_ty_params_is_a_pure_translation() {
    let params = |ty: f64| {
        let mut graph = Graph::new();
        let text = graph.add_node(Node::new("text", "text").with_text("OWB"));
        let reflect = graph.add_node(Node::new("reflect", "reflect"));
        let fit = graph.add_node(Node::new("fit", "fit"));
        let xform = graph.add_node(Node::new("xform", "transform").with_params(vec![
            0.0, ty, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0,
        ]));
        let scan = graph.add_node(Node::new("scan", "scan"));
        graph.connect((text, 0), (reflect, 0));
        graph.connect((reflect, 0), (fit, 0));
        graph.connect((fit, 0), (xform, 0));
        graph.connect((xform, 0), (scan, 0));
        graph
    };
    let bbox = |frame: &Frame| -> (f64, f64, f64, f64) {
        let mut lo_x = f64::INFINITY;
        let mut hi_x = f64::NEG_INFINITY;
        let mut lo_y = f64::INFINITY;
        let mut hi_y = f64::NEG_INFINITY;
        for i in 0..frame.n as usize {
            let x = f64::from(frame.xy[2 * i]);
            let y = f64::from(frame.xy[2 * i + 1]);
            lo_x = lo_x.min(x);
            hi_x = hi_x.max(x);
            lo_y = lo_y.min(y);
            hi_y = hi_y.max(y);
        }
        (lo_x, hi_x, lo_y, hi_y)
    };

    let ctx = ctx_at(0);
    let mut base_plan = params(0.0)
        .compile(&builtin())
        .expect("the 12-param transform graph compiles");
    let base = base_plan.eval_frame(&ctx).expect("the base frame renders");
    let mut shifted_plan = params(0.4)
        .compile(&builtin())
        .expect("the shifted transform graph compiles");
    let shifted = shifted_plan
        .eval_frame(&ctx)
        .expect("the shifted frame renders");

    let (bx0, bx1, by0, by1) = bbox(&base);
    let (sx0, sx1, sy0, sy1) = bbox(&shifted);
    assert!(
        bx1 - bx0 > 0.1 && by1 - by0 > 0.1,
        "the fixture has ink: x {bx0}..{bx1}, y {by0}..{by1}"
    );
    let x_extent_base = bx1 - bx0;
    let x_extent_shifted = sx1 - sx0;
    let y_extent_base = by1 - by0;
    let y_extent_shifted = sy1 - sy0;
    assert!(
        (x_extent_shifted - x_extent_base).abs() <= 1e-3,
        "ty must not change the x extent: {x_extent_shifted} vs {x_extent_base}"
    );
    assert!(
        (y_extent_shifted - y_extent_base).abs() <= 1e-3,
        "ty must not change the y extent: {y_extent_shifted} vs {y_extent_base}"
    );
    let base_centre = 0.5 * (by0 + by1);
    let shifted_centre = 0.5 * (sy0 + sy1);
    assert!(
        ((shifted_centre - base_centre) - 0.4).abs() <= 1e-3,
        "ty = 0.4 must shift the y centre by +0.4: {base_centre} -> {shifted_centre}"
    );
    let base_x_centre = 0.5 * (bx0 + bx1);
    let shifted_x_centre = 0.5 * (sx0 + sx1);
    assert!(
        (shifted_x_centre - base_x_centre).abs() <= 1e-3,
        "ty must not shift x: {base_x_centre} -> {shifted_x_centre}"
    );
}
