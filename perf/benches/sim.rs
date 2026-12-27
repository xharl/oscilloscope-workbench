//! Criterion matrix for `owb-sim`: the five profiles (grayscale oracle path),
//! the CRT look (one-shot vs cached tables) and the whole `render_rgb` frame
//! at 256², 512² and 1024², plus the two halves (analog chain, beam deposit).

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};

use owb_core::frame::Frame;
use owb_scan::ScanParams;
use owb_sim::{AnalogChain, CrtLook, CrtTables, ScopeProfile, ScopeSim};

fn frame() -> Frame {
    let geo = owb_perf::text_geo();
    let p = ScanParams::new(1600, 96_000.0);
    owb_scan::scan::scan(&geo, &p, 0, 0)
}

fn profile_group(c: &mut Criterion) {
    let f = frame();
    let mut g = c.benchmark_group("sim/profile");
    for name in [
        "ideal-dc",
        "ac-soundcard-15.9hz",
        "tek-2205-like",
        "vectrex-like",
        "dso-xy-like",
    ] {
        let profile = ScopeProfile::by_name(name).expect("preset");
        g.bench_function(format!("{name}/render_gray_1024"), |b| {
            b.iter_batched(
                || ScopeSim::new(&profile),
                |mut sim| sim.render(black_box(&f)),
                BatchSize::SmallInput,
            )
        });
    }
    g.finish();
}

fn crt_group(c: &mut Criterion) {
    let f = frame();
    let profile = ScopeProfile::ideal_dc();
    let mut g = c.benchmark_group("sim/crt");

    for res in [256u32, 512, 1024] {
        let look = CrtLook {
            res,
            ..CrtLook::default()
        };
        let mut sim = ScopeSim::with_look(&profile, look.clone());
        let _ = sim.render_rgb(&f);
        let energy: Vec<f64> = sim.beam.energy().to_vec();
        let tables = CrtTables::build(&look);

        g.bench_function(format!("{res}/render_oneshot"), |b| {
            b.iter(|| look.render(black_box(&energy)))
        });
        g.bench_function(format!("{res}/render_with_tables"), |b| {
            b.iter(|| look.render_with(black_box(&tables), black_box(&energy)))
        });
        g.bench_function(format!("{res}/tables_build"), |b| {
            b.iter(|| CrtTables::build(black_box(&look)))
        });
        g.bench_function(format!("{res}/render_rgb_frame"), |b| {
            b.iter_batched(
                || ScopeSim::with_look(&profile, look.clone()),
                |mut s| s.render_rgb(black_box(&f)),
                BatchSize::SmallInput,
            )
        });

        let mut p = ScopeProfile::ideal_dc();
        p.res = res;
        g.bench_function(format!("{res}/render_gray_frame"), |b| {
            b.iter_batched(
                || ScopeSim::new(&p),
                |mut s| s.render(black_box(&f)),
                BatchSize::SmallInput,
            )
        });
    }
    g.finish();
}

fn stage_group(c: &mut Criterion) {
    let f = frame();
    let profile = ScopeProfile::ideal_dc();
    let mut g = c.benchmark_group("sim/stage");

    g.bench_function("analog_chain_process", |b| {
        b.iter_batched(
            || AnalogChain::new(&profile),
            |mut chain| chain.process(black_box(&f)),
            BatchSize::SmallInput,
        )
    });

    let look = CrtLook {
        res: 1024,
        ..CrtLook::default()
    };
    let mut sim = ScopeSim::with_look(&profile, look);
    let mut chain = AnalogChain::new(&profile);
    let out = chain.process(&f);
    let dt = f.n as f64 / sim.fs;
    g.bench_function("beam_process_gated_1024", |b| {
        b.iter(|| {
            sim.beam
                .process_gated(black_box(&out.xy), out.z.as_deref(), out.n, dt)
        })
    });
    g.finish();
}

criterion_group!(sim_benches, profile_group, crt_group, stage_group);
criterion_main!(sim_benches);
