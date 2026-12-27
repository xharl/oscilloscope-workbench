//! Camera projection 3D -> 2D.
//!
//! View space is built from the camera's three vectors (architecture §9.3):
//!
//! - `f = normalize(target - eye)` — forward,
//! - `r = normalize(cross(f, up))` — right,
//! - `u = cross(r, f)` — up (already unit: `r ⟂ f` and both are unit).
//!
//! A point `p` has view coordinates `X = (p - eye)·r`, `Y = (p - eye)·u`,
//! `Z = (p - eye)·f` — **forward positive**, so anything in front of the
//! camera has `Z > 0`.
//!
//! Output is the XY plane (`z = 0`); the view height maps to `[-1, 1]`:
//!
//! - orthographic: `(X, Y) / half_height`,
//! - perspective: `(X, Y) / (Z * tan(fov_deg / 2))`.
//!
//! Points on or behind the near plane (`Z <= NEAR_Z`) are dropped — no
//! near-plane clipping, so a stroke keeps its surviving points in order.
//! Stroke identity (`id`, `weight`, `group`, `closed`) survives; a stroke
//! whose points are all dropped disappears from the output. `version` bumps
//! once. Degenerate input (eye == target, `up` parallel to `f`, a zero
//! `half_height`, a `fov_deg` whose half-angle tangent is zero) yields an
//! empty stroke list instead of a panic or non-finite coordinates.

use owb_core::geo::{Geo, Stroke};

/// Near plane in view space: a point is kept only when `Z > NEAR_Z`.
const NEAR_Z: f64 = 1e-6;

/// A length (basis axis, `half_height`, `tan(fov/2)`) at or below this is
/// treated as degenerate — public functions must not panic or emit `inf`/`NaN`.
const DEGENERATE_EPS: f64 = 1e-12;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Camera {
    pub eye: [f64; 3],
    pub target: [f64; 3],
    pub up: [f64; 3],
    /// Vertical field of view, degrees (perspective).
    pub fov_deg: f64,
    /// Half-height of the view in world units (orthographic).
    pub half_height: f64,
    pub ortho: bool,
}

impl Camera {
    pub fn ortho_default() -> Self {
        Self {
            eye: [0.0, 0.0, 5.0],
            target: [0.0, 0.0, 0.0],
            up: [0.0, 1.0, 0.0],
            fov_deg: 45.0,
            half_height: 1.0,
            ortho: true,
        }
    }
}

