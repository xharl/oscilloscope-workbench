//! Non-linear warps.
//!
//! Every function here is a *coordinate* warp over an existing [`Geo`]: the
//! stroke topology never changes (no resampling, no splitting), only point
//! coordinates move. All of them preserve `id`, `weight`, `group` and `closed`
//! and bump [`Geo::version`]. Empty or degenerate input is a no-op, never a
//! panic, and everything below produces finite output for finite input.
//!
//! # Exact formulas
//!
//! ## Conventions
//!
//! `p = (x, y, z)`. For an [`Axis`] the triple `(u, v, w)` is the coordinates
//! in axis order, `u` being the one *along* the axis and `(v, w)` the two
//! perpendicular ones:
//!
//! | [`Axis`] | `u` | `v` | `w` |
//! |----------|-----|-----|-----|
//! | `X`      | x   | y   | z   |
//! | `Y`      | y   | x   | z   |
//! | `Z`      | z   | x   | y   |
//!
//! `mid` / `half` are the midpoint / half-extent of `u` over the whole `Geo`
//! (from [`Geo::bbox`]):
//!
//! ```text
//! u_min, u_max = bbox extents of u        mid  = (u_max + u_min) / 2
//! half         = (u_max - u_min) / 2
//! ```
//!
//! `twist` and `taper` use the normalised position
//!
//! ```text
//! u_norm = (u - mid) / half      in [-1, 1],  0 at the bbox centre
//! ```
//!
//! A degenerate extent (`half == 0`, e.g. a single point or a flat object)
//! gives `u_norm = 0`, i.e. no warp. An empty `Geo` (no bbox at all) is the
//! identity as well.
//!
//! ## `bend(geo, k, axis)`
//!
//! Curvature `k` in rad per unit. The `u` axis is rolled onto a circular arc of
//! radius `1/k`; the perpendicular coordinate `v` is sheared to follow the arc
//! while keeping its offset, so arc length along `u` is preserved and `w` is
//! left alone:
//!
//! ```text
//! a  = k * u
//! u' = sin(a) / k
//! v' = v + (1 - cos(a)) / k        computed as v + 2 sin^2(a/2) / k
//! w' = w
//! ```
//!
//! `k > 0` bends towards `+v`, `k < 0` towards `-v`, and `k = 0` is the
//! identity (the limit `u' -> u`, `v' -> v`). The derivative of `(u', v')`
//! w.r.t. `u` has unit norm, hence arc length along `u` is preserved.
//!
//! ## `twist(geo, turns, axis)`
//!
//! ```text
//! theta = turns * 2*pi * u_norm
//! u' = u
//! v' =  v cos(theta) - w sin(theta)
//! w' =  v sin(theta) + w cos(theta)
//! ```
//!
//! `turns` is measured per unit `u_norm`, so the two bbox ends twist by
//! `±turns * 2*pi`. With `turns = 0.25` a point at the end of the bbox
//! (`u_norm = ±1`) is rotated by exactly `0.5*pi` = 90°; at a quarter of the
//! bbox (`u_norm = ±0.5`) the rotation is 45°. `turns = 0` is the identity.
//!
//! ## `taper(geo, k, axis)`
//!
//! ```text
//! s  = 1 + k * u_norm
//! u' = u
//! v' = s * v
//! w' = s * w
//! ```
//!
//! The ends scale by `1 ± k`, the bbox centre is fixed. `k = 0` is the
//! identity. `|k| > 1` mirrors past one end — still continuous and finite.
//!
//! ## `spherize(geo, amount)`
//!
//! Radial bulge in the `xy` plane with `r = hypot(x, y) / r_max`, where
//! `r_max = max hypot(x, y)` over the whole `Geo` (`r_max == 0` -> identity):
//!
//! ```text
//! f  = 1 + amount * (1 - r^2)
//! x' = f x,  y' = f y,  z' = z
//! ```
//!
//! Points on the rim (`r = 1`) do not move. `amount = 0` is the identity.
//!
//! ## `polar_unwrap(geo, r_max)`
//!
//! ```text
//! r  = hypot(x, y)
//! x' = atan2(y, x) / pi          in (-1, 1]
//! y' = min(r, r_max) / r_max     in [0, 1]
//! z' = 0                         (z unused)
//! ```
//!
//! `r_max <= 0` (or non-finite) is the identity: there is no scale to divide by.
//!
//! ## `noise(geo, amp, freq, seed)`
//!
//! Smooth 3D value noise: an integer lattice hashed with splitmix64, values in
//! `[-1, 1)`, smoothstep fade `fade(t) = t^2 (3 - 2t)` and trilinear
//! interpolation; one independent field per displacement component:
//!
//! ```text
//! q  = freq * p
//! n  = (value_noise(q, seed, 0), value_noise(q, seed, 1), value_noise(q, seed, 2))
//! p' = p + amp * n
//! ```
//!
//! Deterministic from `seed` alone (no clock, no RNG state). `amp = 0` is the
//! identity, `freq = 0` is a constant displacement, and the field is continuous
//! everywhere (smoothstep fade, trilinear blend).

