//! owb-import — file -> Geo: text/Hershey, SVG, DXF, mesh (STL/OBJ/GLB), G-code,
//! raster trace, parametric, CSV.
//!
//! CONTRACT (frozen signatures). Implement bodies + tests per tasks/<id>.md.

pub mod cache;
pub mod dxf;
pub mod gcode;
pub mod mesh;
pub mod parametric;
pub mod raster;
pub mod svg;
pub mod text;
pub mod waypoints;

use owb_core::geo::Geo;

#[derive(Debug, Clone, PartialEq)]
pub struct ImportOptions {
    /// Flattening / simplification tolerance (normalised units).
    pub tolerance: f64,
    /// Text height in normalised units.
    pub height: f64,
    /// Mesh feature-edge threshold, degrees.
    pub feature_angle_deg: f64,
    /// G-code: keep rapid (G0) moves as dim strokes.
    pub keep_rapids: bool,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            tolerance: 0.002,
            height: 1.0,
            feature_angle_deg: 30.0,
            keep_rapids: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportError(pub String);

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ImportError {}

pub type ImportResult = Result<Geo, ImportError>;

/// Map a lowercase extension (no dot) to its importer.
///
/// `ext` is matched case-insensitively; unknown extensions yield `None`.
pub fn importer_for(ext: &str) -> Option<fn(&[u8], &ImportOptions) -> ImportResult> {
    match ext.to_ascii_lowercase().as_str() {
        "svg" => Some(svg::import),
        "dxf" => Some(dxf::import),
        "gcode" | "nc" => Some(gcode::import),
        "stl" => Some(import_stl),
        "obj" => Some(import_obj),
        "glb" => Some(import_glb),
        "png" | "jpg" | "jpeg" => Some(raster::import),
        "csv" => Some(waypoints::import),
        _ => None,
    }
}

// Mesh importers need the extension at the call site; `fn` items cannot capture
// it, so each mesh extension gets a thin non-capturing shim.

fn import_stl(bytes: &[u8], opts: &ImportOptions) -> ImportResult {
    mesh::import(bytes, "stl", opts)
}

fn import_obj(bytes: &[u8], opts: &ImportOptions) -> ImportResult {
    mesh::import(bytes, "obj", opts)
}

fn import_glb(bytes: &[u8], opts: &ImportOptions) -> ImportResult {
    mesh::import(bytes, "glb", opts)
}
