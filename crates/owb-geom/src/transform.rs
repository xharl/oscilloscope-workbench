//! 2D/3D affine transforms.
//!
//! Column-vector convention: a point `p` is transformed as `m * [x, y, z, 1]^T`,
//! so the translation lives in `m[0..3][3]` and `mul(a, b)` applies `b` first,
//! then `a`. Matrices are row-major `[[f64; 4]; 4]`; only affine matrices are
//! built here — the bottom row stays `[0, 0, 0, 1]` and `apply` ignores the
//! homogeneous `w` (perspective belongs to `geom::project`, not to this node).

use owb_core::geo::Geo;

pub type Mat4 = [[f64; 4]; 4];

/// An axis shorter than this is treated as degenerate and yields no rotation
/// (public functions must not panic on degenerate input).
const AXIS_EPS: f64 = 1e-12;

pub fn identity() -> Mat4 {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

pub fn translate(t: [f64; 3]) -> Mat4 {
    let mut m = identity();
    m[0][3] = t[0];
    m[1][3] = t[1];
    m[2][3] = t[2];
    m
}

pub fn scale(s: [f64; 3]) -> Mat4 {
    let mut m = identity();
    m[0][0] = s[0];
    m[1][1] = s[1];
    m[2][2] = s[2];
    m
}

/// Shear matrix: `x += sh_xy·y + sh_xz·z`, `y += sh_yz·z` (`z` untouched).
///
/// Upper triangular with a unit diagonal, so all-zero shears are exactly
/// [`identity`]; the graph's `transform` node multiplies it between the
/// rotations and the scale (`T · Rz · Ry · Rx · Sh · S`).
pub fn shear(sh_xy: f64, sh_xz: f64, sh_yz: f64) -> Mat4 {
    let mut m = identity();
    m[0][1] = sh_xy;
    m[0][2] = sh_xz;
    m[1][2] = sh_yz;
    m
}

/// Rotation about an arbitrary axis (Rodrigues), radians.
///
/// The axis is normalised internally; a zero-length (or non-finite) axis
/// returns the identity.
pub fn rotate_axis(axis: [f64; 3], angle_rad: f64) -> Mat4 {
    let len = (axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2]).sqrt();
    if !len.is_finite() || len <= AXIS_EPS {
        return identity();
    }
    let kx = axis[0] / len;
    let ky = axis[1] / len;
    let kz = axis[2] / len;

    let (s, c) = angle_rad.sin_cos();
    let t = 1.0 - c;

    // R = I·cos + sin·[k]× + (1 − cos)·k·kᵀ
    let mut m = identity();
    m[0][0] = c + kx * kx * t;
    m[0][1] = kx * ky * t - kz * s;
    m[0][2] = kx * kz * t + ky * s;
    m[1][0] = ky * kx * t + kz * s;
    m[1][1] = c + ky * ky * t;
    m[1][2] = ky * kz * t - kx * s;
    m[2][0] = kz * kx * t - ky * s;
    m[2][1] = kz * ky * t + kx * s;
    m[2][2] = c + kz * kz * t;
    m
}

/// Matrix product a * b (column-vector convention: apply b first, then a).
pub fn mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = identity();
    for i in 0..4 {
        for j in 0..4 {
            let mut acc = 0.0;
            for k in 0..4 {
                acc += a[i][k] * b[k][j];
            }
            out[i][j] = acc;
        }
    }
    out
}

/// `m` applied about `pivot`: `T(pivot) · m · T(−pivot)`.
///
/// The linear part (rotation/scale/shear) of `m` acts with the pivot as its
/// fixed point; any translation carried by `m` still moves the pivot, exactly
/// as the translation column of the product implies.
pub fn about_pivot(m: &Mat4, pivot: [f64; 3]) -> Mat4 {
    let to_origin = translate([-pivot[0], -pivot[1], -pivot[2]]);
    let back = translate(pivot);
    mul(&mul(&back, m), &to_origin)
}

/// Apply to every point; ids, weights, groups and closed flags survive; bumps version.
pub fn apply(geo: &Geo, m: &Mat4) -> Geo {
    let mut out = geo.clone();
    for s in &mut out.strokes {
        for p in &mut s.pts {
            *p = transform_point(m, *p);
        }
    }
    out.bump();
    out
}