use owb_core::geo::{Geo, Stroke};
use std::f64::consts::{PI, TAU};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Axis {
    X,
    Y,
    Z,
}

/// Index triple `(u, v, w)` for `axis`: index along the axis, then the two
/// perpendicular coordinates. See the module docs.
fn axis_idx(axis: Axis) -> (usize, usize, usize) {
    match axis {
        Axis::X => (0, 1, 2),
        Axis::Y => (1, 0, 2),
        Axis::Z => (2, 0, 1),
    }
}

/// Apply `f` to every point, keeping stroke identity and bumping the version.
fn map_geo<F: FnMut([f64; 3]) -> [f64; 3]>(geo: &Geo, mut f: F) -> Geo {
    let mut out = Geo {
        strokes: Vec::with_capacity(geo.strokes.len()),
        version: geo.version,
    };
    for s in &geo.strokes {
        out.strokes.push(Stroke {
            pts: s.pts.iter().map(|&p| f(p)).collect(),
            weight: s.weight,
            id: s.id,
            group: s.group,
            closed: s.closed,
        });
    }
    out.bump();
    out
}

fn identity(geo: &Geo) -> Geo {
    map_geo(geo, |p| p)
}

/// `(lu, lv, lw, mid, half)` — axis indices plus the normalisation of `u`.
fn axis_frame(geo: &Geo, axis: Axis) -> (usize, usize, usize, f64, f64) {
    let (lu, lv, lw) = axis_idx(axis);
    match geo.bbox() {
        Some((lo, hi)) => (lu, lv, lw, (lo[lu] + hi[lu]) * 0.5, (hi[lu] - lo[lu]) * 0.5),
        None => (lu, lv, lw, 0.0, 0.0),
    }
}

pub fn bend(geo: &Geo, curvature: f64, axis: Axis) -> Geo {
    if curvature == 0.0 {
        return identity(geo);
    }
    let (lu, lv, _) = axis_idx(axis);
    let k = curvature;
    map_geo(geo, |p| {
        let a = k * p[lu];
        let mut q = p;
        q[lu] = a.sin() / k;
        // (1 - cos a) / k without cancellation: 1 - cos a = 2 sin^2(a/2).
        q[lv] = p[lv] + 2.0 * (0.5 * a).sin().powi(2) / k;
        q
    })
}

pub fn twist(geo: &Geo, turns: f64, axis: Axis) -> Geo {
    if turns == 0.0 {
        return identity(geo);
    }
    let (lu, lv, lw, mid, half) = axis_frame(geo, axis);
    if half == 0.0 {
        return identity(geo);
    }
    map_geo(geo, |p| {
        let theta = turns * TAU * ((p[lu] - mid) / half);
        let (sin_t, cos_t) = theta.sin_cos();
        let (v, w) = (p[lv], p[lw]);
        let mut q = p;
        q[lv] = v * cos_t - w * sin_t;
        q[lw] = v * sin_t + w * cos_t;
        q
    })
}

pub fn taper(geo: &Geo, k: f64, axis: Axis) -> Geo {
    if k == 0.0 {
        return identity(geo);
    }
    let (lu, lv, lw, mid, half) = axis_frame(geo, axis);
    if half == 0.0 {
        return identity(geo);
    }
    map_geo(geo, |p| {
        let s = 1.0 + k * ((p[lu] - mid) / half);
        let mut q = p;
        q[lv] = s * p[lv];
        q[lw] = s * p[lw];
        q
    })
}

