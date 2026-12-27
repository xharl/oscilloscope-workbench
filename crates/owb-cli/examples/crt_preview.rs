//! Manual preview helper: text → scan → photoreal CRT PNG.
//!
//! ```text
//! cargo run --release -p owb-cli --example crt_preview -- HELLO /tmp/crt.png [frames] [res]
//! ```
//!
//! Uses the same pipeline as `owb render` (Hershey text → fit → to_screen → scan) and the
//! default `CrtLook`; frames accumulate on the phosphorus so `frames` controls exposure.

use std::path::PathBuf;

use owb_core::geo::Geo;
use owb_geom::fit::fit;
use owb_import::text::hershey;
use owb_import::ImportOptions;
use owb_scan::{scan_frame, ScanParams};
use owb_sim::render::save_png_rgb;
use owb_sim::{CrtLook, ScopeProfile, ScopeSim};

fn to_screen(geo: &Geo) -> Geo {
    let mut out = geo.clone();
    for stroke in &mut out.strokes {
        for p in &mut stroke.pts {
            p[1] = -p[1];
        }
    }
    out.bump();
    out
}

fn main() {
    let mut args = std::env::args().skip(1);
    let text = args.next().unwrap_or_else(|| "HELLO".into());
    let out: PathBuf = args
        .next()
        .unwrap_or_else(|| "/tmp/owb-crt-preview.png".into())
        .into();
    let frames: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(8);
    let res: u32 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1024);

    let fs = 96_000.0;
    let fps = 60.0;
    let n = (fs / fps) as u32;

    let geo = hershey(&text, &ImportOptions::default()).expect("lay out text");
    let fitted = to_screen(&fit(&geo, 0.08));
    let params = ScanParams::new(n, fs);

    let mut profile = ScopeProfile::ideal_dc();
    profile.res = res;
    profile.fs = fs;
    let look = CrtLook {
        res,
        ..CrtLook::default()
    };
    let mut sim = ScopeSim::with_look(&profile, look);

    let mut img = Vec::new();
    for k in 0..frames as u64 {
        let frame = scan_frame(&fitted, &params, k, 0);
        img = sim.render_rgb(&frame);
    }
    save_png_rgb(&out, res, &img).expect("write png");
    println!(
        "crt_preview: {text:?} ({} strokes) -> {frames} frames, {res}x{res} -> {}",
        fitted.strokes.len(),
        out.display()
    );
}
