//! Split of `frame_at` inside a morph window (issue #54).
//!
//! Builds a `ProjectEngine` from the showcase and, per beat, prints
//!
//! - `fix`: min-of-N `frame_at` at one repeated beat — what `perf/benches/project.rs` measures;
//! - `swp`: mean `frame_at` over N distinct beats across the window — what `project render` does;
//! - the two pre-scan geometry reads (`osc_geo` on the outgoing and the incoming side),
//! `MorphPlan::build`, `MorphPlan::eval(0.5)` and `scan_frame` on the morphed geometry,
//! each as a mean over the same sweep (so a moving side really moves between samples);
//! - `match`: a replica of `build_auto`'s stroke matching (centroid per stroke, every pair's
//! squared distance, the same sort) — the share of `build` a pairing-reuse API could skip;
//! - the `morph_plan_builds()` delta per frame for both passes.
//!
//! `ProjectEngine::osc_geo` / `frame_index` / `scan_params` are private, so the parts are
//! reproduced from the public API (`Graph::compile`, `Plan::eval_node`, `ScopeProfile`, the
//! documented scan-module parameter mapping). The parts are a second pass over the same work,
//! so compare them with `total`, not as a proof of the engine's internals.
//!
//! Run: `cd perf && cargo run --release --example frame_at_split`.

use std::hint::black_box;
use std::time::Instant;

use owb_core::geo::Geo;
use owb_geom::morph::{MorphMode, MorphPlan};
use owb_graph::{FrameCtx, Plan, Registry, Value};
use owb_project::{parse_project, MotionSpec, Oscillation, ProjectEngine, TransitionKind};
use owb_scan::{scan_frame, Allocation, Blanking, OrderMode, ScanParams};
use owb_sim::ScopeProfile;

/// Repeats per fixed-beat call (the min is reported: the least-disturbed sample).
const REPEATS: usize = 32;
/// Frames in a sweep pass (what a render loop actually visits).
const SWEEP: usize = 120;

/// One morph side, evaluated the way `ProjectEngine::osc_geo` does it.
struct Side {
    plan: Plan,
    geo_id: String,
    scan_id: String,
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
            scan_id,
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

    /// `osc_geo`: the pre-scan geometry at `local_beat`, with that beat's motion.
    fn geo(&mut self, local_beat: f64) -> Geo {
        let ctx = FrameCtx::new(self.frame_index(local_beat), self.n, self.fs);
        self.set_motion(local_beat);
        self.plan
            .eval_node(&ctx, &self.geo_id)
            .and_then(Value::as_geo)
            .cloned()
            .expect("the pre-scan node yields geometry")
    }

    /// The engine's `scan_params` mapping from the compiled scan node parameters.
    fn scan_params(&self) -> ScanParams {
        let resolved = self
            .plan
            .params(&self.scan_id)
            .map(<[f64]>::to_vec)
            .unwrap_or_default();
        let get = |i: usize| resolved.get(i).copied().unwrap_or(0.0);
        ScanParams {
            n: self.n,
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
            fs: self.fs,
        }
    }
}

/// `build_auto`'s matching alone: centroids, every pair's squared distance, the same sort.
/// (A replica, for sizing what a pairing-reuse API would save — not a plan builder.)
fn match_only(a: &Geo, b: &Geo) -> usize {
    let centroid = |s: &owb_core::geo::Stroke| {
        let inv = 1.0 / s.pts.len().max(1) as f64;
        let mut c = [0.0f64; 3];
        for p in &s.pts {
            c[0] += p[0];
            c[1] += p[1];
            c[2] += p[2];
        }
        [c[0] * inv, c[1] * inv, c[2] * inv]
    };
    let ca: Vec<[f64; 3]> = a.strokes.iter().map(centroid).collect();
    let cb: Vec<[f64; 3]> = b.strokes.iter().map(centroid).collect();
    let mut cand: Vec<(f64, usize, usize)> = Vec::with_capacity(ca.len() * cb.len());
    for (i, ai) in ca.iter().enumerate() {
        for (j, bj) in cb.iter().enumerate() {
            let dx = ai[0] - bj[0];
            let dy = ai[1] - bj[1];
            let dz = ai[2] - bj[2];
            cand.push((dx * dx + dy * dy + dz * dz, i, j));
        }
    }
    cand.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)).then(x.2.cmp(&y.2)));
    black_box(&cand);
    cand.len()
}

