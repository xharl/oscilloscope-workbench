//! Criterion matrix for `owb-project`: parsing the showcase `.owb`, building
//! the engine (compiles the nine oscillations, imports included) and
//! `frame_at` at one representative beat per cue kind (steady, blend, morph,
//! cut, with the incoming/outgoing sides), plus a sweep of distinct beats per
//! moving morph window and a static-morph fixture that shows the #49 cache hit.
//!
//! Two things to keep in mind when reading these numbers (issue #54):
//!
//! - A transition window covers the **first** `beats` beats of the incoming cue, so
//! `cue_start + beats` is the window's *end*: at that beat `amount == 1` and the engine
//! renders one side's own frame (no blend, no correspondence). Every beat below is inside
//! its window for that reason — `cue4_morph_out` is 29.0 (window 28..30) and
//! `cue8_blend_linear` is 61.0 (window 60..62); the old 30.0 / 62.0 sat exactly on the ends
//! and measured steady frames.
//! - `cue8_*` is a **blend**, not a morph (the issue that added it called it
//! `cue8_morph_in`); the showcase's morph cues are 2, 4 and 7.
//!
//! A repeated beat (`frame_at/<cue>`) is a morph-cache **hit** after the first call since
//! #49 — the same beat evaluates the same pair, so `MorphPlan::build` runs once per bench
//! sample at most. The `frame_at_sweep/<window>` group advances the beat every iteration,
//! which is what `project render` does and the only case that rebuilds per frame.

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};

use owb_project::{parse_project, MotionMode, OscMotion, Project, ProjectEngine};

/// Distinct beats per pass over a window in the sweep benches.
const SWEEP_FRAMES: usize = 120;

/// How many `MorphPlan`s the engine built over `frames` sweeps of `[a, b)`: the plan
/// geometry, i.e. one per distinct pose of the pair (#49).
fn builds_over_sweep(engine: &mut ProjectEngine, (a, b): (f64, f64), frames: usize) -> u64 {
    let before = engine.morph_plan_builds();
    for i in 0..frames {
        let beat = a + (b - a) * (i as f64 + 0.5) / frames as f64;
        black_box(engine.frame_at(beat).expect("frame"));
    }
    engine.morph_plan_builds() - before
}

/// How many morph **correspondences** the engine solved over `frames` sweeps of `[a, b)` —
/// the stroke assignment and the offset/direction search, once per topology (#42).
fn solves_over_sweep(engine: &mut ProjectEngine, (a, b): (f64, f64), frames: usize) -> u64 {
    let before = engine.morph_correspondence_solves();
    for i in 0..frames {
        let beat = a + (b - a) * (i as f64 + 0.5) / frames as f64;
        black_box(engine.frame_at(beat).expect("frame"));
    }
    engine.morph_correspondence_solves() - before
}

/// A run of `frame_at` calls with the beat advancing inside one window, wrapping at the
/// end: the render loop's access pattern, one `MorphPlan` per frame while a side moves.
struct Sweep {
    engine: ProjectEngine,
    window: (f64, f64),
    frames: usize,
    index: usize,
}

impl Sweep {
    fn new(engine: ProjectEngine, window: (f64, f64), frames: usize) -> Self {
        Self {
            engine,
            window,
            frames,
            index: 0,
        }
    }

    fn frame_at_next(&mut self) -> owb_core::frame::Frame {
        let (a, b) = self.window;
        let fraction = (self.index % self.frames) as f64 + 0.5;
        self.index += 1;
        let beat = a + (b - a) * fraction / self.frames as f64;
        self.engine.frame_at(beat).expect("frame")
    }
}

