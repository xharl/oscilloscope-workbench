//! Criterion feature matrix for the owb core crates: every importer, geometry
//! op, scanner stage, DSP node, graph compile/eval, control codec and audio
//! plumbing, on the repository's own showcase fixtures.
//!
//! Run: `cd perf && cargo bench --bench features` (from the repo root so the
//! relative import paths used by the showcase resolve).

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};

use owb_control::modulate::{Ease, Envelope, Keyframe, Keyframes};
use owb_control::osc::{OscArg, OscMessage};
use owb_core::geo::{Geo, GeoBuilder};
use owb_dsp::delay::Delay;
use owb_dsp::effects::Rotate;
use owb_dsp::filters::{Biquad, DcBlock};
use owb_geom::morph::{MorphMode, MorphPlan};
use owb_geom::project::Camera;
use owb_geom::warp::Axis;
use owb_graph::{FrameCtx, Graph, Node, Registry};
use owb_import::ImportOptions;
use owb_perf::{asset_bytes, dxf_geo, order_scatter, text_geo};
use owb_scan::ScanParams;

fn import_group(c: &mut Criterion) {
    let opts = ImportOptions::default();
    let svg = asset_bytes("logo.svg");
    let dxf = asset_bytes("board.dxf");
    let gcode = asset_bytes("toolpath.gcode");
    let obj = asset_bytes("gem.obj");
    let png = asset_bytes("wave.png");
    let csv = asset_bytes("path.csv");

    let mut g = c.benchmark_group("import");
    g.bench_function("text_hershey_OWB", |b| {
        b.iter(|| owb_import::text::hershey(black_box("OWB"), &opts))
    });
    g.bench_function("svg_logo", |b| {
        b.iter(|| owb_import::svg::import(black_box(&svg), &opts))
    });
    g.bench_function("dxf_board", |b| {
        b.iter(|| owb_import::dxf::import(black_box(&dxf), &opts))
    });
    g.bench_function("gcode_toolpath", |b| {
        b.iter(|| owb_import::gcode::import(black_box(&gcode), &opts))
    });
    g.bench_function("mesh_obj_gem", |b| {
        b.iter(|| owb_import::mesh::import(black_box(&obj), "obj", &opts))
    });
    g.bench_function("raster_wave_png", |b| {
        b.iter(|| owb_import::raster::import(black_box(&png), &opts))
    });
    g.bench_function("csv_path", |b| {
        b.iter(|| owb_import::waypoints::import(black_box(&csv), &opts))
    });
    g.bench_function("parametric_lissajous_400", |b| {
        b.iter(|| owb_import::parametric::lissajous(black_box(3.0), 2.0, 0.0, 400))
    });
    g.bench_function("parametric_harmonograph_800", |b| {
        b.iter(|| owb_import::parametric::harmonograph(black_box(2.0), 3.0, 4.0, 5.0, 0.01, 800))
    });
    g.bench_function("parametric_superformula_600", |b| {
        b.iter(|| owb_import::parametric::superformula(black_box(5.0), 2.0, 3.0, 4.0, 600))
    });
    g.finish();
}

