//! SVG importer.
//!
//! `usvg` resolves everything that is hard about SVG for us — transforms, units,
//! `viewBox`, CSS, `use`, nested `<svg>`, basic shapes → paths, arcs → cubics and
//! text → outlines — leaving only one job here: turn resolved paths into
//! polylines. Every subpath becomes one `Stroke` (fill-only and stroke-only
//! subpaths both count, because the beam draws outlines and there is no fill),
//! `z = 0`, and coordinates stay in SVG user units — normalisation into the
//! scope frame is `geom::fit`'s job.
//!
//! # Coordinate convention: the geometry is y-up
//!
//! Every importer in this crate hands **y-up** geometry to `Geo`, the frame's
//! world convention: `owb_sim::beam` deposits at
//! `row = (y * 0.5 + 0.5) * (res - 1)` with row 0 at the *top* of the raster, so
//! `+y` looks **down** the tube, and `owb render` / `owb convert` apply the one
//! `to_screen` reflection that bridges world `y` and screen `y`.
//!
//! SVG user space is the opposite: its origin is the top-left corner and `y`
//! grows **downwards**. The coordinate system is therefore flipped on import —
//! [`p3`] and [`xy`] negate `y` — so an element drawn at the top of the picture
//! gets the *largest* `y` of the drawing: a `<rect y="0" height="10">` inside a
//! 100×100 viewBox spans `y ∈ [-10, 0]`, not `[0, 10]`. `usvg` normalises the
//! viewBox onto `0..size`, so the top edge of the viewBox is `y = 0` and the
//! rest of the drawing hangs below it in negative `y` (geometry drawn past the
//! top edge keeps its positive `y`). A reflection is an isometry, so lengths,
//! weights, tolerances and point counts are exactly the user-unit values; only
//! the sign of `y` changes.
//!
//! `<text>` is handed to usvg together with the host font database; when the
//! requested family cannot be resolved the text is dropped silently by usvg and
//! contributes no geometry, which is the documented fallback for this importer.
//!
//! `group` is the index of the top-level element under the SVG root that owns
//! the subpath (saturating at `u16::MAX`), so a single-root document — by far
//! the common case — is entirely group 0.
//!
//! Contract: malformed bytes give `Err(ImportError)`, never a panic; an input
//! with no geometry gives an empty `Geo`.

use std::sync::{Arc, OnceLock};

use owb_core::geo::{Geo, GeoBuilder, P3};
use usvg::tiny_skia_path::{PathSegment, Point};

use crate::{ImportError, ImportOptions, ImportResult};

/// Time weight of imported SVG geometry. SVG carries no feed/velocity
/// information, so every stroke costs the same per unit length.
const WEIGHT: f32 = 1.0;

/// Recursion cap for Bézier flattening. At `tol = 1e-6` user units a curve
/// needs ~13 levels of subdivision; 16 leaves headroom while bounding the work
/// a degenerate control polygon could otherwise cause.
const MAX_DEPTH: u32 = 16;

/// Flattening tolerance used when `ImportOptions::tolerance` is unusable
/// (NaN, zero or negative). Matches `ImportOptions::default()`.
const FALLBACK_TOL: f64 = 0.002;

/// Smallest tolerance honoured, in user units; below this the point count grows
/// without visible benefit.
const MIN_TOL: f64 = 1e-6;

type P2 = (f64, f64);

pub fn import(bytes: &[u8], opts: &ImportOptions) -> ImportResult {
    // An empty (or whitespace-only) document is "no geometry", not malformed
    // input: usvg would reject it as an XML parse error.
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Geo::new());
    }

    let tree = parse(bytes)?;

    let tol = flatten_tolerance(opts.tolerance);
    let mut out = GeoBuilder::new();
    for (i, node) in tree.root().children().iter().enumerate() {
        walk(node, top_level_group(i), tol, &mut out);
    }
    Ok(out.build())
}

/// Group id of the `i`-th child of the SVG root.
fn top_level_group(i: usize) -> u16 {
    u16::try_from(i).unwrap_or(u16::MAX)
}

fn flatten_tolerance(t: f64) -> f64 {
    if !t.is_finite() || t <= 0.0 {
        FALLBACK_TOL
    } else {
        t.max(MIN_TOL)
    }
}

