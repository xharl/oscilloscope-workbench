//! Parametric generators.
//!
//! Three pure, deterministic math-curve generators, each returning a single
//! one-stroke `Geo` in user units (`weight = 1`, `group = 0`, `z = 0`).
//! Points are always finite: non-finite parameters are sanitised and the
//! superformula radius is clamped (see [`superformula`]).
//!
//! # Text spec ([`from_spec`])
//!
//! The graph node `import-parametric` and `owb convert` share one deterministic
//! text encoding for a curve, because the graph carries it on `Node::text` where the
//! other importers carry a path:
//!
//! ```text
//! spec      := generator ( ws key "=" value )*
//! generator := "lissajous" | "harmonograph" | "superformula"   (case-insensitive)
//! ```
//!
//! Tokens are separated by ASCII whitespace (so a trailing newline is fine), pairs are
//! order-independent, and an absent key takes its documented default:
//!
//! | generator | keys | defaults |
//! |---|---|---|
//! | `lissajous` | `a`, `b`, `phase` (radians), `n` | `a=1`, `b=2`, `phase=0`, `n=512` |
//! | `harmonograph` | `f1`, `f2`, `f3`, `f4`, `damping`, `n` | `f1=1`, `f2=2`, `f3=3`, `f4=4`, `damping=0.002`, `n=2048` |
//! | `superformula` | `m`, `n1`, `n2`, `n3`, `n` | `m=5`, `n1=1`, `n2=7`, `n3=7`, `n=1024` |
//!
//! `n` is a whole number in `1..=65536` (`[`MAX_SPEC_SAMPLES`]`); the generators raise
//! `n < 3` to 3 themselves. An unknown generator, an unknown or duplicate key, a
//! non-numeric token and a non-finite value are all `Err(ImportError)` — never a guess
//! and never a panic. `#` comments are not part of the grammar: a spec is one line.
use owb_core::geo::{Geo, GeoBuilder};

use std::f64::consts::{PI, TAU};

use crate::{ImportError, ImportResult};

/// Sample count when a `lissajous` spec omits `n`.
pub const DEFAULT_LISSAJOUS_N: u32 = 512;

/// Sample count when a `harmonograph` spec omits `n`.
pub const DEFAULT_HARMONOGRAPH_N: u32 = 2048;

/// Sample count when a `superformula` spec omits `n`.
pub const DEFAULT_SUPERFORMULA_N: u32 = 1024;

/// Largest `n` a spec may ask for: 65 536 points is ~1.5 MB of `[f64; 3]`, and a text
/// file must not be able to ask for an unbounded allocation.
pub const MAX_SPEC_SAMPLES: u32 = 65_536;

/// Time span of the harmonograph, in radians of the first pendulum
/// (20 full turns).
const HARMONOGRAPH_SPAN: f64 = 20.0 * TAU;

/// Upper bound on a superformula radius; keeps divergent parameter sets finite.
const SUPERFORMULA_R_MAX: f64 = 1.0e6;

/// Sample count, clamped to at least 3 so a curve is never degenerate to a
/// point or a single segment.
fn sample_count(n: u32) -> u32 {
    n.max(3)
}