fn geom_group(c: &mut Criterion) {
    let geo = dxf_geo();
    let text = text_geo();
    let other = owb_geom::fit::fit(&owb_geom::resample::chaikin(&text, 2), 0.1);

    let mut g = c.benchmark_group("geom");
    g.bench_function("resample_arc_length", |b| {
        b.iter(|| owb_geom::resample::arc_length(black_box(&geo), 0.002))
    });
    g.bench_function("simplify_rdp", |b| {
        b.iter(|| owb_geom::resample::simplify_rdp(black_box(&geo), 0.002))
    });
    g.bench_function("chaikin_2", |b| {
        b.iter(|| owb_geom::resample::chaikin(black_box(&geo), 2))
    });
    g.bench_function("fit", |b| {
        b.iter(|| owb_geom::fit::fit(black_box(&geo), 0.08))
    });
    g.bench_function("transform_rotate", |b| {
        b.iter(|| {
            let m = owb_geom::transform::rotate_axis([0.0, 0.0, 1.0], 0.3);
            owb_geom::transform::apply(black_box(&geo), &m)
        })
    });
    g.bench_function("warp_bend", |b| {
        b.iter(|| owb_geom::warp::bend(black_box(&geo), 0.5, Axis::X))
    });
    g.bench_function("warp_twist", |b| {
        b.iter(|| owb_geom::warp::twist(black_box(&geo), 0.5, Axis::Y))
    });
    g.bench_function("warp_taper", |b| {
        b.iter(|| owb_geom::warp::taper(black_box(&geo), 0.3, Axis::Y))
    });
    g.bench_function("warp_spherize", |b| {
        b.iter(|| owb_geom::warp::spherize(black_box(&geo), 0.5))
    });
    g.bench_function("warp_polar_unwrap", |b| {
        b.iter(|| owb_geom::warp::polar_unwrap(black_box(&geo), 0.7))
    });
    g.bench_function("warp_noise", |b| {
        b.iter(|| owb_geom::warp::noise(black_box(&geo), 0.05, 8.0, 7))
    });
    g.bench_function("hatch", |b| {
        b.iter(|| owb_geom::hatch::hatch(black_box(&geo), 0.08, 35.0))
    });
    g.bench_function("select_by_group", |b| {
        b.iter(|| owb_geom::select::by_group(black_box(&geo), 1))
    });
    g.bench_function("project_ortho", |b| {
        b.iter(|| owb_geom::project::project(black_box(&geo), &Camera::ortho_default()))
    });
    g.bench_function("morph_build_auto", |b| {
        b.iter(|| MorphPlan::build(black_box(&text), black_box(&other), MorphMode::Auto))
    });
    // Issue #42's split: the search (`correspondence`, once per topology) against the
    // per-pose re-fit (`build_with`, what a moving window pays every frame).
    g.bench_function("morph_correspondence_auto", |b| {
        b.iter(|| MorphPlan::correspondence(black_box(&text), black_box(&other), MorphMode::Auto))
    });
    let corr = MorphPlan::correspondence(&text, &other, MorphMode::Auto);
    g.bench_function("morph_build_with_auto", |b| {
        b.iter(|| {
            MorphPlan::build_with(black_box(&text), black_box(&other), MorphMode::Auto, &corr)
        })
    });
    let plan = MorphPlan::build(&text, &other, MorphMode::Auto);
    g.bench_function("morph_eval_0.5", |b| b.iter(|| plan.eval(black_box(0.5))));
    g.finish();
}

fn scan_group(c: &mut Criterion) {
    let geo = dxf_geo();
    let p = ScanParams::new(1600, 96_000.0);
    let frame = owb_scan::scan::scan(&geo, &p, 0, 0);
    let weights: Vec<f64> = (0..geo.strokes.len())
        .map(|i| geo.stroke_length(i))
        .collect();
    let mut xy: Vec<f64> = frame.xy.iter().map(|&v| v as f64).collect();

    let mut g = c.benchmark_group("scan");
    // Issue #38: the old entry solved the 5-stroke `OWB` text (676 B) — no algorithm
    // to measure. Use a 1 000-stroke fixture, and see `benches/order.rs` for the
    // 500 / 1 000 / 5 000-stroke scatter + text matrix.
    let order_geo = order_scatter(1_000);
    g.bench_function("order_solve_1000", |b| {
        b.iter(|| owb_scan::order::solve(black_box(&order_geo)))
    });
    g.bench_function("allocate_1600", |b| {
        b.iter(|| owb_scan::allocate::allocate(black_box(&weights), 1600, 1))
    });
    g.bench_function("scan_frame_1600", |b| {
        b.iter(|| owb_scan::scan::scan(black_box(&geo), &p, 0, 0))
    });
    g.bench_function("probe_seam", |b| {
        b.iter(|| owb_scan::seam::probe(black_box(&frame)))
    });
    g.bench_function("measure_metrics", |b| {
        b.iter(|| owb_scan::probe::measure(black_box(&frame)))
    });
    g.bench_function("slew_limit", |b| {
        b.iter(|| {
            let mut v = xy.clone();
            owb_scan::filter::slew_limit(black_box(&mut v), 0.01);
            v
        })
    });
    xy.clear();
    g.finish();
}

