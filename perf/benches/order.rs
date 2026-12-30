//! Ordering (#38) on the 500 / 1 000 / 5 000-stroke fixtures: criterion wall-clock of
//! the full solver, plus the travel of every stage printed once by `order_fixtures`.
//!
//! Run: `cd perf && cargo bench --bench order` (or `cargo run --release --example
//! order_fixtures` for the travel table that goes into `RESULTS.md`).

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};
use owb_perf::{order_scatter, order_text};

fn order_group(c: &mut Criterion) {
    for &strokes in &[500usize, 1_000, 5_000] {
        let scatter = order_scatter(strokes);
        let text = order_text(strokes);
        let mut g = c.benchmark_group("order");
        g.bench_function(format!("solve_scatter/{strokes}"), |b| {
            b.iter(|| owb_scan::order::solve(black_box(&scatter)))
        });
        g.bench_function(format!("solve_text/{strokes}"), |b| {
            b.iter(|| owb_scan::order::solve(black_box(&text)))
        });
        g.finish();
    }
}

criterion_group!(benches, order_group);
criterion_main!(benches);