/// The static-morph fixture with beat-driven motion switched on for both sides.
fn moving_variant(base: &Project) -> Project {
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

fn project_group(c: &mut Criterion) {
    std::env::set_current_dir(owb_perf::repo_root()).expect("cwd = repo root");
    let src = owb_perf::showcase_src();
    let mut g = c.benchmark_group("project");

    g.bench_function("parse_showcase_owb", |b| {
        b.iter(|| parse_project(black_box(&src)).expect("parse"))
    });
    let project = parse_project(&src).expect("parse showcase");
    g.bench_function("engine_new_showcase", |b| {
        b.iter(|| ProjectEngine::new(black_box(&project)).expect("engine"))
    });

    let mut engine = ProjectEngine::new(&project).expect("engine");
    // One beat per cue kind, each strictly inside its transition window (see the module
    // docs): cue4's morph window is 28..30 and cue8's blend window is 60..62.
    let beats: [(&str, f64); 9] = [
        ("cue0_text_steady", 2.0),
        ("cue1_blend_in", 5.0),
        ("cue2_morph_linear", 14.0),
        ("cue3_blend_in", 22.0),
        ("cue4_morph_out", 29.0),
        ("cue5_cut", 40.0),
        ("cue6_blend_out", 46.0),
        ("cue7_morph_in_out", 54.0),
        ("cue8_blend_linear", 61.0),
    ];
    for (name, beat) in beats {
        g.bench_function(format!("frame_at/{name}"), |b| {
            b.iter(|| engine.frame_at(black_box(beat)).expect("frame"))
        });
    }
    g.finish();

    // A morph window's moving sides can only be measured by advancing the beat: a repeated
    // beat is a cache hit, a sweep is one `MorphPlan::build` per frame.
    //
    // The #49 cache, on a fixture small enough to read: both sides `motion = off` means the
    // pair never changes, so one plan serves the whole window (steady-cue timing); the same
    // geometry with sway on both sides rebuilds every frame. `still_showcase` is the same
    // experiment at showcase scale (every side's motion off), so the 3–4× gap is a cache
    // effect and not a fixture artefact.
    let fixture = parse_project(&owb_perf::static_morph_src()).expect("parse static-morph");
    let moving = moving_variant(&fixture);
    let mut still_showcase = project.clone();
    for osc in &mut still_showcase.oscillations {
        osc.motion = Default::default(); // `MotionSpec::default()` is preset Off
    }
    let window = (4.0, 8.0);

    let static_solves = solves_over_sweep(
        &mut ProjectEngine::new(&fixture).expect("engine"),
        window,
        SWEEP_FRAMES,
    );
    let moving_solves = solves_over_sweep(
        &mut ProjectEngine::new(&moving).expect("engine"),
        window,
        SWEEP_FRAMES,
    );
    let showcase_solves = solves_over_sweep(
        &mut ProjectEngine::new(&still_showcase).expect("engine"),
        (52.0, 56.0),
        SWEEP_FRAMES,
    );
    let static_builds = builds_over_sweep(
        &mut ProjectEngine::new(&fixture).expect("engine"),
        window,
        SWEEP_FRAMES,
    );
    let moving_builds = builds_over_sweep(
        &mut ProjectEngine::new(&moving).expect("engine"),
        window,
        SWEEP_FRAMES,
    );
    let showcase_builds = builds_over_sweep(
        &mut ProjectEngine::new(&still_showcase).expect("engine"),
        (52.0, 56.0),
        SWEEP_FRAMES,
    );
    eprintln!(
        "static-morph: {static_builds} plan build(s) over {SWEEP_FRAMES} frames in {window:?}; \
         moving-morph: {moving_builds} over {SWEEP_FRAMES}; \
         showcase cue7 with every motion off: {showcase_builds} over {SWEEP_FRAMES}; \
         correspondences solved: {static_solves} / {moving_solves} / {showcase_solves}"
    );
    assert_eq!(
        static_builds, 1,
        "static sides must build the plan geometry once for the whole window (#49)"
    );
    assert_eq!(
        showcase_builds, 1,
        "the showcase's cue7 window with motion off must build once (#49)"
    );
    assert_eq!(
        moving_builds, SWEEP_FRAMES as u64,
        "a moving side rebuilds the plan geometry once per frame (#49)"
    );
    // Issue #42: the correspondence — the expensive search — is solved once per topology,
    // whether the sides move or not.
    assert_eq!(
        [static_solves, moving_solves, showcase_solves],
        [1, 1, 1],
        "the correspondence is solved once per topology over a whole sweep (#42)"
    );

    let mut g = c.benchmark_group("frame_at_sweep");
    let entries: [(&str, &Project, (f64, f64)); 6] = [
        ("showcase/cue2_morph_linear", &project, (12.0, 16.0)),
        ("showcase/cue4_morph_out", &project, (28.0, 30.0)),
        ("showcase/cue7_morph_in_out", &project, (52.0, 56.0)),
        (
            "showcase_static/cue7_morph_in_out",
            &still_showcase,
            (52.0, 56.0),
        ),
        ("fixture/static_morph", &fixture, window),
        ("fixture/moving_morph", &moving, window),
    ];
    for (name, source, window_of) in entries {
        let mut sweep = Sweep::new(
            ProjectEngine::new(source).expect("engine"),
            window_of,
            SWEEP_FRAMES,
        );
        g.bench_function(name, |b| b.iter(|| black_box(sweep.frame_at_next())));
    }
    g.finish();

    // One repeated beat on the fixture: both are #49 hits (the same beat evaluates the same
    // pair, moving or not), so fixed-beat entries cannot show the rebuild at all.
    let midpoint = 6.0;
    let mut g = c.benchmark_group("frame_at");
    let mut still = ProjectEngine::new(&fixture).expect("engine");
    g.bench_function("fixture_static_morph", |b| {
        b.iter(|| still.frame_at(black_box(midpoint)).expect("frame"))
    });
    let mut alive = ProjectEngine::new(&moving).expect("engine");
    g.bench_function("fixture_moving_morph", |b| {
        b.iter(|| alive.frame_at(black_box(midpoint)).expect("frame"))
    });
    g.finish();
}

criterion_group!(project_benches, project_group);
criterion_main!(project_benches);