/// Font database for the parse: the host's fonts, scanned once per process.
///
/// `<text>` is resolved to outlines by usvg, which needs fonts for it. A host
/// with no usable font (or a `font-family` the database cannot match) simply
/// yields no text geometry — usvg drops the element and we never see it, so
/// text is ignored silently rather than failing the import.
fn system_fonts() -> Arc<usvg::fontdb::Database> {
    static DB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();
        Arc::new(db)
    })
    .clone()
}

fn parse(bytes: &[u8]) -> Result<usvg::Tree, ImportError> {
    let opts = usvg::Options {
        fontdb: system_fonts(),
        ..Default::default()
    };
    usvg::Tree::from_data(bytes, &opts).map_err(|e| ImportError(format!("svg: {e}")))
}

/// Recursively collect geometry. `group` is inherited from the top-level
/// element that started the walk.
fn walk(node: &usvg::Node, group: u16, tol: f64, out: &mut GeoBuilder) {
    match node {
        usvg::Node::Group(g) => {
            for child in g.children() {
                walk(child, group, tol, out);
            }
        }
        usvg::Node::Path(p) => {
            if p.is_visible() {
                emit_path(p.data(), p.abs_transform(), group, tol, out);
            }
        }
        // `usvg` lays text out and converts it to ordinary outline paths, which
        // hang off `flattened()`; an unresolved font just leaves it empty.
        usvg::Node::Text(t) => {
            for child in t.flattened().children() {
                walk(child, group, tol, out);
            }
        }
        // A raster `<image>` has no vector geometry.
        usvg::Node::Image(_) => {}
    }
}

/// Flatten one resolved path and emit one stroke per subpath.
fn emit_path(
    data: &usvg::tiny_skia_path::Path,
    ts: usvg::tiny_skia_path::Transform,
    group: u16,
    tol: f64,
    out: &mut GeoBuilder,
) {
    // Apply the absolute transform first, so flattening happens in the units the
    // geometry is finally drawn in and `tol` means what the caller expects.
    let path = if ts.is_identity() {
        data.clone()
    } else {
        match data.clone().transform(ts) {
            Some(p) => p,
            // A transform producing non-finite coordinates: nothing to draw.
            None => return,
        }
    };

    let mut cur: Vec<P3> = Vec::new();
    let mut closed = false;
    for seg in path.segments() {
        match seg {
            PathSegment::MoveTo(p) => {
                emit_subpath(&mut cur, closed, group, out);
                closed = false;
                cur.push(p3(p));
            }
            PathSegment::LineTo(p) => cur.push(p3(p)),
            PathSegment::QuadTo(c, p) => {
                let from = current(&cur);
                flatten_quad(from, xy(c), xy(p), tol, MAX_DEPTH, &mut cur);
            }
            PathSegment::CubicTo(c1, c2, p) => {
                let from = current(&cur);
                flatten_cubic(from, xy(c1), xy(c2), xy(p), tol, MAX_DEPTH, &mut cur);
            }
            PathSegment::Close => {
                closed = true;
                emit_subpath(&mut cur, closed, group, out);
                closed = false;
            }
        }
    }
    emit_subpath(&mut cur, closed, group, out);
}

/// Emit the subpath collected so far (if it can be drawn) and reset `pts`.
fn emit_subpath(pts: &mut Vec<P3>, closed: bool, group: u16, out: &mut GeoBuilder) {
    let mut clean: Vec<P3> = Vec::with_capacity(pts.len());
    for &p in pts.iter() {
        if clean.last() != Some(&p) {
            clean.push(p);
        }
    }
    // A closed stroke implies its closing segment (`Stroke::length` adds it), so
    // drop an explicit final point that merely repeats the start.
    if closed && clean.len() > 2 && clean.first() == clean.last() {
        clean.pop();
    }
    if clean.len() >= 2 {
        if closed {
            out.stroke_closed(clean, WEIGHT, group);
        } else {
            out.stroke(clean, WEIGHT, group);
        }
    }
    pts.clear();
}

/// `usvg` point -> `Geo` point. **`y` is negated**: SVG user space is y-down,
/// `Geo` is y-up (see the module header).
fn p3(p: Point) -> P3 {
    [p.x as f64, -(p.y as f64), 0.0]
}

/// `usvg` point -> the 2D form the flattening helpers work in (y-up, as `p3`).
fn xy(p: Point) -> P2 {
    (p.x as f64, -(p.y as f64))
}

