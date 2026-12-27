//! Resample / simplify / smooth.
//!
//! All three operations are `Geo -> Geo`, pure, and preserve `id`, `weight`,
//! `group` and `closed` while bumping `version`. Degenerate input (empty geo,
//! 1-point strokes, zero-length strokes, non-positive parameters) is returned
//! unchanged rather than producing something unusable.
use owb_core::geo::{Geo, Stroke, P3};

/// Hard allocation guard: a stroke never grows past this many points. Only a
/// pathological `max_step` / `iterations` can reach it; normal use never does.
const MAX_POINTS_PER_STROKE: usize = 8_000_000;

// ---------------------------------------------------------------- primitives

fn dist(a: P3, b: P3) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let dz = b[2] - a[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn lerp(a: P3, b: P3, t: f64) -> P3 {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// Vertex chain including the implied closing vertex (matches `Stroke::length`,
/// which only counts the closing segment for strokes with more than 2 points).
fn chain_of(s: &Stroke) -> Vec<P3> {
    let mut chain = s.pts.clone();
    if s.closed && s.pts.len() > 2 {
        if let Some(&first) = s.pts.first() {
            chain.push(first);
        }
    }
    chain
}

/// `cum[i]` = arc length from `chain[0]` to `chain[i]`.
fn cumulative(chain: &[P3]) -> Vec<f64> {
    let mut cum = Vec::with_capacity(chain.len());
    let mut acc = 0.0;
    for (i, p) in chain.iter().enumerate() {
        if i > 0 {
            acc += dist(chain[i - 1], *p);
        }
        cum.push(acc);
    }
    cum
}

/// Point at arc length `s` along the chain (clamped to the chain's ends).
fn sample_at(chain: &[P3], cum: &[f64], s: f64) -> P3 {
    let n = chain.len();
    if n == 0 {
        return [0.0; 3];
    }
    if n == 1 || cum.len() != n {
        return chain[0];
    }
    let total = cum[n - 1];
    // NaN-safe: a NaN `s` clamps to the start point.
    let ahead = s > 0.0;
    if !ahead {
        return chain[0];
    }
    if s >= total {
        return chain[n - 1];
    }
    // First index whose cumulative length exceeds `s`; `0 < s < total` puts it
    // in `1..=n-1`.
    let i = cum.partition_point(|&c| c <= s).clamp(1, n - 1);
    let lo = cum[i - 1];
    let seg = cum[i] - lo;
    let t = if seg > 0.0 {
        ((s - lo) / seg).clamp(0.0, 1.0)
    } else {
        0.0
    };
    lerp(chain[i - 1], chain[i], t)
}

/// Perpendicular distance from `p` to segment `a..b` (point distance if the
/// segment is degenerate).
fn point_seg_dist(p: P3, a: P3, b: P3) -> f64 {
    let ab = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let ap = [p[0] - a[0], p[1] - a[1], p[2] - a[2]];
    let ab2 = ab[0] * ab[0] + ab[1] * ab[1] + ab[2] * ab[2];
    let usable = ab2 > 0.0 && ab2.is_finite();
    if !usable {
        return dist(p, a);
    }
    let cx = ab[1] * ap[2] - ab[2] * ap[1];
    let cy = ab[2] * ap[0] - ab[0] * ap[2];
    let cz = ab[0] * ap[1] - ab[1] * ap[0];
    (cx * cx + cy * cy + cz * cz).sqrt() / ab2.sqrt()
}

// ------------------------------------------------------------------- arc_length

/// Arc-length re-sample: every stroke becomes a polyline whose segments are <= `max_step`
/// long (uniform spacing -> constant beam speed). Ids, weights, groups, closed flags kept.
pub fn arc_length(geo: &Geo, max_step: f64) -> Geo {
    let mut out = geo.clone();
    if max_step.is_finite() && max_step > 0.0 {
        for s in out.strokes.iter_mut() {
            if let Some(pts) = resample_stroke(s, max_step) {
                s.pts = pts;
            }
        }
    }
    out.bump();
    out
}

fn resample_stroke(s: &Stroke, max_step: f64) -> Option<Vec<P3>> {
    if s.pts.len() <= 1 {
        return None;
    }
    if s.closed && s.pts.len() <= 2 {
        // The closing segment would be a retrace; leave the stroke alone.
        return None;
    }
    let chain = chain_of(s);
    let cum = cumulative(&chain);
    let total = *cum.last()?;
    let usable = total > 0.0 && total.is_finite();
    if !usable {
        // Zero-length stroke: nothing to space out.
        return None;
    }
    let ratio = total / max_step;
    let mut n = if ratio.is_finite() && ratio > 0.0 {
        ratio.ceil() as usize
    } else {
        1
    };
    if n == 0 {
        n = 1;
    }
    // `ceil` can land one short after floating rounding; make L / n <= max_step hold.
    while (n as f64) * max_step < total && n < MAX_POINTS_PER_STROKE {
        n += 1;
    }
    if n > MAX_POINTS_PER_STROKE {
        n = MAX_POINTS_PER_STROKE;
    }
    // A closed loop cannot be represented by fewer samples than it has
    // vertices: `n == 1` samples a single point (a zero-length "loop", the
    // issue #2 collapse) and `n == 2` is a retrace. Keeping at least the input's
    // vertex count preserves the polygon's corners (a closed square keeps all
    // four and its full perimeter) and still satisfies `L / n <= max_step`,
    // because `n` only ever grows here. Open strokes keep the old behaviour.
    let n = if s.closed { n.max(s.pts.len()) } else { n };
    let count = if s.closed { n } else { n + 1 };
    let mut pts = Vec::with_capacity(count);
    for i in 0..count {
        let mut t = (i as f64) * total / (n as f64);
        if s.closed && t >= total {
            t -= total;
        }
        pts.push(sample_at(&chain, &cum, t));
    }
    if !s.closed {
        if let Some(last) = pts.last_mut() {
            if let Some(&end) = chain.last() {
                *last = end;
            }
        }
    }
    Some(pts)
}

// ------------------------------------------------------------------ simplify_rdp

/// Ramer-Douglas-Peucker simplification with tolerance `tol`.
pub fn simplify_rdp(geo: &Geo, tol: f64) -> Geo {
    let mut out = geo.clone();
    if tol.is_finite() && tol > 0.0 {
        for s in out.strokes.iter_mut() {
            if let Some(pts) = simplify_stroke(s, tol) {
                s.pts = pts;
            }
        }
    }
    out.bump();
    out
}

fn simplify_stroke(s: &Stroke, tol: f64) -> Option<Vec<P3>> {
    let n = s.pts.len();
    if n <= 2 {
        return None;
    }
    if !s.closed {
        return Some(rdp(&s.pts, tol));
    }
    // Closed: anchor at pts[0] and the vertex farthest from it, simplify the two chains.
    let mut far = 0usize;
    let mut far_d = -1.0f64;
    for (i, p) in s.pts.iter().enumerate().skip(1) {
        let d = dist(s.pts[0], *p);
        if d > far_d {
            far_d = d;
            far = i;
        }
    }
    if far == 0 || far_d <= 0.0 {
        return None;
    }
    let mut out = rdp(&s.pts[..=far], tol);
    let mut chain_b: Vec<P3> = s.pts[far..].to_vec();
    chain_b.push(s.pts[0]);
    let b = rdp(&chain_b, tol);
    if b.len() >= 3 {
        out.extend_from_slice(&b[1..b.len() - 1]);
    }
    if out.len() < 3 {
        // Refuse to collapse a closed stroke below a triangle.
        return None;
    }
    Some(out)
}

/// Classic RDP on an open chain, iterative (no recursion depth limits).
fn rdp(pts: &[P3], tol: f64) -> Vec<P3> {
    let n = pts.len();
    if n <= 2 {
        return pts.to_vec();
    }
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;
    let mut stack: Vec<(usize, usize)> = vec![(0, n - 1)];
    while let Some((a, b)) = stack.pop() {
        if b <= a + 1 {
            continue;
        }
        let mut best = a;
        let mut best_d = -1.0f64;
        for (k, p) in pts.iter().enumerate().take(b).skip(a + 1) {
            let d = point_seg_dist(*p, pts[a], pts[b]);
            if d > best_d {
                best_d = d;
                best = k;
            }
        }
        if best_d > tol && best > a && best < b {
            keep[best] = true;
            stack.push((a, best));
            stack.push((best, b));
        }
    }
    pts.iter()
        .zip(keep.iter())
        .filter(|(_, k)| **k)
        .map(|(p, _)| *p)
        .collect()
}

// ----------------------------------------------------------------------- chaikin

/// Chaikin corner cutting, `iterations` rounds.
pub fn chaikin(geo: &Geo, iterations: u32) -> Geo {
    let mut out = geo.clone();
    for s in out.strokes.iter_mut() {
        s.pts = chaikin_pts(&s.pts, s.closed, iterations);
    }
    out.bump();
    out
}

fn chaikin_pts(pts: &[P3], closed: bool, iterations: u32) -> Vec<P3> {
    let mut cur = pts.to_vec();
    if iterations == 0 || cur.len() < 3 {
        return cur;
    }
    for _ in 0..iterations {
        if cur.len() >= MAX_POINTS_PER_STROKE {
            break;
        }
        let n = cur.len();
        let mut next: Vec<P3> = Vec::with_capacity(2 * n);
        if closed {
            for i in 0..n {
                let a = cur[i];
                let b = cur[(i + 1) % n];
                next.push(lerp(a, b, 0.25));
                next.push(lerp(a, b, 0.75));
            }
        } else {
            next.push(cur[0]);
            for i in 0..n - 1 {
                let a = cur[i];
                let b = cur[i + 1];
                next.push(lerp(a, b, 0.25));
                next.push(lerp(a, b, 0.75));
            }
            next.push(cur[n - 1]);
        }
        cur = next;
    }
    cur
}

// ------------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::{GeoBuilder, StrokeId};

    fn closed_square(size: f64) -> Geo {
        let mut b = GeoBuilder::new();
        b.stroke_closed(
            vec![
                [0.0, 0.0, 0.0],
                [size, 0.0, 0.0],
                [size, size, 0.0],
                [0.0, size, 0.0],
            ],
            1.0,
            0,
        );
        b.build()
    }

    fn unit_circle(n: usize) -> Geo {
        let mut b = GeoBuilder::new();
        let pts: Vec<[f64; 3]> = (0..n)
            .map(|i| {
                let a = std::f64::consts::TAU * (i as f64) / (n as f64);
                [a.cos(), a.sin(), 0.0]
            })
            .collect();
        b.stroke_closed(pts, 1.0, 0);
        b.build()
    }

    fn segment_lengths(s: &Stroke) -> Vec<f64> {
        let mut v: Vec<f64> = s.pts.windows(2).map(|w| dist(w[0], w[1])).collect();
        if s.closed && s.pts.len() > 2 {
            v.push(dist(s.pts[s.pts.len() - 1], s.pts[0]));
        }
        v
    }

    fn contains_pt(pts: &[P3], p: P3, eps: f64) -> bool {
        pts.iter().any(|q| dist(*q, p) <= eps)
    }

    // ---- arc_length

    #[test]
    fn resample_arc_length_segments_within_max_step() {
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (3.0, 0.0), (3.0, 4.0), (-2.0, 1.0)], 1.0, 0);
        b.stroke_closed(
            vec![
                [0.0, 0.0, 0.0],
                [5.0, 0.0, 0.0],
                [5.0, 2.0, 1.0],
                [0.0, 2.0, 1.0],
            ],
            1.0,
            1,
        );
        let g = b.build();
        let max_step = 0.05;
        let out = arc_length(&g, max_step);
        assert_eq!(out.strokes.len(), 2);
        for s in &out.strokes {
            assert!(s.pts.len() >= 2, "stroke kept its dimensionality");
            for l in segment_lengths(s) {
                assert!(l <= max_step + 1e-9, "segment {l} > max_step {max_step}");
                assert!(l.is_finite());
            }
        }
    }

    #[test]
    fn resample_arc_length_unit_circle_length_within_one_percent() {
        let g = unit_circle(360);
        let max_step = 0.01;
        let out = arc_length(&g, max_step);
        let s = &out.strokes[0];
        assert!(s.closed, "closed flag survives");
        let expected = (g.strokes[0].length() / max_step).ceil() as usize;
        assert_eq!(s.pts.len(), expected, "closed strokes keep n points");
        let mut total = 0.0;
        for l in segment_lengths(s) {
            assert!(l <= max_step + 1e-9, "segment {l} exceeds {max_step}");
            total += l;
        }
        let target = std::f64::consts::TAU;
        assert!(
            (total - target).abs() / target < 0.01,
            "resampled length {total} vs 2*pi {target}"
        );
        // Every sampled point sits on the unit circle.
        for p in &s.pts {
            let r = (p[0] * p[0] + p[1] * p[1]).sqrt();
            assert!((r - 1.0).abs() < 1e-3, "radius {r} off the circle");
        }
    }

    #[test]
    fn resample_arc_length_preserves_metadata_and_version() {
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (1.0, 1.0)], 0.25, 3);
        b.stroke_closed(
            vec![[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [1.0, 1.0, 0.0]],
            2.5,
            7,
        );
        let g = b.build();
        let out = arc_length(&g, 0.25);
        assert_eq!(out.version, g.version + 1);
        assert_eq!(out.strokes.len(), g.strokes.len());
        for (a, b) in out.strokes.iter().zip(g.strokes.iter()) {
            assert_eq!(a.id, b.id);
            assert_eq!(a.weight, b.weight);
            assert_eq!(a.group, b.group);
            assert_eq!(a.closed, b.closed);
        }
        assert_eq!(out.strokes[0].id, StrokeId(0));
        assert_eq!(out.strokes[1].id, StrokeId(1));
    }

    #[test]
    fn resample_arc_length_handles_degenerate_input() {
        // Empty geo.
        let empty = Geo::new();
        let out = arc_length(&empty, 0.1);
        assert!(out.strokes.is_empty());
        assert_eq!(out.version, empty.version + 1);

        // One point stays one point.
        let mut b = GeoBuilder::new();
        b.stroke(vec![[1.0, 2.0, 3.0]], 0.5, 9);
        b.polyline(&[(4.0, 4.0), (4.0, 4.0)], 1.0, 0); // zero length
        let g = b.build();
        let out = arc_length(&g, 0.1);
        assert_eq!(out.strokes[0].pts.len(), 1);
        assert_eq!(out.strokes[0].pts[0], [1.0, 2.0, 3.0]);
        assert_eq!(out.strokes[1].pts.len(), 2);
        assert!(out.strokes[1].pts.iter().all(|p| p[0].is_finite()));

        // Bad steps are a no-op, never a panic.
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let o = arc_length(&g, bad);
            assert_eq!(o.strokes[0].pts, g.strokes[0].pts);
        }
    }

    // ---- simplify_rdp

    #[test]
    fn resample_rdp_straight_line_becomes_two_points() {
        let mut b = GeoBuilder::new();
        let pts: Vec<[f64; 3]> = (0..100).map(|i| [i as f64 * 0.1, 0.0, 0.0]).collect();
        b.stroke(pts, 1.0, 0);
        let g = b.build();
        let out = simplify_rdp(&g, 0.01);
        assert_eq!(out.strokes[0].pts.len(), 2);
        assert_eq!(out.strokes[0].pts[0], [0.0, 0.0, 0.0]);
        assert!((out.strokes[0].pts[1][0] - 9.9).abs() < 1e-12);
    }

    #[test]
    fn resample_rdp_square_keeps_four_corners() {
        let g = closed_square(1.0);
        let out = simplify_rdp(&g, 0.01);
        let s = &out.strokes[0];
        assert_eq!(s.pts.len(), 4);
        assert!(s.closed);
        for corner in [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
        ] {
            assert!(contains_pt(&s.pts, corner, 1e-12), "corner {corner:?} lost");
        }
    }

    #[test]
    fn resample_rdp_preserves_metadata() {
        let g = closed_square(2.0);
        let out = simplify_rdp(&g, 0.1);
        assert_eq!(out.version, g.version + 1);
        assert_eq!(out.strokes[0].id, g.strokes[0].id);
        assert_eq!(out.strokes[0].weight, g.strokes[0].weight);
        assert_eq!(out.strokes[0].group, g.strokes[0].group);
        assert_eq!(out.strokes[0].closed, g.strokes[0].closed);
    }

    #[test]
    fn resample_rdp_handles_degenerate_input() {
        let empty = Geo::new();
        assert!(simplify_rdp(&empty, 0.1).strokes.is_empty());

        let mut b = GeoBuilder::new();
        b.stroke(vec![[0.0, 0.0, 0.0]], 1.0, 0);
        b.polyline(&[(0.0, 0.0), (1.0, 1.0)], 1.0, 0);
        // Tiny closed ring: simplification would collapse it, so it is kept.
        b.stroke_closed(
            vec![[0.0, 0.0, 0.0], [1e-6, 0.0, 0.0], [0.0, 1e-6, 0.0]],
            1.0,
            1,
        );
        let g = b.build();
        let out = simplify_rdp(&g, 10.0);
        assert_eq!(out.strokes[0].pts.len(), 1);
        assert_eq!(out.strokes[1].pts.len(), 2);
        assert!(
            out.strokes[2].pts.len() >= 3,
            "closed stroke never degenerate"
        );
        assert!(out.strokes[2].closed);

        for bad in [0.0, -5.0, f64::NAN] {
            let o = simplify_rdp(&g, bad);
            assert_eq!(o.strokes[1].pts, g.strokes[1].pts);
        }
    }

    // ---- chaikin

    #[test]
    fn resample_chaikin_closed_square_sixteen_points_inside_bbox() {
        let g = closed_square(1.0);
        let out = chaikin(&g, 2);
        let s = &out.strokes[0];
        assert_eq!(s.pts.len(), 16, "4 -> 8 -> 16 points");
        assert!(s.closed, "closed stays closed");
        let (olo, ohi) = g.strokes[0].bbox().expect("bbox");
        let (lo, hi) = s.bbox().expect("bbox");
        for k in 0..3 {
            assert!(lo[k] >= olo[k] - 1e-12, "bbox min grew on axis {k}");
            assert!(hi[k] <= ohi[k] + 1e-12, "bbox max grew on axis {k}");
        }
        // No input corner survives (the corners are cut off).
        for corner in [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
        ] {
            assert!(!contains_pt(&s.pts, corner, 1e-12));
        }
        // Chaikin is contractive: the perimeter shrinks but stays positive.
        let len = s.length();
        assert!(len > 0.0 && len < g.strokes[0].length());
    }

    #[test]
    fn resample_chaikin_open_keeps_endpoints() {
        let mut b = GeoBuilder::new();
        let pts: Vec<[f64; 3]> = (0..5).map(|i| [i as f64, 0.0, 0.0]).collect();
        b.stroke(pts.clone(), 1.0, 0);
        let g = b.build();
        let out = chaikin(&g, 2);
        let s = &out.strokes[0];
        assert_eq!(s.pts.len(), 20, "5 -> 10 -> 20 points");
        assert_eq!(s.pts[0], pts[0]);
        assert_eq!(s.pts[s.pts.len() - 1], pts[4]);
        assert!(!s.closed);
    }

    #[test]
    fn resample_chaikin_preserves_metadata_and_zero_iterations() {
        let g = closed_square(1.0);
        let same = chaikin(&g, 0);
        assert_eq!(same.strokes[0].pts, g.strokes[0].pts);
        assert_eq!(same.version, g.version + 1);

        let out = chaikin(&g, 3);
        assert_eq!(out.version, g.version + 1);
        assert_eq!(out.strokes[0].id, g.strokes[0].id);
        assert_eq!(out.strokes[0].weight, g.strokes[0].weight);
        assert_eq!(out.strokes[0].group, g.strokes[0].group);
        assert_eq!(out.strokes[0].closed, g.strokes[0].closed);
        assert_eq!(out.strokes[0].pts.len(), 32);

        // Degenerate input.
        let empty = Geo::new();
        assert!(chaikin(&empty, 2).strokes.is_empty());
        let mut b = GeoBuilder::new();
        b.stroke(vec![[1.0, 1.0, 1.0]], 1.0, 0);
        b.polyline(&[(0.0, 0.0), (1.0, 0.0)], 1.0, 0);
        let g2 = b.build();
        let o = chaikin(&g2, 2);
        assert_eq!(o.strokes[0].pts.len(), 1);
        assert_eq!(o.strokes[1].pts.len(), 2);
    }

    #[test]
    fn resample_ops_keep_3d_z() {
        let mut b = GeoBuilder::new();
        b.stroke(vec![[0.0, 0.0, 0.0], [0.0, 0.0, 2.0]], 1.0, 0);
        let g = b.build();
        let out = arc_length(&g, 0.5);
        assert_eq!(out.strokes[0].pts.len(), 5);
        let zs: Vec<f64> = out.strokes[0].pts.iter().map(|p| p[2]).collect();
        assert!((zs[0] - 0.0).abs() < 1e-12);
        assert!((zs[4] - 2.0).abs() < 1e-12);
        assert!(zs.windows(2).all(|w| w[1] >= w[0]));

        let sm = chaikin(&g, 2);
        let s = &sm.strokes[0];
        assert!((s.pts[0][2] - 0.0).abs() < 1e-12);
        assert!((s.pts[s.pts.len() - 1][2] - 2.0).abs() < 1e-12);
        assert!(s.pts.iter().all(|p| (0.0..=2.0).contains(&p[2])));
    }

    // ---- regression (issue #2)

    /// A coarse `max_step` must not collapse a closed loop: the resampler keeps
    /// at least the input's own vertex count, so a closed square keeps all four
    /// corners and its full perimeter. Open strokes keep the old behaviour.
    #[test]
    fn issue_2_closed_square_survives_coarse_max_step() {
        let g = closed_square(1.0);
        let perimeter = 4.0;
        for max_step in [10.0, 4.0, 2.5, 1.5] {
            let out = arc_length(&g, max_step);
            let s = &out.strokes[0];
            assert!(s.closed, "closed flag kept at max_step {max_step}");
            let mut distinct = 0usize;
            for (i, p) in s.pts.iter().enumerate() {
                if !s.pts[..i].iter().any(|q| dist(*q, *p) <= 1e-12) {
                    distinct += 1;
                }
            }
            assert!(
                distinct >= 3,
                "max_step {max_step}: {} points, {distinct} distinct",
                s.pts.len()
            );
            assert!(
                (s.length() - perimeter).abs() <= 1e-9,
                "max_step {max_step}: perimeter {} != {perimeter}",
                s.length()
            );
            for l in segment_lengths(s) {
                assert!(l <= max_step + 1e-9, "segment {l} > max_step {max_step}");
            }
        }

        // Open strokes keep the old behaviour: a 4-point path whose length is
        // below `max_step` still reduces to its two endpoints.
        let mut b = GeoBuilder::new();
        b.stroke(
            vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
                [0.0, 1.0, 0.0],
            ],
            1.0,
            0,
        );
        let open = b.build();
        let out = arc_length(&open, 10.0);
        assert_eq!(out.strokes[0].pts.len(), 2, "open case keeps n + 1 points");
        assert_eq!(out.strokes[0].pts[0], open.strokes[0].pts[0]);
        assert_eq!(out.strokes[0].pts[1], [0.0, 1.0, 0.0]);
    }
}