fn dsp_group(c: &mut Criterion) {
    let geo = text_geo();
    let p = ScanParams::new(1600, 96_000.0);
    let frame = owb_scan::scan::scan(&geo, &p, 0, 0);
    let frame2 = owb_scan::scan::scan(&geo, &p, 1, 0);

    let mut g = c.benchmark_group("dsp");
    g.bench_function("biquad_lowpass_1600", |b| {
        b.iter_batched(
            || Biquad::lowpass(96_000.0, 2_000.0, 0.707),
            |mut bq| {
                let mut acc = 0.0;
                for i in 0..1600 {
                    acc += bq.process(black_box(i as f64 * 1e-3));
                }
                black_box(acc)
            },
            BatchSize::SmallInput,
        )
    });
    g.bench_function("dcblock_1600", |b| {
        b.iter_batched(
            || DcBlock::new(96_000.0, 15.9),
            |mut dc| {
                let mut acc = 0.0;
                for i in 0..1600 {
                    acc += dc.process(black_box(i as f64 * 1e-3));
                }
                black_box(acc)
            },
            BatchSize::SmallInput,
        )
    });
    g.bench_function("gain", |b| {
        b.iter_batched(
            || frame.clone(),
            |mut f| owb_dsp::effects::gain(&mut f, 0.5, 0.5),
            BatchSize::SmallInput,
        )
    });
    g.bench_function("limit", |b| {
        b.iter_batched(
            || frame.clone(),
            |mut f| owb_dsp::effects::limit(&mut f, 0.9),
            BatchSize::SmallInput,
        )
    });
    g.bench_function("rotate", |b| {
        b.iter_batched(
            || (Rotate::new(1.5, 1600), frame.clone()),
            |(mut r, mut f)| r.process(&mut f),
            BatchSize::SmallInput,
        )
    });
    g.bench_function("delay", |b| {
        b.iter_batched(
            || Delay::new(2, 1600),
            |mut d| d.process(black_box(&frame)),
            BatchSize::SmallInput,
        )
    });
    g.bench_function("sum_two_frames", |b| {
        b.iter(|| owb_dsp::effects::sum(&[black_box(&frame), black_box(&frame2)]))
    });
    g.finish();
}

fn graph_group(c: &mut Criterion) {
    let mut src = Graph::new();
    let text = src.add_node(
        Node::new("source", "text")
            .with_text("OWB")
            .with_params(vec![1.0]),
    );
    let reflect = src.add_node(Node::new("reflect", "reflect"));
    let fit = src.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
    let xf =
        src.add_node(Node::new("xform", "transform").with_params(vec![0.0, 0.0, 0.0, 1.0, 1.0]));
    let scan =
        src.add_node(Node::new("scan", "scan").with_params(vec![1600.0, 0.0, 0.0, 0.0, 2.0]));
    src.connect((text, 0), (reflect, 0));
    src.connect((reflect, 0), (fit, 0));
    src.connect((fit, 0), (xf, 0));
    src.connect((xf, 0), (scan, 0));
    let json = src.to_json().expect("graph json");
    let registry = Registry::builtin();

    let mut g = c.benchmark_group("graph");
    g.bench_function("from_json_compile", |b| {
        b.iter(|| {
            let graph = Graph::from_json(black_box(&json)).expect("parse");
            graph.compile(&registry).expect("compile")
        })
    });
    g.bench_function("eval_frame_text_scan", |b| {
        let graph = Graph::from_json(&json).expect("parse");
        b.iter_batched(
            || graph.compile(&registry).expect("compile"),
            |mut plan| {
                let ctx = FrameCtx::new(0, 1600, 96_000.0);
                plan.eval_frame(&ctx).expect("eval")
            },
            BatchSize::SmallInput,
        )
    });
    g.finish();
}

