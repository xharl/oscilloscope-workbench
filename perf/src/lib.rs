//! Shared fixtures for the `owb` performance harness.
//!
//! Everything reads the repository's own showcase assets (`tests/data/showcase/`),
//! so every benchmark measures a real document and not a toy input.

use std::path::PathBuf;

use owb_core::geo::Geo;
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
