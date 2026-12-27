//! Hatch fill of closed strokes.
//!
//! Every closed stroke is a polygon; the filled region is the even-odd
//! interior of all of them together, so an inner contour punches a hole in an
//! outer one regardless of winding. The polygons are rotated by `-angle_deg`
//! (scan lines horizontal), intersected with the scan lines `y = k * spacing`,
//! the crossings are sorted by `x` and paired (`0..1`, `2..3`, ... — the
//! even-odd rule), and the paired segments are rotated back. Each segment is
//! emitted as one open two-point stroke.
//!
//! Scan lines that coincide with the polygon's bounding box are not hatched
//! (they lie on the outline, not in the interior), edges parallel to the scan
//! lines are skipped, and a vertex exactly on a scan line is counted once per
//! half-open edge, so the parity stays consistent. Zero-length pairs that a
//! tangential vertex produces are dropped.
//!
//! Output ids start at `geo.next_id()` (via `GeoBuilder::from_geo`), weight is
//! `1.0`, group is `0` and `closed` is `false`. A non-positive or non-finite
//! `spacing` — or a non-finite `angle_deg` — yields a geometry with an empty
//! stroke list instead of panicking; the output version is bumped once on
//! every path.

use std::cmp::Ordering;

use owb_core::geo::{Geo, GeoBuilder};

/// Scan-line hatch of the closed strokes of `geo` (even-odd fill).
///
/// Open strokes and closed strokes with fewer than three points are ignored.
/// `spacing` is the perpendicular distance between hatch lines in geo units;
/// `angle_deg` is the direction of the lines, counter-clockwise from `+x`.
pub fn hatch(geo: &Geo, spacing: f64, angle_deg: f64) -> Geo {
    if !spacing.is_finite() || spacing <= 0.0 || !angle_deg.is_finite() {
        return empty_from(geo);
    }

    let polygons = closed_polygons(geo);
    if polygons.is_empty() {
        return empty_from(geo);
    }

    let (sin_a, cos_a) = angle_deg.to_radians().sin_cos();
    // R(-angle): world -> hatch space, where hatch lines are horizontal.
    let to_hatch = |x: f64, y: f64| (x * cos_a + y * sin_a, -x * sin_a + y * cos_a);
    // R(+angle): hatch space -> world.
    let to_world = |x: f64, y: f64| (x * cos_a - y * sin_a, x * sin_a + y * cos_a);

    // Polygon edges in hatch space; edges parallel to the scan lines (exactly
    // horizontal there) are dropped so they cannot be counted as crossings.
    let mut edges: Vec<Edge> = Vec::new();
    let (mut y_lo, mut y_hi) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut x_lo, mut x_hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for poly in &polygons {
        let n = poly.len();
        for i in 0..n {
            let (ax, ay) = to_hatch(poly[i].0, poly[i].1);
            let (bx, by) = to_hatch(poly[(i + 1) % n].0, poly[(i + 1) % n].1);
            y_lo = y_lo.min(ay).min(by);
            y_hi = y_hi.max(ay).max(by);
            x_lo = x_lo.min(ax).min(bx);
            x_hi = x_hi.max(ax).max(bx);
            if ay != by {
                edges.push(Edge { ax, ay, bx, by });
            }
        }
    }

    let mut builder = GeoBuilder::from_geo(geo);

    if y_hi > y_lo && !edges.is_empty() {
        // Keep the scan lines strictly inside the rotated bounding box: the
        // grid lines on the box are the outline itself.
        let tol = (y_hi - y_lo) * 1e-12;
        let k_lo = ((y_lo + tol) / spacing).ceil();
        let k_hi = ((y_hi - tol) / spacing).floor();
        if k_lo.is_finite() && k_hi.is_finite() && k_hi >= k_lo {
            // Sub-crossing-length floating noise must not become a stroke;
            // real chords are a sizeable fraction of the span.
            let min_len = (x_hi - x_lo).max(spacing) * 1e-9;
            let mut crossings: Vec<f64> = Vec::new();
            for k in (k_lo as i64)..=(k_hi as i64) {
                let y = k as f64 * spacing;
                crossings.clear();
                for edge in &edges {
                    // Half-open rule: a vertex on the scan line belongs to one
                    // of its two edges, never both (and never neither when the
                    // line passes exactly through it).
                    if (edge.ay <= y && y < edge.by) || (edge.by <= y && y < edge.ay) {
                        let t = (y - edge.ay) / (edge.by - edge.ay);
                        let x = edge.ax + t * (edge.bx - edge.ax);
                        if x.is_finite() {
                            crossings.push(x);
                        }
                    }
                }
                if crossings.len() < 2 {
                    continue;
                }
                crossings.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
                for pair in crossings.chunks_exact(2) {
                    if pair[1] - pair[0] > min_len {
                        let (x0, y0) = to_world(pair[0], y);
                        let (x1, y1) = to_world(pair[1], y);
                        builder.polyline(&[(x0, y0), (x1, y1)], 1.0, 0);
                    }
                }
            }
        }
    }

    let mut out = builder.build();
    out.version = geo.version.saturating_add(1);
    out
}