fn current(pts: &[P3]) -> P2 {
    match pts.last() {
        Some(p) => (p[0], p[1]),
        // `tiny_skia_path` guarantees every contour opens with a MoveTo; this is
        // only a defensive fallback that keeps the importer panic-free.
        None => (0.0, 0.0),
    }
}

fn mid(a: P2, b: P2) -> P2 {
    ((a.0 + b.0) * 0.5, (a.1 + b.1) * 0.5)
}

/// Distance from `p` to the chord `a`–`b` (or to `a` when the chord is degenerate).
fn dist_to_chord(p: P2, a: P2, b: P2) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let (px, py) = (p.0 - a.0, p.1 - a.1);
    let len2 = dx * dx + dy * dy;
    if len2 <= f64::MIN_POSITIVE {
        (px * px + py * py).sqrt()
    } else {
        // |cross| / |chord|
        (px * dy - py * dx).abs() / len2.sqrt()
    }
}

/// Adaptive quadratic flattening: subdivide until the control point is within
/// `tol` of the chord (or the depth budget runs out).
fn flatten_quad(p0: P2, p1: P2, p2: P2, tol: f64, depth: u32, out: &mut Vec<P3>) {
    if depth == 0 || dist_to_chord(p1, p0, p2) <= tol {
        out.push([p2.0, p2.1, 0.0]);
        return;
    }
    let a = mid(p0, p1);
    let b = mid(p1, p2);
    let m = mid(a, b);
    flatten_quad(p0, a, m, tol, depth - 1, out);
    flatten_quad(m, b, p2, tol, depth - 1, out);
}