/// Replace a non-finite parameter with a harmless default (deterministic).
fn finite_or(v: f64, fallback: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

/// True when `v` is (numerically) an integer, i.e. the curve closes after one
/// traversal of `t = 0..2π`.
fn is_integral(v: f64) -> bool {
    v.is_finite() && (v - v.round()).abs() < 1e-9
}

/// One stroke, weight 1, group 0.
fn single_stroke(pts: Vec<[f64; 3]>, closed: bool) -> Geo {
    let mut b = GeoBuilder::new();
    if closed {
        b.stroke_closed(pts, 1.0, 0);
    } else {
        b.stroke(pts, 1.0, 0);
    }
    b.build()
}

/// Lissajous curve x = sin(a t + phase), y = sin(b t), n samples.
///
/// `t` runs over `0 .. 2π` in `n` equal steps `t_i = 2π·i/n` (the point at
/// `t = 2π` is not duplicated; the closing segment is implied by `closed`).
/// The curve closes exactly when both `a` and `b` are integers.
/// `n < 3` is raised to 3. Non-finite parameters are treated as 0.
pub fn lissajous(a: f64, b: f64, phase_rad: f64, n: u32) -> Geo {
    let n = sample_count(n);
    let a = finite_or(a, 0.0);
    let b = finite_or(b, 0.0);
    let phase = finite_or(phase_rad, 0.0);

    let mut pts = Vec::with_capacity(n as usize);
    for i in 0..n {
        let t = TAU * f64::from(i) / f64::from(n);
        pts.push([(a * t + phase).sin(), (b * t).sin(), 0.0]);
    }

    single_stroke(pts, is_integral(a) && is_integral(b))
}

/// Harmonograph (two damped pendulums per axis, 4 frequencies + damping), n samples.
///
/// Exact formula, with `d = damping.max(0.0)` (clamped to be non-negative) and
/// `t` sampled over `0 .. 20·2π` in `n` equal steps:
///
/// ```text
/// x(t) = e^(-d t) · ( sin(f1·t + π/2) + sin(f2·t) )
/// y(t) = e^(-d t) · ( sin(f3·t)         + sin(f4·t + π/2) )
/// z(t) = 0
/// ```
///
/// Each pendulum has unit amplitude, so `|x| ≤ 2` and `|y| ≤ 2`; only the
/// common envelope `e^(-d t)` changes with time. The stroke is open: the
/// spiral decays toward the origin and never closes. Non-finite frequencies
/// are treated as 0, `n < 3` is raised to 3.
pub fn harmonograph(f1: f64, f2: f64, f3: f64, f4: f64, damping: f64, n: u32) -> Geo {
    let n = sample_count(n);
    let f1 = finite_or(f1, 0.0);
    let f2 = finite_or(f2, 0.0);
    let f3 = finite_or(f3, 0.0);
    let f4 = finite_or(f4, 0.0);
    let d = finite_or(damping, 0.0).max(0.0);

    let mut pts = Vec::with_capacity(n as usize);
    for i in 0..n {
        let t = HARMONOGRAPH_SPAN * f64::from(i) / f64::from(n - 1);
        let env = (-d * t).exp();
        let x = env * ((f1 * t + PI / 2.0).sin() + (f2 * t).sin());
        let y = env * ((f3 * t).sin() + (f4 * t + PI / 2.0).sin());
        pts.push([x, y, 0.0]);
    }

    single_stroke(pts, false)
}

/// Superformula (Gielis), n samples.
///
/// Gielis superformula with `a = b = 1`:
///
/// ```text
/// r(θ) = ( |cos(m·θ/4)|^n2 + |sin(m·θ/4)|^n3 )^(-1/n1)
/// x = r(θ)·cos θ ,  y = r(θ)·sin θ ,  z = 0
/// ```
///
/// `θ` runs over `0 .. 2π` in `n` equal steps; the stroke is always closed.
/// `n < 3` is raised to 3.
///
/// Degenerate inputs are sanitised rather than panicking: `|n1| < 1e-12`
/// (which would make the exponent infinite) falls back to `n1 = 1`, and the
/// radius is clamped into `[0, 1e6]` with non-finite values mapped to 0, so
/// every emitted point is finite. Non-finite `m`, `n2`, `n3` are treated as 0.
pub fn superformula(m: f64, n1: f64, n2: f64, n3: f64, n: u32) -> Geo {
    let n = sample_count(n);
    let m = finite_or(m, 0.0);
    let n2 = finite_or(n2, 0.0);
    let n3 = finite_or(n3, 0.0);
    let n1 = {
        let v = finite_or(n1, 1.0);
        if v.abs() < 1e-12 {
            1.0
        } else {
            v
        }
    };
    let inv_n1 = 1.0 / n1;

    let mut pts = Vec::with_capacity(n as usize);
    for i in 0..n {
        let theta = TAU * f64::from(i) / f64::from(n);
        let q = m * theta / 4.0;
        let base = q.cos().abs().powf(n2) + q.sin().abs().powf(n3);
        let r = base.powf(-inv_n1);
        let r = if r.is_finite() {
            r.clamp(0.0, SUPERFORMULA_R_MAX)
        } else {
            0.0
        };
        pts.push([r * theta.cos(), r * theta.sin(), 0.0]);
    }

    single_stroke(pts, true)
}

// ----------------------------------------------------------------- text spec

/// Keys a generator accepts, in documentation order.
fn spec_keys(generator: &str) -> Option<&'static [&'static str]> {
    match generator {
        "lissajous" => Some(&["a", "b", "phase", "n"]),
        "harmonograph" => Some(&["f1", "f2", "f3", "f4", "damping", "n"]),
        "superformula" => Some(&["m", "n1", "n2", "n3", "n"]),
        _ => None,
    }
}