/// Affine point transform `m * [x, y, z, 1]^T` (the `w` row is not used).
fn transform_point(m: &Mat4, p: [f64; 3]) -> [f64; 3] {
    let (x, y, z) = (p[0], p[1], p[2]);
    [
        m[0][0] * x + m[0][1] * y + m[0][2] * z + m[0][3],
        m[1][0] * x + m[1][1] * y + m[1][2] * z + m[1][3],
        m[2][0] * x + m[2][1] * y + m[2][2] * z + m[2][3],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::{GeoBuilder, StrokeId};

    const TOL: f64 = 1e-12;

    fn close(a: [f64; 3], b: [f64; 3]) -> bool {
        (0..3).all(|k| (a[k] - b[k]).abs() <= TOL)
    }

    fn check_point(m: &Mat4, p: [f64; 3], want: [f64; 3]) {
        let got = transform_point(m, p);
        assert!(
            close(got, want),
            "transform_point({p:?}) = {got:?}, want {want:?}"
        );
    }

    #[test]
    fn transform_identity_is_neutral() {
        let id = identity();
        check_point(&id, [3.0, -2.5, 7.25], [3.0, -2.5, 7.25]);
        let m = mul(&id, &rotate_axis([1.0, 2.0, 3.0], 0.9));
        let n = mul(&rotate_axis([1.0, 2.0, 3.0], 0.9), &id);
        for k in 0..4 {
            for j in 0..4 {
                assert!((m[k][j] - n[k][j]).abs() <= TOL);
            }
        }
    }

    #[test]
    fn transform_translate_and_scale_layout() {
        let t = translate([1.0, 2.0, 3.0]);
        // Column-vector convention: translation in m[0..3][3].
        assert_eq!(t[0][3], 1.0);
        assert_eq!(t[1][3], 2.0);
        assert_eq!(t[2][3], 3.0);
        assert_eq!(t[3], [0.0, 0.0, 0.0, 1.0]);
        check_point(&t, [0.0, 0.0, 0.0], [1.0, 2.0, 3.0]);
        check_point(&t, [1.0, 1.0, 1.0], [2.0, 3.0, 4.0]);

        let s = scale([2.0, -3.0, 0.5]);
        assert_eq!(s[0][0], 2.0);
        assert_eq!(s[1][1], -3.0);
        assert_eq!(s[2][2], 0.5);
        assert_eq!(s[3], [0.0, 0.0, 0.0, 1.0]);
        check_point(&s, [1.0, 2.0, 4.0], [2.0, -6.0, 2.0]);
    }

    #[test]
    fn transform_shear_is_identity_at_zero_and_offsets_the_cross_axis() {
        // All-zero shears are exactly the identity (the graph relies on this for the
        // legacy 2D bit-identity of a five-parameter `transform` node).
        assert_eq!(shear(0.0, 0.0, 0.0), identity());

        // x += sh_xy·y + sh_xz·z, y += sh_yz·z, z untouched.
        let m = shear(0.5, 0.25, -0.75);
        check_point(
            &m,
            [1.0, 2.0, 4.0],
            [1.0 + 0.5 * 2.0 + 0.25 * 4.0, 2.0 - 0.75 * 4.0, 4.0],
        );
        assert_eq!(m[1][0], 0.0);
        assert_eq!(m[2][0], 0.0);
        assert_eq!(m[2][1], 0.0);
        assert_eq!(m[2][2], 1.0);
    }

    #[test]
    fn transform_rotate_axis_z_quarter_turn_maps_x_to_y() {
        // Acceptance: rotate_axis([0,0,1], PI/2) maps (1,0,0) to (0,1,0), 1e-12.
        let m = rotate_axis([0.0, 0.0, 1.0], std::f64::consts::FRAC_PI_2);
        let got = transform_point(&m, [1.0, 0.0, 0.0]);
        assert!(
            (got[0] - 0.0).abs() <= 1e-12,
            "x component {} not ~0",
            got[0]
        );
        assert!(
            (got[1] - 1.0).abs() <= 1e-12,
            "y component {} not ~1",
            got[1]
        );
        assert_eq!(got[2], 0.0, "z must stay exactly 0 under z-rotation");
    }

    #[test]
    fn transform_rotate_axis_normalises_and_handles_arbitrary_axis() {
        // Unnormalised z axis behaves like the unit one.
        let a = rotate_axis([0.0, 0.0, 1.0], 0.37);
        let b = rotate_axis([0.0, 0.0, 42.0], 0.37);
        for i in 0..4 {
            for j in 0..4 {
                assert!((a[i][j] - b[i][j]).abs() <= TOL);
            }
        }

        // 120 degrees about (1,1,1) cycles the axes: x -> y -> z -> x.
        let axis = 1.0 / 3.0_f64.sqrt();
        let m = rotate_axis([axis, axis, axis], 2.0 * std::f64::consts::PI / 3.0);
        check_point(&m, [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
        check_point(&m, [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]);
        check_point(&m, [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
    }

    #[test]
    fn transform_rotate_axis_degenerate_is_identity() {
        assert_eq!(rotate_axis([0.0, 0.0, 0.0], 1.0), identity());
        assert_eq!(rotate_axis([0.0, 0.0, 0.0], 0.0), identity());
        assert_eq!(rotate_axis([f64::NAN, 0.0, 0.0], 1.0), identity());
    }

    #[test]
    fn transform_rotate_axis_preserves_lengths() {
        let m = rotate_axis([1.0, -2.0, 0.5], 1.234);
        for p in [
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.3, -0.7, 1.1],
        ] {
            let q = transform_point(&m, p);
            let lp = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt();
            let lq = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2]).sqrt();
            assert!((lp - lq).abs() <= TOL, "length {lp} -> {lq}");
        }

        // A point on the axis is fixed.
        let axis: [f64; 3] = [1.0, -2.0, 0.5];
        let len = (axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2]).sqrt();
        let on_axis = [
            axis[0] / len * 3.0,
            axis[1] / len * 3.0,
            axis[2] / len * 3.0,
        ];
        check_point(&m, on_axis, on_axis);
    }

    #[test]
    fn transform_mul_applies_b_then_a() {
        // Acceptance: mul(a,b) applies b first, then a — translate * scale.
        let a = translate([10.0, 0.0, 0.0]);
        let b = scale([2.0, 2.0, 2.0]);

        // b then a: (1,1,1) -> (2,2,2) -> (12,2,2)
        check_point(&mul(&a, &b), [1.0, 1.0, 1.0], [12.0, 2.0, 2.0]);
        // a then b: (1,1,1) -> (11,1,1) -> (22,2,2)
        check_point(&mul(&b, &a), [1.0, 1.0, 1.0], [22.0, 2.0, 2.0]);
    }

    #[test]
    fn transform_mul_is_associative() {
        let a = translate([1.0, -2.0, 0.5]);
        let b = rotate_axis([0.0, 0.0, 1.0], 0.6);
        let c = scale([2.0, 0.25, 3.0]);
        let left = mul(&mul(&a, &b), &c);
        let right = mul(&a, &mul(&b, &c));
        for p in [[0.0, 0.0, 0.0], [1.0, 2.0, -3.0], [-4.5, 0.25, 2.0]] {
            check_point(&left, p, transform_point(&right, p));
        }
    }

    #[test]
    fn transform_about_pivot_leaves_pivot_fixed() {
        // Acceptance: the pivot is a fixed point of the linear part.
        let pivot = [2.0, -3.0, 1.5];

        let rot = rotate_axis([0.0, 0.0, 1.0], 0.7);
        check_point(&about_pivot(&rot, pivot), pivot, pivot);

        let scl = scale([3.0, -0.5, 2.0]);
        check_point(&about_pivot(&scl, pivot), pivot, pivot);

        let combo = mul(&rotate_axis([1.0, 1.0, 0.0], 0.4), &scale([2.0, 3.0, 0.5]));
        check_point(&about_pivot(&combo, pivot), pivot, pivot);

        // Off-pivot behaviour: rotating about `pivot` is the same as
        // move-to-origin, rotate, move-back.
        let m = about_pivot(&rot, pivot);
        let q = [pivot[0] + 1.0, pivot[1], pivot[2]];
        let d = [1.0_f64, 0.0, 0.0];
        let c = 0.7_f64.cos();
        let s = 0.7_f64.sin();
        check_point(
            &m,
            q,
            [
                pivot[0] + c * d[0] - s * d[1],
                pivot[1] + s * d[0] + c * d[1],
                pivot[2],
            ],
        );

        // A pure translation commutes with the change of basis.
        let t = translate([1.0, 2.0, 3.0]);
        let tp = about_pivot(&t, pivot);
        check_point(&tp, pivot, [pivot[0] + 1.0, pivot[1] + 2.0, pivot[2] + 3.0]);
        assert_eq!((tp[0][0], tp[0][1], tp[0][2]), (t[0][0], t[0][1], t[0][2]));
    }

    #[test]
    fn transform_apply_preserves_ids_weights_groups_and_bumps_version() {
        let mut b = GeoBuilder::new();
        let s0 = b.stroke(vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]], 0.25, 3);
        let s1 = b.stroke_closed(
            vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
                [0.0, 1.0, 0.0],
            ],
            2.5,
            7,
        );
        let geo = b.build();
        let before_version = geo.version;

        let m = mul(&translate([5.0, -1.0, 2.0]), &scale([2.0, 2.0, 2.0]));
        let out = apply(&geo, &m);

        assert_eq!(out.strokes.len(), 2);
        assert_eq!(out.version, before_version + 1, "version must bump once");
        assert_eq!(geo.version, before_version, "input must not be mutated");

        // ids, weights, groups, closed flags and point counts survive.
        let want = [
            (&s0, 0, 0.25_f32, 3_u16, false),
            (&s1, 1, 2.5_f32, 7_u16, true),
        ];
        for (i, (_, id, weight, group, closed)) in want.iter().enumerate() {
            let s = &out.strokes[i];
            assert_eq!(s.id, StrokeId(*id));
            assert_eq!(s.weight, *weight);
            assert_eq!(s.group, *group);
            assert_eq!(s.closed, *closed);
            assert_eq!(s.pts.len(), geo.strokes[i].pts.len());
        }

        // Points moved: (x,y,z) -> (2x+5, 2y-1, 2z+2).
        check_point(&m, geo.strokes[0].pts[0], [5.0, -1.0, 2.0]);
        assert_eq!(out.strokes[0].pts[0], [5.0, -1.0, 2.0]);
        assert_eq!(out.strokes[1].pts[2], [7.0, 1.0, 2.0]);
    }

    #[test]
    fn transform_apply_identity_keeps_points_and_bumps_version() {
        let mut b = GeoBuilder::new();
        b.polyline(&[(1.5, -2.5), (0.0, 0.0)], 1.0, 0);
        let geo = b.build();
        let out = apply(&geo, &identity());
        assert_eq!(out.strokes[0].pts, geo.strokes[0].pts);
        assert_eq!(out.version, geo.version + 1);
    }

    #[test]
    fn transform_apply_empty_geo_is_safe() {
        let geo = Geo::new();
        let out = apply(&geo, &rotate_axis([0.0, 1.0, 0.0], 0.5));
        assert!(out.is_empty());
        assert_eq!(out.version, geo.version + 1);
    }

    #[test]
    fn transform_apply_keeps_z_zero_under_z_rotation() {
        let mut b = GeoBuilder::new();
        b.polyline(&[(1.0, 0.0), (0.0, 1.0), (-1.0, 0.0)], 1.0, 0);
        let geo = b.build();
        let out = apply(
            &geo,
            &rotate_axis([0.0, 0.0, 1.0], std::f64::consts::FRAC_PI_4),
        );
        for s in &out.strokes {
            for p in &s.pts {
                assert_eq!(p[2], 0.0, "2D input must stay on z = 0");
            }
        }
        // 45 degrees: (1,0) -> (√2/2, √2/2).
        let r = std::f64::consts::FRAC_1_SQRT_2;
        assert!(close(out.strokes[0].pts[0], [r, r, 0.0]));
    }
}