/// Min-of-`REPEATS` wall time of `f`, in µs.
fn min_us(mut f: impl FnMut()) -> f64 {
    let mut best = f64::INFINITY;
    for _ in 0..REPEATS {
        let t = Instant::now();
        f();
        best = best.min(t.elapsed().as_secs_f64() * 1e6);
    }
    best
}

fn main() {
    std::env::set_current_dir(owb_perf::repo_root()).expect("cwd = repo root");
    let src = owb_perf::showcase_src();
    let project = parse_project(&src).expect("parse showcase");
    let registry = Registry::builtin();
    let mut engine = ProjectEngine::new(&project).expect("engine");
    let n = engine.samples_per_frame();
    let bpm = project.bpm;

    // (label, cue index, a beat inside the window, the window's beat span)
    let windows: [(&str, usize, f64, (f64, f64)); 8] = [
        ("cue0_text_steady", 0, 2.0, (0.0, 4.0)),
        ("cue1_blend_in", 1, 5.0, (4.0, 6.0)),
        ("cue2_morph_linear", 2, 14.0, (12.0, 16.0)),
        ("cue4_morph@30_end", 4, 30.0, (28.0, 30.0)),
        ("cue4_morph@29_mid", 4, 29.0, (28.0, 30.0)),
        ("cue7_morph_in_out", 7, 54.0, (52.0, 56.0)),
        ("cue8_blend@62_end", 8, 62.0, (60.0, 62.0)),
        ("cue8_blend@61_mid", 8, 61.0, (60.0, 62.0)),
    ];

    println!(
        "frame_at split — showcase, n = {n}, min of {REPEATS}, sweep of {SWEEP} distinct beats (µs)"
    );
    println!("box timing: compare columns and ratios, not absolute values\n");
    println!(
        "{:<18} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>7} {:>7} {:>6} {:>6} {:>7}",
        "beat", "fix", "swp", "geo_out", "geo_in", "build", "match", "eval", "eval0", "scan",
        "bld/fix", "bld/swp", "stk_a", "stk_b", "pts"
    );

    // A row with no morph parts: a steady frame or a blend (the engine blends two scans, it
    // builds no correspondence).
    let dash = |label: &str, total_fix: f64, total_swp: f64, bld: (f64, f64)| {
        println!(
            "{label:<18} {total_fix:>8.1} {total_swp:>8.1} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} \
             {:>8} {:>7.2} {:>7.2} {:>6} {:>6} {:>7}",
            "-", "-", "-", "-", "-", "-", "-", bld.0, bld.1, "-", "-", "-"
        );
    };

    for (label, cue, beat, (win_a, win_b)) in windows {
        // Fixed beat: what the criterion matrix does.
        let total_fix = min_us(|| {
            black_box(engine.frame_at(black_box(beat)).expect("frame"));
        });
        let before = engine.morph_plan_builds();
        for _ in 0..SWEEP {
            black_box(engine.frame_at(beat).expect("frame"));
        }
        let bld_fix = (engine.morph_plan_builds() - before) as f64 / SWEEP as f64;

        // Sweep: what a render loop does.
        let beats: Vec<f64> = (0..SWEEP)
            .map(|i| win_a + (win_b - win_a) * (i as f64 + 0.5) / SWEEP as f64)
            .collect();
        let before = engine.morph_plan_builds();
        let t = Instant::now();
        for &b in &beats {
            black_box(engine.frame_at(b).expect("frame"));
        }
        let total_swp = t.elapsed().as_secs_f64() * 1e6 / SWEEP as f64;
        let bld_swp = (engine.morph_plan_builds() - before) as f64 / SWEEP as f64;

        let pos = project.locate(beat);
        assert_eq!(pos.cue_index, cue, "{label}: cue index moved");
        let morph = project.cues[cue].transition.kind == TransitionKind::Morph;
        let Some(out_cue) = pos.outgoing.filter(|_| morph) else {
            dash(label, total_fix, total_swp, (bld_fix, bld_swp));
            continue;
        };
        let find = |cue_index: usize| {
            let name = &project.cues[cue_index].oscillation;
            project
                .oscillations
                .iter()
                .position(|osc| &osc.name == name)
                .expect("cue names a known oscillation")
        };
        let mut sides_in = Side::new(&project.oscillations[find(cue)], n, bpm, &registry);
        let mut side_out = Side::new(&project.oscillations[find(out_cue)], n, bpm, &registry);
        let params = sides_in.scan_params();
        let cue_in = project.cue_start_beats(cue);
        let cue_out = project.cue_start_beats(out_cue);

        // Per sweep beat: the two reads, the plan, its evaluation, the scan.
        let (mut geo_out_t, mut geo_in_t) = (0.0, 0.0);
        let (mut build_t, mut match_t, mut eval_t, mut eval0_t, mut scan_t) =
            (0.0, 0.0, 0.0, 0.0, 0.0);
        let (mut stk_a, mut stk_b, mut pts) = (0, 0, 0);
        for &b in &beats {
            let p = project.locate(b);
            let in_local = p.beat_in_cue;
            let out_local = cue_in + in_local - cue_out;
            let amount = p.amount(project.cues[p.cue_index].transition.ease);

            let t = Instant::now();
            let a_geo = side_out.geo(out_local);
            geo_out_t += t.elapsed().as_secs_f64() * 1e6;
            let t = Instant::now();
            let b_geo = sides_in.geo(in_local);
            geo_in_t += t.elapsed().as_secs_f64() * 1e6;
            stk_a += a_geo.strokes.len();
            stk_b += b_geo.strokes.len();
            pts += a_geo.strokes.iter().map(|s| s.pts.len()).sum::<usize>()
                + b_geo.strokes.iter().map(|s| s.pts.len()).sum::<usize>();

            let t = Instant::now();
            let plan = MorphPlan::build(&a_geo, &b_geo, MorphMode::Auto);
            build_t += t.elapsed().as_secs_f64() * 1e6;
            let t = Instant::now();
            match_only(&a_geo, &b_geo);
            match_t += t.elapsed().as_secs_f64() * 1e6;
            let t = Instant::now();
            black_box(plan.eval(0.0));
            eval0_t += t.elapsed().as_secs_f64() * 1e6;
            let t = Instant::now();
            let mid_geo = plan.eval(amount);
            eval_t += t.elapsed().as_secs_f64() * 1e6;
            let t = Instant::now();
            black_box(scan_frame(
                &mid_geo,
                &params,
                sides_in.frame_index(in_local),
                0,
            ));
            scan_t += t.elapsed().as_secs_f64() * 1e6;
        }
        let k = SWEEP as f64;
        println!(
            "{label:<18} {total_fix:>8.1} {total_swp:>8.1} {:>8.1} {:>8.1} {:>8.1} {:>8.1} \
             {:>8.1} {:>8.1} {:>8.1} {bld_fix:>7.2} {bld_swp:>7.2} {:>6.0} {:>6.0} {:>7.0}",
            geo_out_t / k,
            geo_in_t / k,
            build_t / k,
            match_t / k,
            eval_t / k,
            eval0_t / k,
            scan_t / k,
            stk_a as f64 / k,
            stk_b as f64 / k,
            pts as f64 / k
        );
    }

    println!(
        "\nfix = repeated beat (criterion, #49 hit after the first call); swp = distinct beats \
         (render loop, one rebuild per frame).\nmatch = replica of build_auto's matching only, a \
         lower bound on what a pairing-reuse API could skip.\neval0 = plan.eval(0.0) (the \
         endpoint clone), for contrast with eval(amount), which also runs the per-point lerp."
    );
}
