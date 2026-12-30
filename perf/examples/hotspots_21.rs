//! Issue #21 — re-measure the engine hotspots on the current build.
//!
//! Three measurements, all on the pulled `main`:
//!
//! 1. **Dynamic-morph share of the showcase show CPU.** The whole 9-cue timeline is driven
//!    on the `project render` frame grid (`beat = (k + 0.5) · beats_per_frame`, 2 040 frames
//!    at 120 bpm / 60 fps), timed end to end (`frame_at` = what `owb project render` /
//!    `owb show --dry` spend per frame before the WAV); the morph windows' `build` + `eval`
//!    part is then measured over a 120-beat sweep each (as `frame_at_split` does) and
//!    weighted by the number of show frames that fall inside the window.
//! 2. **Dense parametric frames.** `perf/fixtures/parametric-dense.owb` (lissajous
//!    `n = 2048`, resample `max_step = 0.002`, a cross-cue morph plus a local variant morph
//!    sweeping `t`, the `docs/project.md` cost-note scenario) and its retuned twin
//!    `parametric-coarse.owb` (`n = 1024`, `max_step = 0.02`): mean `frame_at` over 120
//!    distinct beats inside the morph window, min of 32 at a fixed beat, plan builds/frame.
//! 3. The moving-morph split itself is `perf/examples/frame_at_split.rs` (run beside this).
//!
//! Run: `cd perf && cargo run --release --example hotspots_21`.

use std::hint::black_box;
use std::time::Instant;

use owb_core::geo::Geo;
use owb_geom::morph::{MorphMode, MorphPlan};
use owb_graph::{FrameCtx, Plan, Registry, Value};
use owb_project::{parse_project, MotionSpec, Oscillation, Project, ProjectEngine, TransitionKind};
use owb_sim::ScopeProfile;

/// Repeats per fixed-beat call (the min is reported).
const REPEATS: usize = 32;
/// Distinct beats per sweep pass (what a render loop visits).
const SWEEP: usize = 120;
/// Rounds of the full showcase timeline.
const ROUNDS: usize = 3;

/// One morph side, evaluated the way the engine's pre-scan geometry read does it
/// (same replica as `frame_at_split.rs`).
struct Side {
    plan: Plan,
    geo_id: String,
    xform: Option<(String, Vec<f64>)>,
    motion: MotionSpec,
    n: u32,
    fs: f64,
    bpm: f64,
}

impl Side {
    fn new(osc: &Oscillation, n: u32, bpm: f64, registry: &Registry) -> Side {
        let plan = osc
            .graph
            .compile(registry)
            .expect("the oscillation compiles");
        let scan_id = plan.sink().to_string();
        let scan_index = osc.graph.node_index(&scan_id).expect("sink is a node");
        let geo_index = osc
            .graph
            .edges
            .iter()
            .find(|e| e.to == (scan_index, 0))
            .expect("the scan has a geometry input")
            .from
            .0;
        let geo_id = osc.graph.nodes[geo_index].id.clone();
        let xform_index = osc
            .graph
            .node_index("xform")
            .filter(|&i| osc.graph.nodes[i].kind == "transform")
            .or_else(|| {
                osc.graph
                    .nodes
                    .iter()
                    .rposition(|node| node.kind == "transform")
            });
        let xform = xform_index.map(|i| {
            let id = osc.graph.nodes[i].id.clone();
            (
                id.clone(),
                plan.params(&id).map(<[f64]>::to_vec).unwrap_or_default(),
            )
        });
        let fs = ScopeProfile::by_name(&osc.profile)
            .expect("known profile")
            .fs;
        Side {
            plan,
            geo_id,
            xform,
            motion: osc.motion.clone(),
            n,
            fs,
            bpm,
        }
    }

    fn frame_index(&self, local_beat: f64) -> u64 {
        let seconds = local_beat * 60.0 / self.bpm;
        let raw = (seconds * self.fs / f64::from(self.n)).floor();
        if !raw.is_finite() || raw <= 0.0 {
            0
        } else {
            raw as u64
        }
    }

    fn set_motion(&mut self, local_beat: f64) {
        let Some((id, base)) = &self.xform else {
            return;
        };
        let params = owb_project::motion::transform_params(&self.motion, base, local_beat);
        let same = self
            .plan
            .params(id)
            .is_some_and(|current| current == params.as_slice());
        if !same {
            self.plan.set_params(id, &params).expect("motion params");
        }
    }

