//! Fit to frame.
//!
//! User geometry arrives in arbitrary units; `fit` normalises it into the scope
//! frame `[-1, 1]²`. One uniform scale factor is derived from the *larger* bbox
//! side so `2·(1 − margin)` is exactly that side's span after the fit; the bbox
//! centre is translated to the origin and every axis (including `z`) is scaled
//! by that same factor, so aspect is untouched. `z` is centred too, which keeps
//! a flat drawing flat (`z = 0` stays `z = 0`) whatever its original height.
//!
//! Only `x`/`y` are constrained to the frame: `z` merely follows the 2D scale
//! (mapping 3D into the frame is `geom::project`'s job).

use owb_core::geo::Geo;

/// A bbox side shorter than this carries no scale information (single point, or
/// zero extent in both axes); the fit then only centres the geometry.
const SIDE_EPS: f64 = 1e-12;

/// Floor for the half-extent `1 − margin`, so the mapping can never collapse
/// to zero or mirror. Only a nonsensical margin (`>= 1`) reaches it.
const MIN_HALF_EXTENT: f64 = 1e-6;

/// Fit into `[-1, 1]²`: uniform scale (aspect preserved), centred, `margin` on
/// each side (e.g. `0.05`). `z` is scaled by the same factor and centred on the
/// bbox's own z centre, so a flat drawing stays flat.
///
/// `margin` is a fraction of the half-frame: the bbox of the result spans
/// `2·(1 − margin)` on its longer axis and is inside
/// `[-(1-margin), 1-margin]` on both `x` and `y`. A non-finite margin is
/// treated as `0`, a negative one is clamped to `0` (a fit never overflows the
/// frame). Empty or point-only geometry yields the same geometry, centred.
///
/// Ids, weights, groups and `closed` flags survive; `version` is bumped.
pub fn fit(geo: &Geo, margin: f64) -> Geo {
    let mut out = geo.clone();

    let margin = if margin.is_finite() { margin } else { 0.0 };
    let half = (1.0 - margin.max(0.0)).max(MIN_HALF_EXTENT);

    // `bbox()` is `None` for an empty geo or for strokes without points.
    let Some((lo, hi)) = out.bbox() else {
        out.bump();
        return out;
    };

    // Stable midpoint (avoids `lo + hi` overflow on huge coordinates).
    let centre = [
        lo[0] + (hi[0] - lo[0]) * 0.5,
        lo[1] + (hi[1] - lo[1]) * 0.5,
        lo[2] + (hi[2] - lo[2]) * 0.5,
    ];

    let side = (hi[0] - lo[0]).max(hi[1] - lo[1]);
    let scale = if side > SIDE_EPS {
        2.0 * half / side
    } else {
        // Degenerate bbox: nothing to scale, just centre.
        1.0
    };

    for s in &mut out.strokes {
        for p in &mut s.pts {
            p[0] = (p[0] - centre[0]) * scale;
            p[1] = (p[1] - centre[1]) * scale;
            p[2] = (p[2] - centre[2]) * scale;
        }
    }

    out.bump();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::{GeoBuilder, Stroke};

    /// Tolerance for the frame assertions: the fit is exact up to rounding.
    const TOL: f64 = 1e-12;

    fn build(width: f64, height: f64) -> Geo {
        let mut b = GeoBuilder::new();
        b.stroke_closed(
            vec![
                [0.0, 0.0, 0.0],
                [width, 0.0, 0.0],
                [width, height, 0.0],
                [0.0, height, 0.0],
            ],
            1.0,
            0,
        );
        b.build()
    }

    /// Asserts the acceptance properties for a given margin.
    fn assert_fitted(g: &Geo, margin: f64) {
        let half = 1.0 - margin;
        let (lo, hi) = g.bbox().expect("fitted geo has points");
        for k in 0..2 {
            assert!(
                lo[k] >= -half - TOL && hi[k] <= half + TOL,
                "axis {k} outside [{}; {}]: lo={} hi={}",
                -half,
                half,
                lo[k],
                hi[k]
            );
            assert!(
                (lo[k] + hi[k]).abs() <= TOL,
                "axis {k} not centred at 0: lo={} hi={}",
                lo[k],
                hi[k]
            );
        }
        let w = hi[0] - lo[0];
        let h = hi[1] - lo[1];
        assert!(
            (w.max(h) - 2.0 * half).abs() <= TOL,
            "larger side {} does not touch the margin {}",
            w.max(h),
            2.0 * half
        );
    }

    #[test]
    fn fit_empty_geo_stays_empty() {
        let g = Geo::new();
        let f = fit(&g, 0.05);
        assert!(f.is_empty());
        assert_eq!(f.version, g.version + 1);
    }

    #[test]
    fn fit_single_point_is_centred_at_origin() {
        let mut b = GeoBuilder::new();
        let id = b.stroke(vec![[7.0, -3.0, 2.0]], 0.5, 3);
        let g = b.build();
        let f = fit(&g, 0.05);
        assert_eq!(f.strokes.len(), 1);
        assert_eq!(f.strokes[0].id, id);
        for k in 0..3 {
            assert!((f.strokes[0].pts[0][k] - 0.0).abs() <= TOL);
        }
    }

    #[test]
    fn fit_square_touches_margin_on_both_sides() {
        // 4x4 square offset far from the origin, margin 0.08 -> span 1.84.
        let mut b = GeoBuilder::new();
        b.stroke_closed(
            vec![
                [3.0, 7.0, 0.0],
                [7.0, 7.0, 0.0],
                [7.0, 11.0, 0.0],
                [3.0, 11.0, 0.0],
            ],
            1.0,
            0,
        );
        let f = fit(&b.build(), 0.08);
        let half = 1.0 - 0.08;
        assert_fitted(&f, 0.08);
        let (lo, hi) = f.bbox().unwrap();
        assert!((lo[0] + half).abs() <= TOL);
        assert!((hi[0] - half).abs() <= TOL);
        assert!((lo[1] + half).abs() <= TOL);
        assert!((hi[1] - half).abs() <= TOL);
    }

    #[test]
    fn fit_wide_bbox_touches_on_x_only() {
        // 8 wide, 2 tall -> x touches the margin, y stays well inside.
        let f = fit(&build(8.0, 2.0), 0.2);
        assert_fitted(&f, 0.2);
        let (lo, hi) = f.bbox().unwrap();
        let half = 0.8;
        assert!((hi[0] - lo[0] - 2.0 * half).abs() <= TOL);
        assert!((hi[1] - lo[1] - 2.0 * half * 0.25).abs() <= TOL);
        assert!(lo[1] > -half && hi[1] < half);
    }

    #[test]
    fn fit_tall_bbox_touches_on_y_only() {
        let f = fit(&build(1.0, 5.0), 0.1);
        assert_fitted(&f, 0.1);
        let (lo, hi) = f.bbox().unwrap();
        assert!((hi[1] - lo[1] - 2.0 * 0.9).abs() <= TOL);
        assert!((hi[0] - lo[0] - 2.0 * 0.9 / 5.0).abs() <= TOL);
        assert!(lo[0] > -0.9 && hi[0] < 0.9);
    }

    #[test]
    fn fit_zero_margin_fills_the_frame() {
        let f = fit(&build(3.0, 1.5), 0.0);
        assert_fitted(&f, 0.0);
        let (lo, hi) = f.bbox().unwrap();
        assert!((lo[0] + 1.0).abs() <= TOL);
        assert!((hi[0] - 1.0).abs() <= TOL);
    }

    #[test]
    fn fit_preserves_aspect_ratio_within_1e_9() {
        let g = build(8.0, 2.0);
        let (glo, ghi) = g.bbox().unwrap();
        let before = (ghi[0] - glo[0]) / (ghi[1] - glo[1]);
        let f = fit(&g, 0.05);
        let (lo, hi) = f.bbox().unwrap();
        let after = (hi[0] - lo[0]) / (hi[1] - lo[1]);
        assert!(
            (before - after).abs() / before <= 1e-9,
            "{before} vs {after}"
        );
    }

    #[test]
    fn fit_preserves_ids_weights_groups_and_closed_and_bumps_version() {
        let mut b = GeoBuilder::new();
        b.stroke(vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0]], 0.25, 7);
        let id_closed = b.stroke_closed(
            vec![[0.0, 0.0, 0.0], [4.0, 4.0, 0.0], [1.0, 5.0, 0.0]],
            2.0,
            9,
        );
        let g = b.build();
        let f = fit(&g, 0.05);
        assert_eq!(f.strokes.len(), g.strokes.len());
        for (a, b) in f.strokes.iter().zip(g.strokes.iter()) {
            assert_eq!(a.id, b.id);
            assert_eq!(a.weight, b.weight);
            assert_eq!(a.group, b.group);
            assert_eq!(a.closed, b.closed);
            assert_eq!(a.pts.len(), b.pts.len());
        }
        assert!(f
            .strokes
            .iter()
            .any(|s: &Stroke| s.closed && s.id == id_closed));
        assert_eq!(f.version, g.version + 1);
    }

    #[test]
    fn fit_scales_z_by_the_same_factor() {
        // xy span 10, z span 10 -> the z span shrinks by exactly the xy ratio.
        let mut b = GeoBuilder::new();
        b.stroke(vec![[0.0, 0.0, 0.0], [5.0, 5.0, 10.0]], 1.0, 0);
        let g = b.build();
        let f = fit(&g, 0.1);
        let (glo, ghi) = g.bbox().unwrap();
        let (lo, hi) = f.bbox().unwrap();
        let xy_ratio = (hi[0] - lo[0]) / (ghi[0] - glo[0]);
        let z_ratio = (hi[2] - lo[2]) / (ghi[2] - glo[2]);
        assert!((xy_ratio - z_ratio).abs() <= TOL, "{xy_ratio} vs {z_ratio}");
        // z is centred on its own bbox, so the z span straddles 0, and it is
        // only *scaled* — not clamped to the frame (that is `geom::project`).
        assert!((lo[2] + hi[2]).abs() <= TOL);
        let expected_z_span = (ghi[2] - glo[2]) * xy_ratio;
        assert!((hi[2] - lo[2] - expected_z_span).abs() <= TOL);
        assert!((hi[2] - lo[2] - 3.6).abs() <= TOL);
    }

    #[test]
    fn fit_flat_geometry_keeps_z_zero() {
        let f = fit(&build(4.0, 4.0), 0.05);
        for s in &f.strokes {
            for p in &s.pts {
                assert_eq!(p[2], 0.0);
            }
        }
    }

    #[test]
    fn fit_vertical_line_is_centred_in_x_and_touches_on_y() {
        let mut b = GeoBuilder::new();
        b.polyline(&[(2.0, -1.0), (2.0, 9.0)], 1.0, 0);
        let g = b.build();
        let f = fit(&g, 0.1);
        let (lo, hi) = f.bbox().unwrap();
        assert!(lo[0].abs() <= TOL && hi[0].abs() <= TOL, "{lo:?} {hi:?}");
        assert!((lo[1] + 0.9).abs() <= TOL);
        assert!((hi[1] - 0.9).abs() <= TOL);
    }

    #[test]
    fn fit_is_idempotent_in_shape() {
        let once = fit(&build(6.0, 3.0), 0.05);
        let twice = fit(&once, 0.05);
        let (alo, ahi) = once.bbox().unwrap();
        let (blo, bhi) = twice.bbox().unwrap();
        for k in 0..2 {
            assert!((alo[k] - blo[k]).abs() <= TOL);
            assert!((ahi[k] - bhi[k]).abs() <= TOL);
        }
    }

    #[test]
    fn fit_tolerates_nonsense_margins_without_panicking() {
        let g = build(4.0, 2.0);
        for m in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, 2.0, 1.0] {
            let f = fit(&g, m);
            for s in &f.strokes {
                for p in &s.pts {
                    assert!(p.iter().all(|v| v.is_finite()), "m={m} -> {p:?}");
                }
            }
        }
        // A huge margin degenerates towards a dot but stays inside the frame.
        let f = fit(&g, 2.0);
        let (lo, hi) = f.bbox().unwrap();
        for k in 0..2 {
            assert!(lo[k].abs() <= 1.0 && hi[k].abs() <= 1.0);
        }
    }

    #[test]
    fn fit_does_not_mutate_the_input() {
        let g = build(5.0, 5.0);
        let before = g.clone();
        let _ = fit(&g, 0.1);
        assert_eq!(g, before);
    }
}