/// Evaluate a curve spec: `<generator> key=value ...` (grammar in the module docs).
///
/// This is the one parser behind the `import-parametric` graph node (spec on
/// `Node::text`) and `owb convert`'s `.param` files (spec is the file's line), so the
/// two cannot drift. Total: every bad spec — an unknown generator, an unknown or
/// duplicate key, a bare token, a non-numeric or non-finite value, an `n` outside
/// `1..=MAX_SPEC_SAMPLES` — is an `Err(ImportError)` with a message naming the culprit,
/// and a good spec is exactly the documented generator call.
pub fn from_spec(spec: &str) -> ImportResult {
    let mut words = spec.split_ascii_whitespace();
    let Some(raw_name) = words.next() else {
        return Err(ImportError(
            "empty spec: expected `lissajous`, `harmonograph` or `superformula` followed by \
             key=value pairs"
                .to_string(),
        ));
    };
    let name = raw_name.to_ascii_lowercase();
    let Some(keys) = spec_keys(&name) else {
        return Err(ImportError(format!(
            "unknown generator {raw_name:?}: expected lissajous, harmonograph or superformula"
        )));
    };

    let mut given: Vec<(&'static str, f64)> = Vec::new();
    for word in words {
        let Some((key, value)) = word.split_once('=') else {
            return Err(ImportError(format!(
                "{word:?} is not a key=value pair (expected {})",
                keys.join(", ")
            )));
        };
        let lowered = key.to_ascii_lowercase();
        let Some(&known) = keys.iter().find(|k| **k == lowered) else {
            return Err(ImportError(format!(
                "unknown key {key:?} for {name}: expected {}",
                keys.join(", ")
            )));
        };
        if given.iter().any(|(seen, _)| *seen == known) {
            return Err(ImportError(format!("duplicate key {key:?} for {name}")));
        }
        let parsed: f64 = value
            .parse()
            .map_err(|_| ImportError(format!("key {key:?} needs a number, got {value:?}")))?;
        if !parsed.is_finite() {
            return Err(ImportError(format!(
                "key {key:?} must be finite, got {value:?}"
            )));
        }
        given.push((known, parsed));
    }

    let get = |key: &str, default: f64| {
        given
            .iter()
            .find(|(k, _)| *k == key)
            .map_or(default, |(_, v)| *v)
    };
    let samples = |default: u32| -> Result<u32, ImportError> {
        let raw = get("n", f64::from(default));
        let max = f64::from(MAX_SPEC_SAMPLES);
        if raw.fract() != 0.0 || raw < 1.0 || raw > max {
            return Err(ImportError(format!(
                "n must be a whole number in 1..={MAX_SPEC_SAMPLES}, got {raw}"
            )));
        }
        Ok(raw as u32)
    };

    Ok(match name.as_str() {
        "lissajous" => lissajous(
            get("a", 1.0),
            get("b", 2.0),
            get("phase", 0.0),
            samples(DEFAULT_LISSAJOUS_N)?,
        ),
        "harmonograph" => harmonograph(
            get("f1", 1.0),
            get("f2", 2.0),
            get("f3", 3.0),
            get("f4", 4.0),
            get("damping", 0.002),
            samples(DEFAULT_HARMONOGRAPH_N)?,
        ),
        _ => superformula(
            get("m", 5.0),
            get("n1", 1.0),
            get("n2", 7.0),
            get("n3", 7.0),
            samples(DEFAULT_SUPERFORMULA_N)?,
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_finite(geo: &Geo) {
        for (si, s) in geo.strokes.iter().enumerate() {
            for (pi, p) in s.pts.iter().enumerate() {
                for (k, v) in p.iter().enumerate() {
                    assert!(
                        v.is_finite(),
                        "stroke {si} point {pi} component {k} is not finite: {v}"
                    );
                }
            }
        }
    }

    fn assert_single_stroke(geo: &Geo, expected_pts: usize) {
        assert_eq!(geo.strokes.len(), 1, "expected exactly one stroke");
        let s = &geo.strokes[0];
        assert_eq!(s.pts.len(), expected_pts, "point count");
        assert_eq!(s.weight, 1.0, "weight");
        assert_eq!(s.group, 0, "group");
        for p in &s.pts {
            assert_eq!(p[2], 0.0, "2D geometry must have z = 0");
        }
        assert_finite(geo);
    }

    fn bbox_or_nan(geo: &Geo) -> ([f64; 3], [f64; 3]) {
        // `unwrap_or` is total: NaN bounds make the range assertions fail loudly.
        geo.bbox().unwrap_or(([f64::NAN; 3], [f64::NAN; 3]))
    }

    /// Max |point| over the given index range (radius from the origin).
    fn peak_radius(pts: &[[f64; 3]], range: std::ops::Range<usize>) -> f64 {
        pts[range]
            .iter()
            .map(|p| (p[0] * p[0] + p[1] * p[1]).sqrt())
            .fold(0.0_f64, f64::max)
    }

    #[test]
    fn parametric_lissajous_quarter_phase_is_unit_circle_and_closed() {
        let g = lissajous(1.0, 1.0, PI / 2.0, 360);
        assert_single_stroke(&g, 360);
        assert!(g.strokes[0].closed, "unit circle must be closed");

        let s = &g.strokes[0];
        for (i, p) in s.pts.iter().enumerate() {
            let r = (p[0] * p[0] + p[1] * p[1]).sqrt();
            assert!(
                (r - 1.0).abs() < 1e-6,
                "point {i} radius {r} deviates from 1 by more than 1e-6"
            );
        }
        // x = sin(t + π/2) = cos t, y = sin t: sanity-check the phase convention.
        assert!((s.pts[0][0] - 1.0).abs() < 1e-12);
        assert!(s.pts[0][1].abs() < 1e-12);
    }

    #[test]
    fn parametric_lissajous_2_3_is_closed_and_fills_unit_box() {
        let g = lissajous(2.0, 3.0, 0.0, 600);
        assert_single_stroke(&g, 600);
        assert!(g.strokes[0].closed, "integer a, b must be closed");

        let (lo, hi) = bbox_or_nan(&g);
        assert!((lo[0] + 1.0).abs() < 1e-3, "min x = {}", lo[0]);
        assert!((hi[0] - 1.0).abs() < 1e-3, "max x = {}", hi[0]);
        assert!((lo[1] + 1.0).abs() < 1e-3, "min y = {}", lo[1]);
        assert!((hi[1] - 1.0).abs() < 1e-3, "max y = {}", hi[1]);
        assert_eq!(lo[2], 0.0);
        assert_eq!(hi[2], 0.0);
    }

    #[test]
    fn parametric_lissajous_low_n_clamps_to_three_and_non_integral_is_open() {
        for n in 0..3 {
            let g = lissajous(1.0, 1.0, 0.0, n);
            assert_single_stroke(&g, 3);
        }
        let g = lissajous(1.5, 2.0, 0.0, 64);
        assert!(!g.strokes[0].closed, "non-integer ratio must stay open");
        assert_single_stroke(&g, 64);
    }

    #[test]
    fn parametric_lissajous_sanitises_non_finite_params() {
        let g = lissajous(f64::NAN, f64::INFINITY, f64::NAN, 32);
        assert_single_stroke(&g, 32);
        assert_finite(&g);
    }

    #[test]
    fn parametric_harmonograph_decays() {
        let pts_len = 1000u32;
        let g = harmonograph(1.0, 2.0, 3.0, 4.0, 0.05, pts_len);
        assert_single_stroke(&g, pts_len as usize);
        assert!(!g.strokes[0].closed, "harmonograph spiral is open");

        let pts = &g.strokes[0].pts;
        let window = pts.len() / 10;
        let early = peak_radius(pts, 0..window);
        let late = peak_radius(pts, pts.len() - window..pts.len());
        assert!(early > 0.5, "early amplitude too small: {early}");
        assert!(
            late < early * 0.5,
            "expected decay: early {early}, late {late}"
        );
    }

    #[test]
    fn parametric_harmonograph_zero_damping_does_not_decay() {
        let g = harmonograph(1.0, 2.0, 3.0, 4.0, 0.0, 2000);
        let pts = &g.strokes[0].pts;
        let window = pts.len() / 10;
        let early = peak_radius(pts, 0..window);
        let late = peak_radius(pts, pts.len() - window..pts.len());
        assert!(
            late > 0.9 * early,
            "undamped curve should keep its amplitude: early {early}, late {late}"
        );
    }

    #[test]
    fn parametric_harmonograph_low_n_and_bad_damping_are_safe() {
        for n in 0..3 {
            let g = harmonograph(1.0, 2.0, 3.0, 4.0, 0.1, n);
            assert_single_stroke(&g, 3);
        }
        // NaN damping is clamped to 0, negative damping is clamped to 0.
        let g = harmonograph(f64::NAN, 2.0, 3.0, 4.0, f64::NAN, 64);
        assert_single_stroke(&g, 64);
        let g = harmonograph(1.0, 2.0, 3.0, 4.0, -5.0, 64);
        assert_single_stroke(&g, 64);
        assert_finite(&g);
    }

    #[test]
    fn parametric_superformula_is_finite_and_closed() {
        let g = superformula(5.0, 0.3, 0.3, 0.3, 720);
        assert_single_stroke(&g, 720);
        assert!(g.strokes[0].closed, "superformula must be closed");

        // The n1 = n2 = n3 = 0.3, m = 5 star lies inside a modest radius.
        let (lo, hi) = bbox_or_nan(&g);
        assert!(hi[0] > 0.5 && lo[0] < -0.5, "x range {lo:?}..{hi:?}");
        assert!(hi[1] > 0.5 && lo[1] < -0.5, "y range {lo:?}..{hi:?}");
    }

    #[test]
    fn parametric_superformula_degenerate_inputs_stay_finite() {
        let cases = [
            (0.0, 0.0, 0.0, 0.0),
            (f64::NAN, 1.0, 1.0, 1.0),
            (5.0, f64::NAN, 1.0, 1.0),
            (5.0, 1.0, f64::INFINITY, 1.0),
            (5.0, -0.5, 40.0, 40.0),
            (7.0, 5.0, 1.0, 1.0),
        ];
        for (m, n1, n2, n3) in cases {
            let g = superformula(m, n1, n2, n3, 120);
            assert_single_stroke(&g, 120);
            assert!(g.strokes[0].closed);
            let (lo, hi) = bbox_or_nan(&g);
            for k in 0..2 {
                assert!(
                    (hi[k] - lo[k]).is_finite() && hi[k] - lo[k] <= 2.0 * SUPERFORMULA_R_MAX,
                    "bbox for ({m}, {n1}, {n2}, {n3}) exploded"
                );
            }
        }
    }

    #[test]
    fn parametric_superformula_low_n_clamps_to_three() {
        let g = superformula(4.0, 1.0, 1.0, 1.0, 0);
        assert_single_stroke(&g, 3);
    }

    #[test]
    fn parametric_generators_are_deterministic() {
        assert_eq!(lissajous(2.0, 3.0, 0.4, 200), lissajous(2.0, 3.0, 0.4, 200));
        assert_eq!(
            harmonograph(1.0, 2.0, 3.0, 4.0, 0.02, 200),
            harmonograph(1.0, 2.0, 3.0, 4.0, 0.02, 200)
        );
        assert_eq!(
            superformula(5.0, 0.3, 0.3, 0.3, 200),
            superformula(5.0, 0.3, 0.3, 0.3, 200)
        );
    }
}
