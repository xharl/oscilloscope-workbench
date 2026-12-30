//! Shared fixtures for the `owb` performance harness.
//!
//! Everything reads the repository's own showcase assets (`tests/data/showcase/`),
//! so every benchmark measures a real document and not a toy input.

use std::path::PathBuf;

use owb_core::geo::{Geo, GeoBuilder};
use owb_import::ImportOptions;

/// Repository root (the parent of `perf/`).
pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("perf/ has a repository root above it")
        .to_path_buf()
}

/// Raw bytes of one file in `tests/data/showcase/assets/`.
pub fn asset_bytes(name: &str) -> Vec<u8> {
    let p = repo_root()
        .join("tests")
        .join("data")
        .join("showcase")
        .join("assets")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

/// Text of `tests/data/showcase/showcase.owb`.
pub fn showcase_src() -> String {
    let p = repo_root().join("tests/data/showcase/showcase.owb");
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

/// Text of a harness-only document in `perf/fixtures/` (not a product fixture).
pub fn fixture_src(name: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(name);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

/// The static-morph project: two `motion = off` sides (`plate-a` text, `plate-b` text),
/// `cue0` a 4-beat cut and `cue1` an 8-beat cue with a 4-beat `morph` — so every frame in
/// `[4, 8)` takes the correspondence path with both sides unchanged (issue #49's hit case,
/// issue #54's bench fixture). The bench turns motion on for one side in code to get the
/// moving contrast from the same geometry.
pub fn static_morph_src() -> String {
    fixture_src("morph-static.owb")
}

/// Hershey text `OWB` — the app's default source.
pub fn text_geo() -> Geo {
    owb_import::text::hershey("OWB", &ImportOptions::default()).expect("hershey OWB")
}

/// The showcase DXF board (a few hundred strokes) — the geometry fixture.
pub fn dxf_geo() -> Geo {
    owb_import::dxf::import(&asset_bytes("board.dxf"), &ImportOptions::default())
        .expect("dxf board")
}

/// Import path for an asset name, relative to the repository root (the form
/// the showcase project and the CLI's `import-*` nodes expect).
pub fn asset_rel(name: &str) -> String {
    format!("tests/data/showcase/assets/{name}")
}

/// Deterministic LCG draw in `[0, 1)` (no wall clock, no `rand` dependency).
fn unit(state: &mut u64) -> f64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    ((*state >> 33) as f64) / 4_294_967_296.0
}

/// Issue #38 ordering fixture: exactly `strokes` short random strokes in a 20 x 20 box
/// (fixed seed; each stroke is a 0.05..0.30 long segment at a random angle). Organic
/// scatter, so the tour can exploit both nearest-neighbour structure and stroke reversal.
pub fn order_scatter(strokes: usize) -> Geo {
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut b = GeoBuilder::new();
    for _ in 0..strokes {
        let x = unit(&mut state) * 20.0 - 10.0;
        let y = unit(&mut state) * 20.0 - 10.0;
        let a = unit(&mut state) * std::f64::consts::TAU;
        let len = 0.05 + unit(&mut state) * 0.25;
        b.polyline(&[(x, y), (x + len * a.cos(), y + len * a.sin())], 1.0, 0);
    }
    b.build()
}

/// Issue #38 ordering fixture, text-like: exactly `strokes` glyph strokes (three per
/// character, an `A`-like pair of legs + crossbar on a 40-glyph line grid with a
/// deterministic ink jitter) — the shape of the app's real work.
pub fn order_text(strokes: usize) -> Geo {
    const PER_LINE: usize = 40;
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut b = GeoBuilder::new();
    let mut i = 0usize;
    while i < strokes {
        let g = i / 3;
        let (col, row) = (g % PER_LINE, g / PER_LINE);
        let x = col as f64 * 1.2;
        let y = -(row as f64) * 2.0;
        let wide = 0.6 + 0.6 * unit(&mut state);
        let tall = 0.8 + 0.5 * unit(&mut state);
        let bar = 0.25 + 0.4 * unit(&mut state);
        if i < strokes {
            b.polyline(&[(x, y), (x + wide * 0.5, y + tall)], 1.0, 0);
            i += 1;
        }
        if i < strokes {
            b.polyline(&[(x + wide * 0.5, y + tall), (x + wide, y)], 1.0, 0);
            i += 1;
        }
        if i < strokes {
            b.polyline(
                &[
                    (x + wide * 0.2, y + tall * bar),
                    (x + wide * 0.8, y + tall * bar),
                ],
                1.0,
                0,
            );
            i += 1;
        }
    }
    b.build()
}
