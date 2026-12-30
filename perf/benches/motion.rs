//! Criterion bench for beat-driven motion through `ParamTarget` (s2b-09).
//!
//! Compares a static scene and a swaying scene of the same length: the same
//! `static_morph` fixture (identical graph, cue and window), with `motion = off`
//! versus `motion = sway` on every oscillation. Both sweeps advance the beat at the
//! same rate over the same 120 frames, and the morph plan build count of each engine
//! is printed so the cache/motion cost can be read beside the timings.
//!
//! Run from `perf/` with `cargo bench --bench motion` (see `perf/README.md`).

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};

use owb_project::{parse_project, MotionMode, OscMotion, Project, ProjectEngine};

/// Distinct beats per pass over the window (the render loop's access pattern).
const FRAMES: usize = 120;

/// The shared beat window: the fixture's 4-beat morph window (`cue1`, beats 4..8).
const WINDOW: (f64, f64) = (4.0, 8.0);

/// The same fixture with sway switched on for every oscillation.
fn sway_variant(base: &Project) -> Project {
    let mut project = base.clone();
    for osc in &mut project.oscillations {
        // `Oscillation::motion` is a `MotionSpec` since the motion tracks landed; the
        // legacy sway description converts into one.
        osc.motion = OscMotion {
            mode: MotionMode::Sway,
            period_beats: 3.0,
            amp: 0.10,
            phase: 0.0,
        }
        .into();
    }
    project
}

/// A sweep over `WINDOW`, wrapping after `FRAMES` calls.
struct Sweep {
    engine: ProjectEngine,
    index: usize,
}

impl Sweep {
    fn new(engine: ProjectEngine) -> Self {
        Self { engine, index: 0 }
    }

    fn frame_at_next(&mut self) -> owb_core::frame::Frame {
        let (a, b) = WINDOW;
        let fraction = (self.index % FRAMES) as f64 + 0.5;
        self.index += 1;
        let beat = a + (b - a) * fraction / FRAMES as f64;
        self.engine.frame_at(beat).expect("frame")
    }
}

/// Number of morph plans `engine` builds over one sweep of `FRAMES` frames.
fn builds_over_sweep(engine: &mut ProjectEngine) -> u64 {
    let (a, b) = WINDOW;
    let before = engine.morph_plan_builds();
    for i in 0..FRAMES {
        let beat = a + (b - a) * (i as f64 + 0.5) / FRAMES as f64;
        black_box(engine.frame_at(beat).expect("frame"));
    }
    engine.morph_plan_builds() - before
}

fn motion_group(c: &mut Criterion) {
    std::env::set_current_dir(owb_perf::repo_root()).expect("cwd = repo root");
    let static_project = parse_project(&owb_perf::static_morph_src()).expect("parse static-morph");
    let swaying_project = sway_variant(&static_project);

    let static_builds =
        builds_over_sweep(&mut ProjectEngine::new(&static_project).expect("engine"));
    let swaying_builds =
        builds_over_sweep(&mut ProjectEngine::new(&swaying_project).expect("engine"));
    eprintln!(
        "motion: static scene {static_builds} morph plan build(s) over {FRAMES} frames in \
         {WINDOW:?}; swaying scene {swaying_builds} morph plan build(s) over the same {FRAMES} \
         frames"
    );

    let mut g = c.benchmark_group("motion");
    let mut still = Sweep::new(ProjectEngine::new(&static_project).expect("engine"));
    g.bench_function("static_scene", |b| {
        b.iter(|| black_box(still.frame_at_next()))
    });
    let mut sway = Sweep::new(ProjectEngine::new(&swaying_project).expect("engine"));
    g.bench_function("swaying_scene", |b| {
        b.iter(|| black_box(sway.frame_at_next()))
    });
    g.finish();
}

criterion_group!(motion_benches, motion_group);
criterion_main!(motion_benches);
