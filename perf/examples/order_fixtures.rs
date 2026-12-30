//! Issue #38 ordering fixtures: travel after every solver stage and plan time, for the
//! 500 / 1 000 / 5 000-stroke scatter and text-like fixtures. The printed table is
//! pasted (dated) into `perf/RESULTS.md`.
//!
//! Run: `cd perf && cargo run --release --example order_fixtures`

use std::time::Instant;

use owb_perf::{order_scatter, order_text};
use owb_scan::order;

fn main() {
    println!(
        "| fixture | strokes | naive | NN | +2-opt | +Or-opt | +3-opt | +ILS (solve) | solve/naive | solve/3-opt | plan ms |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    for (name, make) in [
        ("scatter", order_scatter as fn(usize) -> owb_core::geo::Geo),
        ("text", order_text),
    ] {
        for &strokes in &[500usize, 1_000, 5_000] {
            let geo = make(strokes);
            // Warm up once (page cache, branch predictors), then time three runs and
            // report the median; travel is deterministic so any run reads the same.
            let _ = order::solve_report(&geo);
            let mut times = Vec::new();
            let mut r = order::solve_report(&geo);
            for _ in 0..3 {
                let t = Instant::now();
                r = order::solve_report(&geo);
                times.push(t.elapsed().as_secs_f64() * 1e3);
            }
            times.sort_by(|a, b| a.total_cmp(b));
            let ms = times[1];
            println!(
                "| {name} | {strokes} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.3} | {:.3} | {ms:.1} |",
                r.naive,
                r.nearest_neighbour,
                r.two_opt,
                r.or_opt,
                r.three_opt,
                r.ils,
                r.ils / r.naive,
                r.ils / r.three_opt,
            );
        }
    }
}