fn control_group(c: &mut Criterion) {
    let msg = OscMessage {
        address: "/owb/session/next".to_string(),
        args: vec![OscArg::I32(1), OscArg::F32(0.5), OscArg::Str("cue".into())],
    };
    let bytes = owb_control::osc::encode(&msg);
    let midi: Vec<u8> = (0..64).flat_map(|i| [0x90u8, 60 + (i % 12), 100]).collect();
    let kf = Keyframes::new(vec![
        Keyframe {
            t: 0.0,
            value: 0.0,
            ease: Ease::Smooth,
        },
        Keyframe {
            t: 1.0,
            value: 1.0,
            ease: Ease::Smooth,
        },
        Keyframe {
            t: 2.0,
            value: 0.25,
            ease: Ease::Linear,
        },
    ]);
    let env = Envelope::new(0.05, 0.5, 1.0);

    let mut g = c.benchmark_group("control");
    g.bench_function("osc_encode", |b| {
        b.iter(|| owb_control::osc::encode(black_box(&msg)))
    });
    g.bench_function("osc_decode", |b| {
        b.iter(|| owb_control::osc::decode(black_box(&bytes)))
    });
    g.bench_function("midi_parse_bytes_64", |b| {
        b.iter(|| owb_control::midi::parse_bytes(black_box(&midi)))
    });
    g.bench_function("keyframes_at", |b| b.iter(|| kf.at(black_box(0.7))));
    g.bench_function("envelope_at", |b| b.iter(|| env.at(black_box(0.2))));
    g.finish();
}

fn audio_group(c: &mut Criterion) {
    let geo = text_geo();
    let p = ScanParams::new(1600, 96_000.0);
    let frame = owb_scan::scan::scan(&geo, &p, 0, 0);
    let frame2 = owb_scan::scan::scan(&geo, &p, 1, 0);

    let mut g = c.benchmark_group("audio");
    g.bench_function("output_chain_process", |b| {
        b.iter_batched(
            || (owb_audio::output::OutputChain::new(96_000.0), frame.clone()),
            |(mut chain, mut f)| {
                chain.process(&mut f);
                black_box(f);
            },
            BatchSize::SmallInput,
        )
    });
    g.bench_function("crossfade", |b| {
        b.iter(|| owb_audio::output::crossfade(black_box(&frame), black_box(&frame2), 0.5))
    });
    g.bench_function("frame_ring_push_pop", |b| {
        b.iter_batched(
            || owb_audio::ring::FrameRing::new(8),
            |mut r| {
                let _ = r.push(frame.clone());
                black_box(r.pop());
            },
            BatchSize::SmallInput,
        )
    });
    g.finish();
}

/// A small synthetic geometry built in code (no importer in the loop).
#[allow(dead_code)]
fn synthetic_geo() -> Geo {
    let mut b = GeoBuilder::new();
    for s in 0..24 {
        let pts: Vec<[f64; 3]> = (0..64)
            .map(|i| {
                let a = (i as f64) / 64.0 * std::f64::consts::TAU;
                [(a + s as f64 * 0.1).cos(), (a + s as f64 * 0.1).sin(), 0.0]
            })
            .collect();
        b.stroke(pts, 1.0, (s % 3) as u16);
    }
    b.build()
}

criterion_group!(
    benches,
    import_group,
    geom_group,
    scan_group,
    dsp_group,
    graph_group,
    control_group,
    audio_group
);
criterion_main!(benches);