    fn geo(&mut self, local_beat: f64) -> Geo {
        let ctx = FrameCtx::new(self.frame_index(local_beat), self.n, self.fs);
        self.set_motion(local_beat);
        self.plan
            .eval_node(&ctx, &self.geo_id)
            .and_then(Value::as_geo)
            .cloned()
            .expect("the pre-scan node yields geometry")
    }
}

fn points(geo: &Geo) -> usize {
    geo.strokes.iter().map(|s| s.pts.len()).sum()
}

/// `(build, eval)` µs means over a 120-beat sweep of the morph window `[a, b)`.
fn morph_parts(
    project: &Project,
    cue: usize,
    (a, b): (f64, f64),
    registry: &Registry,
) -> (f64, f64) {
    let pos = project.locate(a + 1e-6);
    let Some(out_cue) = pos.outgoing else {
        return (0.0, 0.0);
    };
    let find = |cue_index: usize| {
        let name = &project.cues[cue_index].oscillation;
        project
            .oscillations
            .iter()
            .position(|osc| &osc.name == name)
            .expect("cue names a known oscillation")
    };
    let n = 1600;
    let bpm = project.bpm;
    let mut side_in = Side::new(&project.oscillations[find(cue)], n, bpm, registry);
    let mut side_out = Side::new(&project.oscillations[find(out_cue)], n, bpm, registry);
    let cue_in = project.cue_start_beats(cue);
    let cue_out = project.cue_start_beats(out_cue);
    let (mut build_t, mut eval_t) = (0.0, 0.0);
    for i in 0..SWEEP {
        let beat = a + (b - a) * (i as f64 + 0.5) / SWEEP as f64;
        let p = project.locate(beat);
        let in_local = p.beat_in_cue;
        let out_local = cue_in + in_local - cue_out;
        let amount = p.amount(project.cues[p.cue_index].transition.ease);
        let a_geo = side_out.geo(out_local);
        let b_geo = side_in.geo(in_local);
        let t = Instant::now();
        let plan = MorphPlan::build(&a_geo, &b_geo, MorphMode::Auto);
        build_t += t.elapsed().as_secs_f64() * 1e6;
        let t = Instant::now();
        black_box(plan.eval(amount));
        eval_t += t.elapsed().as_secs_f64() * 1e6;
    }
    (build_t / SWEEP as f64, eval_t / SWEEP as f64)
}

