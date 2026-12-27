//! Heap profile (dhat) of the representative CLI path: Hershey text -> fit ->
//! scan -> ScopeSim::render_rgb at 512² with the photoreal look.
//!
//! `cargo run --release --example dhat_smoke` from `perf/`; writes
//! `dhat-heap.json` (view at https://nnethercote.github.io/dh_view/dh_view.html)
//! and prints the summary on exit.

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use owb_import::ImportOptions;
use owb_scan::ScanParams;
use owb_sim::{CrtLook, ScopeProfile, ScopeSim};

fn main() {
    let _profiler = dhat::Profiler::new_heap();

    let geo = owb_import::text::hershey("OWB", &ImportOptions::default()).expect("hershey");
    let fitted = owb_geom::fit::fit(&geo, 0.08);
    let p = ScanParams::new(1600, 96_000.0);
    let frame = owb_scan::scan::scan(&fitted, &p, 0, 0);

    let profile = ScopeProfile::ideal_dc();
    let look = CrtLook {
        res: 512,
        ..CrtLook::default()
    };
    let mut sim = ScopeSim::with_look(&profile, look);
    let img = sim.render_rgb(&frame);

    println!("frame n = {}, image = {} bytes", frame.n, img.len());
}