/// One polygon edge in hatch space (scan lines are horizontal).
struct Edge {
    ax: f64,
    ay: f64,
    bx: f64,
    by: f64,
}

/// Closed strokes with at least three finite points, projected to 2D (`z` is
/// ignored; the fill is planar).
fn closed_polygons(geo: &Geo) -> Vec<Vec<(f64, f64)>> {
    let mut polygons = Vec::new();
    for stroke in &geo.strokes {
        if !stroke.closed || stroke.pts.len() < 3 {
            continue;
        }
        if stroke
            .pts
            .iter()
            .any(|p| !p[0].is_finite() || !p[1].is_finite())
        {
            continue;
        }
        polygons.push(stroke.pts.iter().map(|p| (p[0], p[1])).collect());
    }
    polygons
}

/// Empty result that still carries the bumped version.
fn empty_from(geo: &Geo) -> Geo {
    Geo {
        strokes: Vec::new(),
        version: geo.version.saturating_add(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::StrokeId;

    const TOL: f64 = 1e-9;

    /// Axis-aligned closed square outline, counter-clockwise.
    fn square(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<[f64; 3]> {
        vec![[x0, y0, 0.0], [x1, y0, 0.0], [x1, y1, 0.0], [x0, y1, 0.0]]
    }

    fn closed_square_geo(x0: f64, y0: f64, x1: f64, y1: f64) -> Geo {
        let mut b = GeoBuilder::new();
        b.stroke_closed(square(x0, y0, x1, y1), 1.0, 0);
        b.build()
    }

    #[test]
    fn hatch_unit_square_spacing_quarter_makes_three_interior_lines() {
        let geo = closed_square_geo(0.0, 0.0, 1.0, 1.0);
        let out = hatch(&geo, 0.25, 0.0);

        assert_eq!(
            out.strokes.len(),
            3,
            "only the interior scan lines y=0.25,0.5,0.75 are hatched"
        );
        assert_eq!(out.version, geo.version + 1, "version must bump once");

        for (stroke, want_y) in out.strokes.iter().zip([0.25, 0.5, 0.75]) {
            assert_eq!(stroke.pts.len(), 2, "each hatch line is a 2-point stroke");
            assert!(!stroke.closed, "hatch lines are open strokes");
            assert_eq!(stroke.weight, 1.0);
            assert_eq!(stroke.group, 0);
            for p in &stroke.pts {
                assert_eq!(p[2], 0.0, "2D fill stays on z = 0");
                assert!((p[1] - want_y).abs() <= TOL, "y {} != {want_y}", p[1]);
            }
            let (xa, xb) = (stroke.pts[0][0], stroke.pts[1][0]);
            assert!((xa - 0.0).abs() <= TOL, "line must start at x=0, got {xa}");
            assert!((xb - 1.0).abs() <= TOL, "line must end at x=1, got {xb}");
        }
    }

    #[test]
    fn hatch_square_with_hole_splits_line() {
        let mut b = GeoBuilder::new();
        b.stroke_closed(square(0.0, 0.0, 2.0, 2.0), 1.0, 0);
        // Holes may be wound either way: the rule is even-odd, not winding.
        b.stroke_closed(square(0.5, 0.5, 1.5, 1.5), 1.0, 0);
        let geo = b.build();

        let out = hatch(&geo, 1.0, 0.0);

        assert_eq!(
            out.strokes.len(),
            2,
            "the scan line through the hole must split into two segments"
        );
        let spans: Vec<(f64, f64)> = out
            .strokes
            .iter()
            .map(|s| (s.pts[0][0], s.pts[1][0]))
            .collect();
        assert!(
            (spans[0].0 - 0.0).abs() <= TOL && (spans[0].1 - 0.5).abs() <= TOL,
            "first span {spans:?}"
        );
        assert!(
            (spans[1].0 - 1.5).abs() <= TOL && (spans[1].1 - 2.0).abs() <= TOL,
            "second span {spans:?}"
        );
        assert!(
            (out.total_length() - 1.0).abs() <= TOL,
            "the hole removes exactly its 1-unit width, got {}",
            out.total_length()
        );

        // Reversing the hole's winding must not change the fill.
        let mut rev = GeoBuilder::new();
        rev.stroke_closed(square(0.0, 0.0, 2.0, 2.0), 1.0, 0);
        rev.stroke_closed(
            vec![
                [0.5, 0.5, 0.0],
                [0.5, 1.5, 0.0],
                [1.5, 1.5, 0.0],
                [1.5, 0.5, 0.0],
            ],
            1.0,
            0,
        );
        let rev_geo = rev.build();
        let rev_out = hatch(&rev_geo, 1.0, 0.0);
        let rev_spans: Vec<(f64, f64)> = rev_out
            .strokes
            .iter()
            .map(|s| (s.pts[0][0], s.pts[1][0]))
            .collect();
        assert_eq!(spans, rev_spans, "even-odd ignores winding");
    }

    #[test]
    fn hatch_rotation_preserves_total_length_for_large_square() {
        let geo = closed_square_geo(0.0, 0.0, 8.0, 8.0);
        let spacing = 0.125;
        let axis = hatch(&geo, spacing, 0.0);
        let diagonal = hatch(&geo, spacing, 45.0);

        let area_per_spacing = 8.0 * 8.0 / spacing;
        let (l0, l45) = (axis.total_length(), diagonal.total_length());
        assert!(!axis.is_empty() && !diagonal.is_empty());
        assert!(
            (l45 - l0).abs() <= 0.05 * l0,
            "total hatch length must be rotation invariant: 0 deg {l0}, 45 deg {l45}"
        );
        assert!(
            (l0 - area_per_spacing).abs() <= 0.05 * area_per_spacing,
            "0 deg length {l0} vs area/spacing {area_per_spacing}"
        );
        assert!(
            (l45 - area_per_spacing).abs() <= 0.05 * area_per_spacing,
            "45 deg length {l45} vs area/spacing {area_per_spacing}"
        );
        for s in &diagonal.strokes {
            assert_eq!(s.pts.len(), 2);
            assert!(!s.closed);
        }
    }

    #[test]
    fn hatch_ignores_open_strokes() {
        // Only open strokes: nothing to fill.
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)], 1.0, 0);
        let open_only = b.build();
        assert!(hatch(&open_only, 0.25, 0.0).is_empty());

        // An open duplicate of the outline must not disturb the fill.
        let plain = closed_square_geo(0.0, 0.0, 1.0, 1.0);
        let mut b = GeoBuilder::new();
        b.stroke_closed(square(0.0, 0.0, 1.0, 1.0), 1.0, 0);
        b.polyline(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)], 1.0, 0);
        let mixed = b.build();

        let plain_pts: Vec<_> = hatch(&plain, 0.25, 0.0)
            .strokes
            .iter()
            .map(|s| s.pts.clone())
            .collect();
        let mixed_pts: Vec<_> = hatch(&mixed, 0.25, 0.0)
            .strokes
            .iter()
            .map(|s| s.pts.clone())
            .collect();
        assert_eq!(plain_pts, mixed_pts);
    }

    #[test]
    fn hatch_ids_continue_after_geo_next_id() {
        let mut b = GeoBuilder::new();
        b.stroke_closed(square(0.0, 0.0, 1.0, 1.0), 1.0, 0);
        b.polyline(&[(5.0, 5.0), (6.0, 6.0)], 1.0, 0);
        b.polyline(&[(7.0, 7.0), (8.0, 8.0)], 1.0, 0);
        let geo = b.build();
        assert_eq!(geo.next_id(), StrokeId(3));

        let out = hatch(&geo, 0.25, 0.0);
        assert_eq!(out.strokes.len(), 3);
        let ids: Vec<StrokeId> = out.strokes.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec![StrokeId(3), StrokeId(4), StrokeId(5)]);
    }

    #[test]
    fn hatch_vertex_on_scanline_counts_one_crossing_per_edge() {
        // Diamond whose left and right vertices sit exactly on y = 0.5.
        let mut b = GeoBuilder::new();
        b.stroke_closed(
            vec![
                [0.5, 0.0, 0.0],
                [1.0, 0.5, 0.0],
                [0.5, 1.0, 0.0],
                [0.0, 0.5, 0.0],
            ],
            1.0,
            0,
        );
        let geo = b.build();

        let out = hatch(&geo, 0.5, 0.0);
        assert_eq!(out.strokes.len(), 1, "one interior scan line at y = 0.5");
        let s = &out.strokes[0];
        assert_eq!(s.pts.len(), 2);
        assert!((s.pts[0][1] - 0.5).abs() <= TOL);
        assert!((s.pts[1][1] - 0.5).abs() <= TOL);
        let (xa, xb) = (s.pts[0][0], s.pts[1][0]);
        assert!(
            (xa - 0.0).abs() <= TOL,
            "left vertex crossing at x=0, got {xa}"
        );
        assert!(
            (xb - 1.0).abs() <= TOL,
            "right vertex crossing at x=1, got {xb}"
        );
    }

    #[test]
    fn hatch_horizontal_edges_on_scanline_do_not_double_count() {
        // Square 0..2 with spacing 2: both grid lines lie on the outline.
        let geo = closed_square_geo(0.0, 0.0, 2.0, 2.0);
        assert!(
            hatch(&geo, 2.0, 0.0).is_empty(),
            "grid lines on the bounding box are not interior"
        );

        // Square 0..2 with spacing 1: one interior line at y = 1.
        let out = hatch(&geo, 1.0, 0.0);
        assert_eq!(out.strokes.len(), 1);
        assert!((out.strokes[0].pts[0][1] - 1.0).abs() <= TOL);
        assert!((out.strokes[0].pts[1][1] - 1.0).abs() <= TOL);
    }

    #[test]
    fn hatch_invalid_spacing_or_angle_is_empty_without_panic() {
        let geo = closed_square_geo(0.0, 0.0, 1.0, 1.0);
        for spacing in [0.0, -0.25, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let out = hatch(&geo, spacing, 0.0);
            assert!(out.is_empty(), "spacing {spacing} must yield no strokes");
            assert_eq!(out.version, geo.version + 1);
        }
        let out = hatch(&geo, 0.25, f64::NAN);
        assert!(out.is_empty(), "non-finite angle must yield no strokes");
    }

    #[test]
    fn hatch_empty_geo_stays_empty() {
        let geo = Geo::new();
        let out = hatch(&geo, 0.25, 0.0);
        assert!(out.is_empty());
        assert_eq!(out.version, geo.version + 1);
    }

    #[test]
    fn hatch_degenerate_polygon_is_empty_without_panic() {
        // Collinear "polygon": zero area, so nothing can be filled.
        let mut b = GeoBuilder::new();
        b.stroke_closed(
            vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]],
            1.0,
            0,
        );
        // Closed stroke with only two points is not a polygon.
        b.stroke_closed(vec![[0.0, 0.0, 0.0], [1.0, 1.0, 0.0]], 1.0, 0);
        let geo = b.build();
        let out = hatch(&geo, 0.25, 0.0);
        assert!(out.is_empty());
        assert_eq!(out.version, geo.version + 1);
    }
}