/// 1. The whole showcase timeline on the `project render` grid + the morph share.
fn showcase_show(registry: &Registry) {
    let src = owb_perf::showcase_src();
    let project = parse_project(&src).expect("parse showcase");
    let engine = ProjectEngine::new(&project).expect("engine");
    let n = engine.samples_per_frame();
    let fs = ScopeProfile::by_name(&project.oscillations[0].profile)
        .expect("known profile")
        .fs;
    let bpf = (f64::from(n) / fs) * (project.bpm / 60.0);
    let frames = (project.total_beats() / bpf).ceil() as u64;

    let mut round_total = Vec::new();
    for _ in 0..ROUNDS {
        let mut engine = ProjectEngine::new(&project).expect("engine");
        let before = engine.morph_plan_builds();
        let t = Instant::now();
        for k in 0..frames {
            let beat = (k as f64 + 0.5) * bpf;
            black_box(engine.frame_at(beat).expect("frame"));
        }
        let secs = t.elapsed().as_secs_f64() * 1e6;
        assert!(engine.morph_plan_builds() >= before);
        round_total.push(secs);
    }
    let total_us = round_total.iter().sum::<f64>() / ROUNDS as f64;
    let per_frame_us = total_us / frames as f64;

    // Morph windows: every non-cut cue whose transition kind is `morph`.
    let mut morph_us = 0.0;
    let mut build_us = 0.0;
    let mut window_rows = Vec::new();
    for cue in 0..project.cues.len() {
        let tr = &project.cues[cue].transition;
        if tr.kind != TransitionKind::Morph {
            continue;
        }
        let a = project.cue_start_beats(cue);
        let b = a + tr.span_beats();
        let (build, eval) = morph_parts(&project, cue, (a, b), registry);
        // Show frames whose beat falls in [a, b): beat = (k + 0.5) * bpf.
        let first = ((a / bpf) - 0.5).ceil().max(0.0) as u64;
        let mut count = 0u64;
        for k in first..frames {
            let beat = (k as f64 + 0.5) * bpf;
            if beat < a {
                continue;
            }
            if beat >= b {
                break;
            }
            count += 1;
        }
        window_rows.push((cue, a, b, count, build, eval));
        build_us += build * count as f64;
        morph_us += (build + eval) * count as f64;
    }

    println!(
        "=== 1. showcase show timeline (project render grid, n = {n}, {frames} frames @ {:.0} bpm)",
        project.bpm
    );
    println!(
        "  rounds (ms): {:?}",
        round_total
            .iter()
            .map(|v| (v / 1e3 * 10.0).round() / 10.0)
            .collect::<Vec<_>>()
    );
    println!(
        "  total show CPU (mean round): {:.1} ms  -> {:.1} µs/frame",
        total_us / 1e3,
        per_frame_us
    );
    println!(
        "  {:>4} {:>6} {:>8} {:>8} {:>10} {:>10} {:>12}",
        "cue", "win_a", "win_b", "frames", "build µs", "eval µs", "build+eval µs"
    );
    for (cue, a, b, count, build, eval) in &window_rows {
        println!(
            "  {cue:>4} {a:>6.1} {b:>8.1} {count:>8} {build:>10.1} {eval:>10.1} {:>12.1}",
            build + eval
        );
    }
    println!(
        "  morph (build+eval) total: {:.1} ms  = {:.1} % of show CPU; build alone = {:.1} %",
        morph_us / 1e3,
        100.0 * morph_us / total_us,
        100.0 * build_us / total_us
    );
}

/// 2. Dense parametric fixtures: frame_at cost per frame in the morph window.
fn dense_parametrics(registry: &Registry) {
    println!();
    println!("=== 2. dense parametric morph (cross-cue morph + local variant morph sweep)");
    for (label, file) in [
        ("dense n=2048 step=0.002", "parametric-dense.owb"),
        ("coarse n=1024 step=0.02", "parametric-coarse.owb"),
    ] {
        let src = owb_perf::fixture_src(file);
        let project = parse_project(&src).unwrap_or_else(|e| panic!("parse {file}: {e}"));
        let mut engine = ProjectEngine::new(&project).expect("engine");
        let n = engine.samples_per_frame();
        let bpm = project.bpm;
        let cue = 1;
        let tr = &project.cues[cue].transition;
        let a = project.cue_start_beats(cue);
        let b = a + tr.span_beats();

        // Geometry sizes at mid-window (replica of the engine read).
        let mut side = Side::new(&project.oscillations[1], n, bpm, registry);
        let geo = side.geo((a + b) / 2.0);

        // Fixed beat: min of 32 calls.
        let mut best = f64::INFINITY;
        for _ in 0..REPEATS {
            let t = Instant::now();
            black_box(engine.frame_at((a + b) / 2.0).expect("frame"));
            best = best.min(t.elapsed().as_secs_f64() * 1e6);
        }
        // Sweep: mean over 120 distinct beats (one plan build per frame).
        let before = engine.morph_plan_builds();
        let t = Instant::now();
        for i in 0..SWEEP {
            let beat = a + (b - a) * (i as f64 + 0.5) / SWEEP as f64;
            black_box(engine.frame_at(beat).expect("frame"));
        }
        let swp = t.elapsed().as_secs_f64() * 1e6 / SWEEP as f64;
        let builds = engine.morph_plan_builds() - before;

        println!("  {label}:");
        println!(
            "    pre-scan geo: {} stroke(s), {} point(s); window [{a:.1}, {b:.1})",
            geo.strokes.len(),
            points(&geo)
        );
        println!(
            "    frame_at: fixed-beat min {best:.1} µs · sweep mean {swp:.1} µs/frame · builds {builds}/{SWEEP} frames"
        );
    }
}

fn main() {
    std::env::set_current_dir(owb_perf::repo_root()).expect("cwd = repo root");
    let registry = Registry::builtin();
    showcase_show(&registry);
    dense_parametrics(&registry);
}