pub fn spherize(geo: &Geo, amount: f64) -> Geo {
    if amount == 0.0 {
        return identity(geo);
    }
    let mut r_max = 0.0f64;
    for s in &geo.strokes {
        for p in &s.pts {
            let r = (p[0] * p[0] + p[1] * p[1]).sqrt();
            if r > r_max {
                r_max = r;
            }
        }
    }
    if !(r_max > 0.0) {
        return identity(geo);
    }
    map_geo(geo, |p| {
        let r = (p[0] * p[0] + p[1] * p[1]).sqrt() / r_max;
        let f = 1.0 + amount * (1.0 - r * r);
        [f * p[0], f * p[1], p[2]]
    })
}

/// Cartesian -> polar unwrap: x' = atan2(y, x) / pi, y' = r / r_max.
pub fn polar_unwrap(geo: &Geo, r_max: f64) -> Geo {
    if !(r_max > 0.0) || !r_max.is_finite() {
        return identity(geo);
    }
    map_geo(geo, |p| {
        let r = (p[0] * p[0] + p[1] * p[1]).sqrt();
        [p[1].atan2(p[0]) / PI, r.min(r_max) / r_max, 0.0]
    })
}

/// Smooth pseudo-random displacement field (deterministic from `seed`).
pub fn noise(geo: &Geo, amp: f64, freq: f64, seed: u64) -> Geo {
    if amp == 0.0 {
        return identity(geo);
    }
    map_geo(geo, |p| {
        // A non-finite coordinate has no meaningful displacement and must not
        // leak `inf`/`NaN` into the output: clamp it to the end of the lattice
        // range (`NaN` has no direction, so it pins to the origin). Finite
        // coordinates are used verbatim (issue #3).
        let base = [clamp_coord(p[0]), clamp_coord(p[1]), clamp_coord(p[2])];
        let q = [base[0] * freq, base[1] * freq, base[2] * freq];
        [
            base[0] + amp * value_noise(q, seed, 0),
            base[1] + amp * value_noise(q, seed, 1),
            base[2] + amp * value_noise(q, seed, 2),
        ]
    })
}

/// Finite stand-in for a coordinate that is `±inf` or `NaN`.
fn clamp_coord(v: f64) -> f64 {
    if v.is_finite() {
        v
    } else if v.is_nan() {
        0.0
    } else if v > 0.0 {
        CELL_LIMIT
    } else {
        -CELL_LIMIT
    }
}

// --- value noise -----------------------------------------------------------

/// splitmix64 finaliser.
fn splitmix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Hashed lattice value in `[-1, 1)` at integer cell `c` for `(seed, component)`.
fn lattice(c: [i64; 3], seed: u64, comp: u64) -> f64 {
    let mut h = seed ^ 0x9E37_79B9_7F4A_7C15 ^ comp.wrapping_mul(0xD1B5_4A32_D192_ED03);
    h = splitmix64(h ^ (c[0] as u64).wrapping_mul(0xA076_1D64_78BD_642F));
    h = splitmix64(h ^ (c[1] as u64).wrapping_mul(0xE703_7ED1_A0B4_28DB));
    h = splitmix64(h ^ (c[2] as u64).wrapping_mul(0x8EBC_6AF0_9C88_C6E3));
    // 53 random bits -> [0, 2) -> [-1, 1)
    ((h >> 11) as f64) * (1.0 / 4_503_599_627_370_496.0) - 1.0
}