/// Orthonormal view basis (`f` forward, `r` right, `u` up).
#[derive(Debug, Clone, Copy)]
struct Basis {
    f: [f64; 3],
    r: [f64; 3],
    u: [f64; 3],
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Unit vector, or `None` when the vector is non-finite / shorter than
/// `DEGENERATE_EPS` (a degenerate axis yields no basis, never a panic).
fn unit(v: [f64; 3]) -> Option<[f64; 3]> {
    let len = dot(v, v).sqrt();
    if !len.is_finite() || len <= DEGENERATE_EPS {
        None
    } else {
        Some([v[0] / len, v[1] / len, v[2] / len])
    }
}

/// Build the view basis, or `None` for a degenerate camera (`eye == target`,
/// or `up` collinear with the view direction).
fn basis(cam: &Camera) -> Option<Basis> {
    let f = unit(sub(cam.target, cam.eye))?;
    // cross(f, up) is already perpendicular to f; normalising makes r unit
    // and then u = cross(r, f) is unit as well (no second normalisation).
    let r = unit(cross(f, cam.up))?;
    let u = cross(r, f);
    Some(Basis { f, r, u })
}

/// Project 3D -> 2D (output z = 0); the view height maps to [-1, 1].
pub fn project(geo: &Geo, cam: &Camera) -> Geo {
    let mut out = geo.clone();
    out.strokes.clear();
    out.bump();

    let basis = match basis(cam) {
        Some(b) => b,
        // Degenerate camera: nothing is projectable (still a valid empty Geo).
        None => return out,
    };

    // Per-point divisor: a constant for ortho, `Z * tan(fov/2)` for perspective.
    let scale = if cam.ortho {
        if !cam.half_height.is_finite() || cam.half_height <= DEGENERATE_EPS {
            return out;
        }
        1.0 / cam.half_height
    } else {
        let tan_half = (cam.fov_deg.to_radians() * 0.5).tan();
        if !tan_half.is_finite() || tan_half <= DEGENERATE_EPS {
            return out;
        }
        tan_half // multiplied by Z per point below
    };

    for s in &geo.strokes {
        let mut pts = Vec::with_capacity(s.pts.len());
        for &p in &s.pts {
            let d = sub(p, cam.eye);
            let z = dot(d, basis.f);
            // Drops points on/behind the near plane. The `is_finite` guard also
            // rejects NaN/inf depth so bad input cannot poison the output.
            if !z.is_finite() || z <= NEAR_Z {
                continue;
            }
            let x = dot(d, basis.r);
            let y = dot(d, basis.u);
            let (px, py) = if cam.ortho {
                (x * scale, y * scale)
            } else {
                let k = z * scale;
                (x / k, y / k)
            };
            pts.push([px, py, 0.0]);
        }
        if pts.is_empty() {
            continue;
        }
        out.strokes.push(Stroke {
            pts,
            weight: s.weight,
            id: s.id,
            group: s.group,
            closed: s.closed,
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::{GeoBuilder, StrokeId};

    const TOL: f64 = 1e-12;

    fn close(got: [f64; 3], want: [f64; 3]) -> bool {
        (0..3).all(|k| (got[k] - want[k]).abs() <= TOL)
    }

    /// Perspective camera at `eye` looking at the origin, `up = +y`.
    fn persp(eye: [f64; 3], fov_deg: f64) -> Camera {
        Camera {
            eye,
            target: [0.0, 0.0, 0.0],
            up: [0.0, 1.0, 0.0],
            fov_deg,
            half_height: 1.0,
            ortho: false,
        }
    }

    /// All eight corners of the [-1, 1]^3 cube, as one open stroke.
    fn cube() -> Geo {
        let mut pts = Vec::with_capacity(8);
        for &x in &[-1.0_f64, 1.0] {
            for &y in &[-1.0_f64, 1.0] {
                for &z in &[-1.0_f64, 1.0] {
                    pts.push([x, y, z]);
                }
            }
        }
        let mut b = GeoBuilder::new();
        b.stroke(pts, 1.0, 0);
        b.build()
    }

    #[test]
    fn project_ortho_default_leaves_xy_unchanged() {
        // Acceptance: ortho_default (half_height = 1) leaves a z = 0 shape
        // untouched, bit-exact: r = +x, u = +y and the scale is exactly 1.
        let mut b = GeoBuilder::new();
        b.polyline(
            &[(1.5, -2.5), (0.0, 0.0), (-0.25, 0.75), (1.0 / 3.0, -7.0)],
            1.0,
            0,
        );
        let geo = b.build();
        let out = project(&geo, &Camera::ortho_default());

        assert_eq!(out.strokes.len(), 1);
        for (got, want) in out.strokes[0].pts.iter().zip(geo.strokes[0].pts.iter()) {
            assert_eq!(got, want, "ortho_default must not move a z = 0 point");
            assert_eq!(got[2], 0.0);
        }
    }

    #[test]
    fn project_ortho_cube_with_eye_on_plus_z_lands_inside_unit_square() {
        // Acceptance: a [-1, 1]^3 cube seen from +z projects inside [-1, 1]^2.
        let geo = cube();
        let out = project(&geo, &Camera::ortho_default());

        assert_eq!(out.strokes.len(), 1);
        assert_eq!(
            out.strokes[0].pts.len(),
            8,
            "no cube corner is behind the eye"
        );
        for p in &out.strokes[0].pts {
            assert!(
                p[0].abs() <= 1.0 + TOL && p[1].abs() <= 1.0 + TOL,
                "cube point {p:?} escapes the unit square"
            );
            assert_eq!(p[2], 0.0);
        }
        // The corners sit exactly on the square boundary.
        assert!(out.strokes[0]
            .pts
            .iter()
            .any(|p| close(*p, [1.0, 1.0, 0.0])));
        assert!(out.strokes[0]
            .pts
            .iter()
            .any(|p| close(*p, [-1.0, -1.0, 0.0])));
    }

    #[test]
    fn project_ortho_half_height_scales_by_inverse() {
        // half_height = 2 halves the view: a 1-unit offset maps to 0.5.
        let mut b = GeoBuilder::new();
        b.stroke(vec![[1.0, 1.0, 0.0], [-2.0, 0.5, 0.0]], 1.0, 0);
        let geo = b.build();
        let cam = Camera {
            half_height: 2.0,
            ..Camera::ortho_default()
        };
        let out = project(&geo, &cam);
        let pts = &out.strokes[0].pts;
        assert!(close(pts[0], [0.5, 0.5, 0.0]), "got {:?}", pts[0]);
        assert!(close(pts[1], [-1.0, 0.25, 0.0]), "got {:?}", pts[1]);
    }

    #[test]
    fn project_perspective_fov90_at_z2_halves_x_and_y() {
        // Acceptance: fov 90 at view Z = 2 gives scale 1 / (2 tan 45°) = 0.5.
        let mut b = GeoBuilder::new();
        b.stroke(
            vec![[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [2.0, -3.0, 0.0]],
            1.0,
            0,
        );
        let geo = b.build();
        // eye at z = 2 -> every z = 0 point has view Z = 2 exactly.
        let out = project(&geo, &persp([0.0, 0.0, 2.0], 90.0));
        let pts = &out.strokes[0].pts;
        assert!(close(pts[0], [0.5, 0.0, 0.0]), "got {:?}", pts[0]);
        assert!(close(pts[1], [0.0, 0.5, 0.0]), "got {:?}", pts[1]);
        assert!(close(pts[2], [1.0, -1.5, 0.0]), "got {:?}", pts[2]);
        for p in pts {
            assert_eq!(p[2], 0.0);
        }
    }

    #[test]
    fn project_perspective_scale_follows_depth() {
        // Same X/Y at increasing depth shrinks as 1 / Z (fov 90, tan 45° = 1).
        let mut b = GeoBuilder::new();
        b.stroke(
            vec![[1.0, 0.0, 0.0], [1.0, 0.0, 1.0], [1.0, 0.0, -1.0]],
            1.0,
            0,
        );
        let geo = b.build();
        // eye at z = 2: view Z = 2 - z -> 2, 1, 3 for the three points.
        let out = project(&geo, &persp([0.0, 0.0, 2.0], 90.0));
        let pts = &out.strokes[0].pts;
        assert!((pts[0][0] - 0.5).abs() <= TOL, "Z=2 -> {:?}", pts[0]);
        assert!((pts[1][0] - 1.0).abs() <= TOL, "Z=1 -> {:?}", pts[1]);
        assert!((pts[2][0] - 1.0 / 3.0).abs() <= TOL, "Z=3 -> {:?}", pts[2]);
    }

    #[test]
    fn project_basis_is_right_handed_from_plus_x() {
        // Looking from +x toward the origin the world +z is to the left
        // (right = cross(f, up) = -z), and the target centre maps to (0, 0).
        let mut b = GeoBuilder::new();
        b.stroke(
            vec![[0.0, 0.0, 1.0], [0.0, 2.0, 0.0], [0.0, 0.0, 0.0]],
            1.0,
            0,
        );
        let geo = b.build();
        let cam = Camera {
            eye: [5.0, 0.0, 0.0],
            target: [0.0, 0.0, 0.0],
            up: [0.0, 1.0, 0.0],
            fov_deg: 45.0,
            half_height: 1.0,
            ortho: true,
        };
        let out = project(&geo, &cam);
        let pts = &out.strokes[0].pts;
        assert!(close(pts[0], [-1.0, 0.0, 0.0]), "got {:?}", pts[0]);
        assert!(close(pts[1], [0.0, 2.0, 0.0]), "got {:?}", pts[1]);
        assert!(close(pts[2], [0.0, 0.0, 0.0]), "got {:?}", pts[2]);
    }

    #[test]
    fn project_output_z_is_always_zero() {
        // Mixed depths, both modes: every surviving point has z == 0.
        let mut b = GeoBuilder::new();
        b.stroke(
            vec![
                [-1.0, -1.0, -3.0],
                [0.0, 0.5, 0.0],
                [1.0, -0.5, 2.0],
                [0.25, 0.75, 1.5],
            ],
            1.0,
            0,
        );
        let geo = b.build();
        for cam in [
            Camera::ortho_default(),
            persp([0.0, 0.0, 4.0], 60.0),
            persp([3.0, -2.0, 4.0], 90.0),
        ] {
            let out = project(&geo, &cam);
            for s in &out.strokes {
                for p in &s.pts {
                    assert_eq!(p[2], 0.0, "cam {cam:?} left z = {}", p[2]);
                    assert!(p[0].is_finite() && p[1].is_finite());
                }
            }
        }
    }

    #[test]
    fn project_drops_points_behind_the_camera_without_panicking() {
        // A stroke entirely behind the eye disappears; a straddling stroke
        // keeps the points in front, in order. No panic either way.
        let mut b = GeoBuilder::new();
        b.stroke(vec![[0.0, 0.0, 9.0], [1.0, 0.0, 20.0]], 1.0, 0); // all behind
        b.stroke(
            vec![[0.0, 0.0, 10.0], [1.0, 1.0, 0.0], [2.0, 0.0, -9.0]],
            3.0,
            4,
        );
        b.stroke(vec![[0.0, 0.0, 5.0]], 2.0, 1); // exactly at the eye: Z = 0
        let geo = b.build();
        let cam = Camera {
            eye: [0.0, 0.0, 5.0],
            ..Camera::ortho_default()
        };
        let out = project(&geo, &cam);

        assert_eq!(out.strokes.len(), 1, "only the straddling stroke survives");
        assert_eq!(
            out.strokes[0].pts.len(),
            2,
            "front points kept, behind dropped"
        );
        assert!(close(out.strokes[0].pts[0], [1.0, 1.0, 0.0]));
        assert!(close(out.strokes[0].pts[1], [2.0, 0.0, 0.0]));
        assert_eq!(out.strokes[0].id, StrokeId(1));
    }

    #[test]
    fn project_all_strokes_dropped_yields_empty_geo_without_panic() {
        let mut b = GeoBuilder::new();
        b.stroke(vec![[0.0, 0.0, 30.0], [1.0, 2.0, 40.0]], 1.0, 0);
        let geo = b.build();
        let out = project(&geo, &Camera::ortho_default());
        assert!(out.is_empty());
        assert_eq!(out.version, geo.version + 1);
    }

    #[test]
    fn project_preserves_metadata_and_bumps_version() {
        let mut b = GeoBuilder::new();
        let a = b.stroke(vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]], 0.25, 3);
        let c = b.stroke_closed(
            vec![
                [-0.5, -0.5, 0.0],
                [0.5, -0.5, 0.0],
                [0.5, 0.5, 0.0],
                [-0.5, 0.5, 0.0],
            ],
            2.5,
            7,
        );
        let geo = b.build();
        let out = project(&geo, &Camera::ortho_default());

        assert_eq!(out.version, geo.version + 1, "version bumps once");
        assert_eq!(geo.strokes.len(), 2, "input geometry is untouched");
        assert_eq!(out.strokes.len(), 2);
        let want = [(a, 0.25_f32, 3_u16, false, 2), (c, 2.5_f32, 7_u16, true, 4)];
        for (i, (id, weight, group, closed, n)) in want.iter().enumerate() {
            let s = &out.strokes[i];
            assert_eq!(s.id, *id);
            assert_eq!(s.weight, *weight);
            assert_eq!(s.group, *group);
            assert_eq!(s.closed, *closed);
            assert_eq!(s.pts.len(), *n);
        }
    }

    #[test]
    fn project_empty_geo_is_safe() {
        let geo = Geo::new();
        let out = project(&geo, &Camera::ortho_default());
        assert!(out.is_empty());
        assert_eq!(out.version, geo.version + 1);
    }

    #[test]
    fn project_degenerate_cameras_yield_empty_geo_not_panic() {
        let geo = cube();
        let mut eye_eq_target = Camera::ortho_default();
        eye_eq_target.target = eye_eq_target.eye;
        let mut up_parallel = Camera::ortho_default();
        up_parallel.up = [0.0, 0.0, 1.0]; // collinear with f = (0, 0, -1)
        let zero_half_height = Camera {
            half_height: 0.0,
            ..Camera::ortho_default()
        };
        let zero_fov = persp([0.0, 0.0, 2.0], 0.0);
        let nan_eye = Camera {
            eye: [f64::NAN, 0.0, 5.0],
            ..Camera::ortho_default()
        };

        for cam in [
            eye_eq_target,
            up_parallel,
            zero_half_height,
            zero_fov,
            nan_eye,
        ] {
            let out = project(&geo, &cam);
            assert!(out.is_empty(), "degenerate camera {cam:?} produced points");
            assert_eq!(out.version, geo.version + 1);
        }
    }
}