/// Adaptive cubic flattening: both control points must sit within `tol` of the
/// chord for the curve to count as flat.
fn flatten_cubic(p0: P2, p1: P2, p2: P2, p3: P2, tol: f64, depth: u32, out: &mut Vec<P3>) {
    if depth == 0 || (dist_to_chord(p1, p0, p3) <= tol && dist_to_chord(p2, p0, p3) <= tol) {
        out.push([p3.0, p3.1, 0.0]);
        return;
    }
    let a = mid(p0, p1);
    let b = mid(p1, p2);
    let c = mid(p2, p3);
    let d = mid(a, b);
    let e = mid(b, c);
    let m = mid(d, e);
    flatten_cubic(p0, a, d, m, tol, depth - 1, out);
    flatten_cubic(m, e, c, p3, tol, depth - 1, out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::StrokeId;

    fn import_str(s: &str) -> Geo {
        match import(s.as_bytes(), &ImportOptions::default()) {
            Ok(g) => g,
            Err(e) => panic!("expected a successful import, got {e}"),
        }
    }

    fn bounds(g: &Geo) -> ((f64, f64), (f64, f64)) {
        let (lo, hi) = g.bbox().expect("geometry with a bounding box");
        ((lo[0], lo[1]), (hi[0], hi[1]))
    }

    fn points(g: &Geo) -> usize {
        g.strokes.iter().map(|s| s.pts.len()).sum()
    }

    const RECT_AND_CIRCLE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
  <rect x="0" y="0" width="100" height="100" fill="none" stroke="black" stroke-width="1"/>
  <circle cx="50" cy="50" r="50" fill="none" stroke="black" stroke-width="1"/>
</svg>"#;

    const RECT_10: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
  <rect x="0" y="0" width="10" height="10" fill="none" stroke="black"/>
</svg>"#;

    const RECT_10_SHIFTED: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
  <g transform="translate(50 0)">
    <rect x="0" y="0" width="10" height="10" fill="none" stroke="black"/>
  </g>
</svg>"#;

    /// A triangle pointing **up** on the canvas: apex at user `y = -20` (above
    /// the viewBox's top edge), base at `y = 60`. In SVG user units the apex has
    /// the *smallest* y; after the import flip it must carry the *largest*.
    const UP_TRIANGLE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
  <path d="M50 -20 L90 60 L10 60 Z" fill="none" stroke="black"/>
</svg>"#;

    #[test]
    fn svg_rect_and_circle_give_two_strokes_bbox_0_100() {
        let g = import_str(RECT_AND_CIRCLE);
        assert_eq!(g.strokes.len(), 2, "one stroke per subpath");
        assert!(g.strokes.iter().all(|s| s.closed));
        let ((x0, y0), (x1, y1)) = bounds(&g);
        assert!(x0.abs() < 1e-6, "min x = {x0}");
        // y-up: the viewBox's top edge is y = 0, the bottom is y = -100.
        assert!((y0 + 100.0).abs() < 1e-6, "min y = {y0}");
        assert!((x1 - 100.0).abs() < 1e-6, "max x = {x1}");
        assert!(y1.abs() < 1e-6, "max y = {y1}");
        assert_eq!(g.strokes[0].pts[0][2], 0.0, "2D import stays at z = 0");
        // The rect ring is a plain 4-point ring; the circle is flattened.
        assert_eq!(g.strokes[0].pts.len(), 4);
        assert!(g.strokes[1].pts.len() > 8);
    }

    #[test]
    fn svg_rect_y_zero_to_ten_becomes_y_minus_ten_to_zero() {
        // The y-up convention in its smallest form: a rect in the top-left
        // corner of a 100×100 viewBox keeps its x range and flips its y range,
        // so `y = 0..10` in user units is `y = -10..0` in `Geo`.
        let g = import_str(RECT_10);
        assert_eq!(g.strokes.len(), 1);
        let ((x0, y0), (x1, y1)) = bounds(&g);
        assert_eq!((x0, y0), (0.0, -10.0), "x0/y0");
        assert_eq!((x1, y1), (10.0, 0.0), "x1/y1");
    }

    #[test]
    fn svg_up_triangle_at_the_top_of_the_viewbox_has_positive_y_max() {
        // The orientation check the bug report asks for: a triangle that points
        // up on the canvas must have its apex at `y_max`, not at `y_min`. Its
        // apex reaches above the viewBox's top edge (the y-up origin), so that
        // maximum is strictly positive, while the base — drawn 60 units down the
        // canvas — is the negative `y_min`. A y-down import would mirror this:
        // apex at `y_min = -20`, base at `y_max = 60`.
        let g = import_str(UP_TRIANGLE);
        assert_eq!(g.strokes.len(), 1, "one closed triangle -> one stroke");
        let pts = &g.strokes[0].pts;
        assert_eq!(pts.len(), 3, "the start point is implied by `closed`");

        let ((x0, y0), (x1, y1)) = bounds(&g);
        assert!((x0 - 10.0).abs() < 1e-6, "min x = {x0}");
        assert!((x1 - 90.0).abs() < 1e-6, "max x = {x1}");
        assert!(
            y1 > 0.0,
            "the apex must sit above the viewBox's top edge: y_max = {y1}"
        );
        assert!((y1 - 20.0).abs() < 1e-6, "apex y = {y1}");
        assert!((y0 + 60.0).abs() < 1e-6, "base y = {y0}");

        // The apex is the point carrying that maximum; the two base corners are
        // the lowest points of the drawing.
        let apex = pts
            .iter()
            .max_by(|a, b| a[1].total_cmp(&b[1]))
            .expect("the triangle has points");
        assert!(
            (apex[0] - 50.0).abs() < 1e-6 && (apex[1] - 20.0).abs() < 1e-6,
            "the highest point must be the apex (50, 20), got {apex:?}"
        );
        assert_eq!(
            pts.iter().filter(|p| p[1] < -59.0).count(),
            2,
            "the two base corners are at the bottom: {pts:?}"
        );
    }

    #[test]
    fn svg_group_translate_shifts_geometry_by_50() {
        let plain = import_str(RECT_10);
        let shifted = import_str(RECT_10_SHIFTED);
        assert_eq!(plain.strokes.len(), 1);
        assert_eq!(shifted.strokes.len(), 1);

        let ((px0, py0), (px1, py1)) = bounds(&plain);
        let ((sx0, sy0), (sx1, sy1)) = bounds(&shifted);
        assert!((sx0 - px0 - 50.0).abs() < 1e-6, "dx min = {}", sx0 - px0);
        assert!((sx1 - px1 - 50.0).abs() < 1e-6, "dx max = {}", sx1 - px1);
        assert!((sy0 - py0).abs() < 1e-6, "y must not move");
        assert!((sy1 - py1).abs() < 1e-6, "y must not move");
        assert!(
            shifted.strokes[0].pts.iter().all(|p| p[0] >= 50.0 - 1e-6),
            "every point moved right by 50"
        );
    }

    #[test]
    fn svg_garbage_bytes_are_err_not_panic() {
        let cases: [&[u8]; 5] = [
            b"this is not xml at all",
            b"<svg><rect",
            b"\x00\x01\x02\x03",
            b"<?xml version=\"1.0\"?><svg><path d=\"M0 0 L\"",
            &[0xff, 0xd8, 0xff, 0xe0],
        ];
        for bytes in cases {
            let got = import(bytes, &ImportOptions::default());
            let err = got.expect_err("malformed SVG must not import");
            assert!(!err.0.is_empty(), "the error message should say something");
        }
    }

    #[test]
    fn svg_without_geometry_is_empty_geo() {
        let g = import_str(r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"/>"#);
        assert!(g.is_empty());
        assert!(g.bbox().is_none());
        // Zero-byte / whitespace input is "empty", not "malformed".
        assert!(import(b"", &ImportOptions::default()).unwrap().is_empty());
        assert!(import(b"  \n\t ", &ImportOptions::default())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn svg_subpaths_become_separate_strokes() {
        let doc = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
  <path d="M0 0 L10 0 L10 10 M20 20 L30 20 L30 30" fill="none" stroke="black"/>
</svg>"#;
        let g = import_str(doc);
        assert_eq!(g.strokes.len(), 2, "two subpaths -> two strokes");
        assert!(g.strokes.iter().all(|s| s.pts.len() == 3 && !s.closed));
        let ((x0, y0), (x1, y1)) = bounds(&g);
        assert_eq!((x0, y0), (0.0, -30.0));
        assert_eq!((x1, y1), (30.0, 0.0));
    }

    #[test]
    fn svg_fill_only_and_stroke_only_both_count() {
        let doc = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
  <rect x="0" y="0" width="10" height="10" fill="black" stroke="none"/>
  <rect x="20" y="0" width="10" height="10" fill="none" stroke="black"/>
</svg>"#;
        let g = import_str(doc);
        assert_eq!(g.strokes.len(), 2, "the beam draws outlines either way");
    }

    #[test]
    fn svg_closed_subpath_is_a_closed_stroke() {
        let g = import_str(RECT_10);
        assert_eq!(g.strokes.len(), 1);
        let s = &g.strokes[0];
        assert!(s.closed);
        assert_eq!(s.pts.len(), 4, "the start point is implied, not repeated");
        assert!(
            (s.length() - 40.0).abs() < 1e-9,
            "perimeter = {}",
            s.length()
        );
    }

    #[test]
    fn svg_top_level_groups_are_numbered() {
        let doc = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
  <g transform="translate(0 0)"><rect x="0" y="0" width="10" height="10"/></g>
  <g transform="translate(20 0)"><rect x="0" y="0" width="10" height="10"/></g>
</svg>"#;
        let g = import_str(doc);
        assert_eq!(g.strokes.len(), 2);
        assert_eq!(g.strokes[0].group, 0);
        assert_eq!(g.strokes[1].group, 1);
    }

    #[test]
    fn svg_tolerance_controls_curve_detail() {
        let fine = import(
            RECT_AND_CIRCLE.as_bytes(),
            &ImportOptions {
                tolerance: 0.001,
                ..Default::default()
            },
        )
        .unwrap();
        let coarse = import(
            RECT_AND_CIRCLE.as_bytes(),
            &ImportOptions {
                tolerance: 1.0,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            points(&fine) > points(&coarse),
            "tolerance 0.001 -> {} pts, tolerance 1.0 -> {} pts",
            points(&fine),
            points(&coarse)
        );
        // Loosening the tolerance must not move the cardinal extremes.
        let ((fx0, fy0), (fx1, fy1)) = bounds(&fine);
        let ((cx0, cy0), (cx1, cy1)) = bounds(&coarse);
        assert!((fx0 - cx0).abs() < 1e-6 && (fy0 - cy0).abs() < 1e-6);
        assert!((fx1 - cx1).abs() < 1e-6 && (fy1 - cy1).abs() < 1e-6);

        // ... and the fine polyline must actually hug the circle: every chord
        // midpoint stays within the flattening tolerance of r = 50 (plus the
        // ~0.3 % error of the cubic arc approximation usvg emits). The circle is
        // centred on (50, -50): `cx = cy = 50` in y-down user units.
        let circle = fine
            .strokes
            .iter()
            .find(|s| s.closed && s.pts.len() > 8)
            .expect("the flattened circle");
        for w in circle.pts.windows(2) {
            let mid = ((w[0][0] + w[1][0]) * 0.5, (w[0][1] + w[1][1]) * 0.5);
            let r = ((mid.0 - 50.0).powi(2) + (mid.1 + 50.0).powi(2)).sqrt();
            assert!((r - 50.0).abs() < 0.05, "chord midpoint radius = {r}");
        }
    }

    #[test]
    fn svg_viewbox_scale_is_applied() {
        let doc = r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200" viewBox="0 0 100 100">
  <rect x="0" y="0" width="10" height="10" fill="none" stroke="black"/>
</svg>"#;
        let ((x0, y0), (x1, y1)) = bounds(&import_str(doc));
        // 10 user units at scale 2: x 0..20, and y-up 0..-20 hanging under the top.
        assert_eq!((x0, y0), (0.0, -20.0));
        assert!((x1 - 20.0).abs() < 1e-6, "x scale = {x1}/10");
        assert!(y1.abs() < 1e-6, "y scale = {y1}/10");
    }

    #[test]
    fn svg_text_node_does_not_abort_the_import() {
        // `<text>` becomes outlines only when the host font database can resolve
        // the requested family, and it is dropped silently otherwise. Either way
        // the other geometry must survive and nothing may panic.
        let doc = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
  <text x="0" y="50" font-size="10" fill="black">Hi</text>
  <rect x="0" y="0" width="10" height="10" fill="none" stroke="black"/>
</svg>"#;
        let g = import_str(doc);
        assert!(
            g.strokes.iter().any(|s| {
                s.pts
                    .iter()
                    .all(|p| p[0] <= 10.0 && (-10.0..=0.0).contains(&p[1]))
            }),
            "the rect must still be there, at y in [-10, 0]"
        );
    }

    #[test]
    fn svg_arc_and_nested_transforms() {
        // `A` segments arrive as cubics from usvg; nested `<g>` transforms must
        // compose (translate(10 10) then translate(5 0) = +15 on x).
        let doc = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
  <g transform="translate(10 10)"><g transform="translate(5 0)">
    <path d="M0 0 A10 10 0 0 1 20 0" fill="none" stroke="black"/>
  </g></g>
</svg>"#;
        let g = import_str(doc);
        assert_eq!(g.strokes.len(), 1);
        let ((x0, y0), (x1, y1)) = bounds(&g);
        assert!((x0 - 15.0).abs() < 1e-6, "arc start x = {x0}");
        assert!((x1 - 35.0).abs() < 1e-6, "arc end x = {x1}");
        assert!(
            (y1 - y0 - 10.0).abs() < 1e-6,
            "semicircle height = {}",
            y1 - y0
        );
        assert!(g.strokes[0].pts.len() > 8, "the arc is tessellated");
        // The semicircle bulges over the top of its chord (`sweep-flag` 1 takes
        // the positive angle direction, which in y-down user space means above
        // the chord), so in y-up geometry the apex is the *highest* point: the
        // chord sits at y = -10 and the apex reaches y = 0 — not the reverse.
        let apex = g.strokes[0]
            .pts
            .iter()
            .map(|p| p[1])
            .fold(f64::MIN, f64::max);
        assert!(apex.abs() < 1e-6, "apex y = {apex}, chord at -10");
        assert!(y0 < y1, "the apex must be above the chord");
    }

    #[test]
    fn svg_degenerate_subpaths_do_not_panic() {
        // Zero-length, single-point and empty subpaths, plus a huge transform:
        // all legal SVG, none of it drawable.
        let doc = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
  <path d="M0 0" fill="none" stroke="black"/>
  <path d="M5 5 Z" fill="none" stroke="black"/>
  <path d="M10 10 L10 10" fill="none" stroke="black"/>
  <path d="" fill="none" stroke="black"/>
  <g transform="scale(100000 100000)"><path d="M0 0 L0.0001 0" stroke="black"/></g>
</svg>"#;
        let g = import_str(doc);
        assert!(
            g.strokes.iter().all(|s| s.pts.len() >= 2),
            "a stroke always has two distinct points"
        );
    }

    #[test]
    fn svg_ids_weights_and_version_are_canonical() {
        let g = import_str(RECT_AND_CIRCLE);
        assert_eq!(g.version, 1);
        for (i, s) in g.strokes.iter().enumerate() {
            assert_eq!(s.id, StrokeId(i as u32), "ids are sequential");
            assert_eq!(s.weight, 1.0, "SVG geometry is unweighted");
            assert!(s.pts.iter().all(|p| p[2] == 0.0), "z = 0");
        }
    }
}