fn fade(t: f64) -> f64 {
    t * t * (3.0 - 2.0 * t)
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

/// Largest lattice cell coordinate used by [`cell_of`]: `2^53`, the largest
/// integer a `f64` represents exactly. It leaves the `+1` neighbour offsets far
/// inside `i64`, so the lattice arithmetic cannot overflow.
const CELL_LIMIT: f64 = 9_007_199_254_740_992.0;

/// Integer lattice cell of `v` plus the fractional position inside it, both
/// finite and inside `[0, 1]` for the fraction.
///
/// Finite coordinates below `2^53` map to their own cell exactly (so the field is
/// unchanged for any realistic geometry). Huge finite coordinates saturate onto
/// the outermost cell with fraction `1`, and non-finite ones (`inf`, `NaN`) fall
/// back to the origin cell: without this, `f64 as i64` saturates to `i64::MAX`
/// and the following `+1` overflowed in overflow-checked builds (issue #3).
fn cell_of(v: f64) -> (i64, f64) {
    if !v.is_finite() {
        return (0, 0.0);
    }
    let f = v.floor().clamp(-CELL_LIMIT, CELL_LIMIT);
    let frac = (v - f).clamp(0.0, 1.0);
    (f as i64, frac)
}

/// Trilinear value noise over a hashed lattice, in `[-1, 1)`.
fn value_noise(p: [f64; 3], seed: u64, comp: u64) -> f64 {
    let (c0, f0) = cell_of(p[0]);
    let (c1, f1) = cell_of(p[1]);
    let (c2, f2) = cell_of(p[2]);
    let c = [c0, c1, c2];
    let t = [fade(f0), fade(f1), fade(f2)];
    // `wrapping_add` keeps the neighbour offsets total even at the edges of the
    // lattice: no overflow in debug builds (issue #3).
    let at = |dx: i64, dy: i64, dz: i64| {
        lattice(
            [
                c[0].wrapping_add(dx),
                c[1].wrapping_add(dy),
                c[2].wrapping_add(dz),
            ],
            seed,
            comp,
        )
    };

    let x00 = lerp(at(0, 0, 0), at(1, 0, 0), t[0]);
    let x10 = lerp(at(0, 1, 0), at(1, 1, 0), t[0]);
    let x01 = lerp(at(0, 0, 1), at(1, 0, 1), t[0]);
    let x11 = lerp(at(0, 1, 1), at(1, 1, 1), t[0]);
    let y0 = lerp(x00, x10, t[1]);
    let y1 = lerp(x01, x11, t[1]);
    lerp(y0, y1, t[2])
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::GeoBuilder;

    const EPS: f64 = 1e-9;

    const AXES: [Axis; 3] = [Axis::X, Axis::Y, Axis::Z];

    fn sample() -> Geo {
        let mut b = GeoBuilder::new();
        b.stroke(
            vec![[0.0, 0.0, 0.0], [1.0, 1.0, 0.0], [2.0, -0.5, 1.0]],
            0.75,
            3,
        );
        b.stroke_closed(
            vec![[-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.5]],
            0.5,
            7,
        );
        b.build()
    }

    fn assert_points_eq(a: &Geo, b: &Geo, eps: f64) {
        assert_eq!(a.strokes.len(), b.strokes.len(), "stroke count");
        for (sa, sb) in a.strokes.iter().zip(b.strokes.iter()) {
            assert_eq!(sa.pts.len(), sb.pts.len(), "point count");
            for (pa, pb) in sa.pts.iter().zip(sb.pts.iter()) {
                for k in 0..3 {
                    assert!(
                        (pa[k] - pb[k]).abs() <= eps,
                        "point mismatch: {pa:?} vs {pb:?} at {k}"
                    );
                }
            }
        }
    }

    fn assert_all_finite(g: &Geo, what: &str) {
        for s in &g.strokes {
            for p in &s.pts {
                for k in 0..3 {
                    assert!(p[k].is_finite(), "{what}: non-finite {:?}", p);
                }
            }
        }
    }

    #[test]
    fn warp_bend_zero_curvature_is_identity() {
        let g = sample();
        for axis in AXES {
            assert_points_eq(&g, &bend(&g, 0.0, axis), EPS);
        }
    }

    #[test]
    fn warp_twist_zero_turns_is_identity() {
        let g = sample();
        for axis in AXES {
            assert_points_eq(&g, &twist(&g, 0.0, axis), EPS);
        }
    }

    #[test]
    fn warp_taper_zero_is_identity() {
        let g = sample();
        for axis in AXES {
            assert_points_eq(&g, &taper(&g, 0.0, axis), EPS);
        }
    }

    #[test]
    fn warp_spherize_zero_is_identity() {
        let g = sample();
        assert_points_eq(&g, &spherize(&g, 0.0), EPS);
    }

    #[test]
    fn warp_polar_zero_rmax_is_identity() {
        let g = sample();
        assert_points_eq(&g, &polar_unwrap(&g, 0.0), EPS);
        assert_points_eq(&g, &polar_unwrap(&g, -1.0), EPS);
    }

    #[test]
    fn warp_noise_zero_amp_is_identity() {
        let g = sample();
        assert_points_eq(&g, &noise(&g, 0.0, 2.0, 42), EPS);
    }

    #[test]
    fn warp_twist_quarter_turn_rotates_point_at_r1_by_90_degrees() {
        // bbox along x is [0, 2]: mid = 1, half = 1, so the point at x = 2 has
        // u_norm = 1 and theta = 0.25 * 2pi * 1 = pi/2.
        let mut b = GeoBuilder::new();
        b.stroke(vec![[0.0, 1.0, 0.0], [2.0, 1.0, 0.0]], 1.0, 0);
        let g = b.build();
        let w = twist(&g, 0.25, Axis::X);
        let (p0, p1) = (w.strokes[0].pts[0], w.strokes[0].pts[1]);

        // u_norm = -1 -> -90 deg: (v, w) = (1, 0) -> (0, -1)
        assert!((p0[0] - 0.0).abs() < EPS);
        assert!(p0[1].abs() < EPS);
        assert!((p0[2] + 1.0).abs() < EPS);

        // u_norm = +1 -> +90 deg: (v, w) = (1, 0) -> (0, 1)
        assert!((p1[0] - 2.0).abs() < EPS);
        assert!(p1[1].abs() < EPS);
        assert!((p1[2] - 1.0).abs() < EPS);

        // radius in the perpendicular plane is preserved and the swept angle is
        // exactly pi/2.
        let r = (p1[1] * p1[1] + p1[2] * p1[2]).sqrt();
        assert!((r - 1.0).abs() < EPS);
        let swept = p1[2].atan2(p1[1]);
        assert!(
            (swept - std::f64::consts::FRAC_PI_2).abs() < EPS,
            "swept {swept}"
        );
    }

    #[test]
    fn warp_twist_rotates_perpendicular_coords_only() {
        let g = sample();
        for axis in AXES {
            let (lu, _, _) = axis_idx(axis);
            let w = twist(&g, 0.3, axis);
            for (sa, sw) in g.strokes.iter().zip(w.strokes.iter()) {
                for (pa, pw) in sa.pts.iter().zip(sw.pts.iter()) {
                    assert!((pa[lu] - pw[lu]).abs() < EPS);
                }
            }
        }
    }

    #[test]
    fn warp_bend_preserves_arc_length_along_axis() {
        // The mapped axis point (u', v') moves at unit speed w.r.t. u.
        let mut b = GeoBuilder::new();
        b.stroke(
            vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]],
            1.0,
            0,
        );
        let g = b.build();
        let w = bend(&g, 0.8, Axis::X);
        let mut len = 0.0;
        for seg in w.strokes[0].pts.windows(2) {
            let dx = seg[1][0] - seg[0][0];
            let dy = seg[1][1] - seg[0][1];
            len += (dx * dx + dy * dy).sqrt();
        }
        // chord length over a unit arc at curvature 0.8 is slightly under 1 each.
        assert!(len > 1.9 && len < 2.0 + EPS, "len {len}");
        assert_all_finite(&w, "bend");
    }

    #[test]
    fn warp_taper_scales_ends_and_keeps_centre() {
        let mut b = GeoBuilder::new();
        // axis X bbox [-1, 1]: mid = 0, half = 1.
        b.stroke(
            vec![[-1.0, 2.0, 1.0], [0.0, 2.0, 1.0], [1.0, 2.0, 1.0]],
            1.0,
            0,
        );
        let g = b.build();
        let t = taper(&g, 0.5, Axis::X);
        let pts = &t.strokes[0].pts;
        // u_norm = -1 -> s = 0.5 ; u_norm = 0 -> s = 1 ; u_norm = 1 -> s = 1.5
        assert!((pts[0][1] - 1.0).abs() < EPS);
        assert!((pts[0][2] - 0.5).abs() < EPS);
        assert!((pts[1][1] - 2.0).abs() < EPS);
        assert!((pts[1][2] - 1.0).abs() < EPS);
        assert!((pts[2][1] - 3.0).abs() < EPS);
        assert!((pts[2][2] - 1.5).abs() < EPS);
    }

    #[test]
    fn warp_spherize_bulges_centre_and_pins_rim() {
        let mut b = GeoBuilder::new();
        b.stroke(vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]], 1.0, 0);
        let g = b.build();
        let s = spherize(&g, 0.5);
        // r_max = 1: the rim (r = 1) is unchanged; the origin stays put because
        // x = y = 0 but the radius factor is 1.5 there.
        assert!((s.strokes[0].pts[0][0]).abs() < EPS);
        assert!((s.strokes[0].pts[1][0] - 1.0).abs() < EPS);

        let mut b2 = GeoBuilder::new();
        b2.stroke(vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]], 1.0, 0);
        b2.stroke(vec![[0.25, 0.0, 0.0]], 1.0, 0);
        let g2 = b2.build();
        let s2 = spherize(&g2, 0.5);
        // x = 0.25, r = 0.25 -> f = 1 + 0.5 * (1 - 0.0625) = 1.46875
        assert!((s2.strokes[1].pts[0][0] - 0.25 * 1.46875).abs() < EPS);
    }

    #[test]
    fn warp_polar_unwrap_maps_known_points() {
        let mut b = GeoBuilder::new();
        b.stroke(
            vec![
                [1.0, 0.0, 9.0],
                [0.0, 1.0, 0.0],
                [-1.0, 0.0, 0.0],
                [3.0, 0.0, 0.0],
            ],
            1.0,
            0,
        );
        let g = b.build();
        let w = polar_unwrap(&g, 1.0);
        let pts = &w.strokes[0].pts;
        let expect = [
            [0.0, 1.0, 0.0], // atan2(0, 1) = 0, r = 1
            [0.5, 1.0, 0.0], // atan2(1, 0) = pi/2
            [1.0, 1.0, 0.0], // atan2(0, -1) = pi
            [0.0, 1.0, 0.0], // r = 3 clamped to r_max = 1
        ];
        for (p, e) in pts.iter().zip(expect.iter()) {
            for k in 0..3 {
                assert!((p[k] - e[k]).abs() < EPS, "{p:?} vs {e:?} at {k}");
            }
        }
    }

    #[test]
    fn warp_noise_is_deterministic_per_seed() {
        let g = sample();
        let a = noise(&g, 0.5, 1.5, 7);
        let b = noise(&g, 0.5, 1.5, 7);
        assert_eq!(a.strokes, b.strokes, "same seed must be identical");

        let c = noise(&g, 0.5, 1.5, 8);
        let mut differs = false;
        for (sa, sc) in a.strokes.iter().zip(c.strokes.iter()) {
            for (pa, pc) in sa.pts.iter().zip(sc.pts.iter()) {
                for k in 0..3 {
                    if (pa[k] - pc[k]).abs() > 1e-6 {
                        differs = true;
                    }
                }
            }
        }
        assert!(differs, "different seed must change the field");
    }

    #[test]
    fn warp_noise_is_smooth_and_bounded() {
        let mut b = GeoBuilder::new();
        b.stroke(
            vec![[0.0, 0.0, 0.0], [1e-4, 0.0, 0.0], [0.5, 0.5, 0.25]],
            1.0,
            0,
        );
        let g = b.build();
        let w = noise(&g, 1.0, 1.0, 3);
        let (p0, p1) = (w.strokes[0].pts[0], w.strokes[0].pts[1]);
        for k in 0..3 {
            assert!((p0[k] - p1[k]).abs() < 0.01, "discontinuity at {k}");
            assert!(p0[k].abs() <= 1.0 + 1e-12);
        }
        assert_all_finite(&w, "noise");
    }

    #[test]
    fn warp_preserves_ids_weights_groups_closed_and_bumps_version() {
        let g = sample();
        let warped = [
            bend(&g, 0.5, Axis::Y),
            twist(&g, 0.2, Axis::X),
            taper(&g, 0.2, Axis::Z),
            spherize(&g, 0.2),
            polar_unwrap(&g, 1.0),
            noise(&g, 0.1, 2.0, 1),
        ];
        for w in warped {
            assert_eq!(w.version, g.version + 1, "version must bump once");
            assert_eq!(w.strokes.len(), g.strokes.len());
            for (a, b) in g.strokes.iter().zip(w.strokes.iter()) {
                assert_eq!(a.id, b.id);
                assert_eq!(a.weight, b.weight);
                assert_eq!(a.group, b.group);
                assert_eq!(a.closed, b.closed);
                assert_eq!(a.pts.len(), b.pts.len());
            }
        }
    }

    #[test]
    fn warp_empty_geo_is_a_noop() {
        let g = Geo::new();
        let warped = [
            bend(&g, 1.0, Axis::X),
            twist(&g, 0.5, Axis::Y),
            taper(&g, 0.5, Axis::Z),
            spherize(&g, 1.0),
            polar_unwrap(&g, 1.0),
            noise(&g, 1.0, 1.0, 0),
        ];
        for w in warped {
            assert!(w.is_empty());
            assert_eq!(w.version, g.version + 1);
        }
    }

    #[test]
    fn warp_outputs_are_finite_for_every_input() {
        // Degenerate: one point at the origin (r_max = 0, half extent = 0).
        let mut b = GeoBuilder::new();
        b.stroke(vec![[0.0, 0.0, 0.0]], 1.0, 0);
        let point = b.build();

        // Zero extent along the warp axis but non-zero elsewhere.
        let mut b = GeoBuilder::new();
        b.stroke(vec![[0.0, -2.0, 1.0], [0.0, 2.0, -1.0]], 1.0, 0);
        let flat = b.build();

        // Large coordinates and strong parameters.
        let mut b = GeoBuilder::new();
        b.stroke(vec![[-1e6, 1e6, -1e6], [1e6, -1e6, 1e6]], 1.0, 0);
        let big = b.build();

        let sampled = sample();
        for (name, g) in [
            ("point", &point),
            ("flat", &flat),
            ("big", &big),
            ("sample", &sampled),
        ] {
            for axis in AXES {
                assert_all_finite(&bend(g, 3.0, axis), &format!("{name} bend"));
                assert_all_finite(&bend(g, -3.0, axis), &format!("{name} bend-"));
                assert_all_finite(&twist(g, 2.5, axis), &format!("{name} twist"));
                assert_all_finite(&taper(g, -2.0, axis), &format!("{name} taper"));
            }
            assert_all_finite(&spherize(g, 4.0), &format!("{name} spherize"));
            assert_all_finite(&spherize(g, -4.0), &format!("{name} spherize-"));
            assert_all_finite(&polar_unwrap(g, 2.0), &format!("{name} polar"));
            assert_all_finite(&noise(g, 1.0, 50.0, 99), &format!("{name} noise"));
            assert_all_finite(&noise(g, -1.0, 0.0, 99), &format!("{name} noise0"));
        }
    }

    #[test]
    fn warp_degenerate_parameters_keep_geometry_sane() {
        // Flat along the twist axis: half extent 0 -> identity (no division by 0).
        let mut b = GeoBuilder::new();
        b.stroke(vec![[0.0, -2.0, 1.0], [0.0, 2.0, -1.0]], 1.0, 0);
        let flat = b.build();
        assert_points_eq(&flat, &twist(&flat, 0.5, Axis::X), EPS);
        assert_points_eq(&flat, &taper(&flat, 0.5, Axis::X), EPS);

        // Everything at the origin: r_max = 0 -> identity for spherize.
        let mut b = GeoBuilder::new();
        b.stroke(vec![[0.0, 0.0, 0.0], [0.0, 0.0, 1.0]], 1.0, 0);
        let axis_only = b.build();
        assert_points_eq(&axis_only, &spherize(&axis_only, 2.0), EPS);
    }

    // ---- regression (issue #3)

    /// Huge finite and non-finite coordinates must not overflow the noise
    /// lattice (debug builds: `attempt to add with overflow`) and must stay
    /// finite.
    #[test]
    fn issue_3_noise_survives_huge_and_non_finite_coordinates() {
        let mut b = GeoBuilder::new();
        b.stroke(vec![[1e19, 0.0, 0.0], [1e19, -1e19, 1e19]], 1.0, 0);
        let big = b.build();
        let w = noise(&big, 0.5, 1.0, 3);
        assert_all_finite(&w, "noise 1e19");
        assert_eq!(w.strokes[0].pts.len(), 2);
        assert_eq!(w.version, big.version + 1);
        assert_eq!(w.strokes[0].id, big.strokes[0].id);
        // Deterministic, as for any other input.
        assert_eq!(noise(&big, 0.5, 1.0, 3).strokes, w.strokes);

        // A huge frequency pushes the sampled coordinate out of `i64` range on
        // its own (q = p * freq overflows to infinity).
        assert_all_finite(&noise(&big, 1.0, 1e300, 9), "noise huge freq");

        // Non-finite input: no panic, finite output.
        let mut b = GeoBuilder::new();
        b.stroke(
            vec![
                [f64::INFINITY, 0.0, 0.0],
                [0.0, f64::NEG_INFINITY, 0.0],
                [f64::NAN, 0.0, 4.0],
            ],
            1.0,
            0,
        );
        let bad = b.build();
        let w = noise(&bad, 0.5, 1.0, 3);
        assert_all_finite(&w, "noise non-finite points");
        assert_eq!(w.strokes[0].pts.len(), 3);
        assert_all_finite(&noise(&bad, 1.0, f64::INFINITY, 9), "noise inf freq");
        assert_all_finite(&noise(&bad, 1.0, 0.0, 9), "noise zero freq");
    }
}
