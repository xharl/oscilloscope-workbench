//! Stateless + stateful sample-domain effects.
//!
//! Effects work on the interleaved `Frame` buffers (`[x0, y0, x1, y1, ...]`).
//! `gain` and `limit` edit in place; `sum` allocates the superposition; `Rotate`
//! carries the spin angle across frames. None of them clamp on their own — that
//! is what [`limit`] is for, so a chain can decide where the ceiling goes.
//!
//! Robustness: every entry point tolerates `n == 0` and a buffer shorter than
//! `2 * n` (it is truncated, never indexed out of bounds), so a malformed frame
//! degrades instead of panicking.
use owb_core::frame::Frame;

/// Samples actually addressable in `frame`: `n`, capped by the real buffer
/// length (`xy.len() / 2`, so an odd-length buffer loses its dangling value).
#[inline]
fn samples(frame: &Frame) -> usize {
    (frame.n as usize).min(frame.xy.len() / 2)
}

/// Multiply X by `gx` and Y by `gy`, in place.
///
/// The two channels are scaled independently (a scope axis trim as much as a
/// volume). Metadata (`index`, `n`, `generation`, `z`) is untouched.
pub fn gain(frame: &mut Frame, gx: f64, gy: f64) {
    let gx = gx as f32;
    let gy = gy as f32;
    let n = samples(frame);
    for s in frame.xy[..2 * n].chunks_exact_mut(2) {
        s[0] *= gx;
        s[1] *= gy;
    }
}

/// Element-wise sum of frames (superposition), returning a new frame.
///
/// The inputs are supposed to share a length; when they do not, the result is
/// truncated to the **shortest** input rather than padded, so the output never
/// contains samples that fewer than all inputs supplied. The result takes its
/// `index` and `generation` from the first input. `z` is summed too, but only
/// when every input carries a `z` of at least that length (otherwise `None`).
///
/// An empty input yields an empty frame (`n = 0`); this never panics.
pub fn sum(frames: &[&Frame]) -> Frame {
    let first = match frames.first() {
        Some(f) => *f,
        None => return Frame::new(0, 0),
    };
    let n = frames.iter().map(|f| f.n).min().unwrap_or(0) as usize;

    let mut out = Frame::new(first.index, n as u32);
    out.generation = first.generation;
    for f in frames {
        let take = samples(f).min(n);
        for (dst, src) in out.xy[..2 * take].iter_mut().zip(&f.xy[..2 * take]) {
            *dst += *src;
        }
    }

    let all_have_z = frames
        .iter()
        .all(|f| f.z.as_ref().is_some_and(|z| z.len() >= n));
    if n > 0 && all_have_z {
        let mut z = vec![0.0f32; n];
        for f in frames {
            if let Some(zf) = &f.z {
                for (dst, src) in z.iter_mut().zip(&zf[..n]) {
                    *dst += *src;
                }
            }
        }
        out.z = Some(z);
    }
    out
}

/// Hard limiter (soft-knee optional): clamp both channels to +-`level`.
///
/// `level` is used as a magnitude, so a negative value limits to `+-|level|`
/// (the alternative — `f32::clamp` with `min > max` — would panic). A
/// non-finite `level` makes the call a no-op instead of filling the frame with
/// `NaN`. Inputs already inside the window pass through bit-identical.
pub fn limit(frame: &mut Frame, level: f64) {
    if !level.is_finite() {
        return;
    }
    let hi = level.abs() as f32;
    let n = samples(frame);
    for s in frame.xy[..2 * n].chunks_exact_mut(2) {
        s[0] = s[0].clamp(-hi, hi);
        s[1] = s[1].clamp(-hi, hi);
    }
}

/// Audio-rate rotation: each successive sample is rotated by its own angle, so a
/// static shape spins at `degrees_per_frame` per frame (stateful across frames).
///
/// Sample `i` of the next frame is rotated by
/// `phase + i * (degrees_per_frame / n)`, where `phase` is the base angle that
/// carries across frames and starts at 0 — so a freshly built `Rotate` is the
/// identity on its first frame and every frame after that adds one
/// `degrees_per_frame` step (a phase accumulator, like an LFO starting at 0).
/// The per-sample step is what makes a shape move between frames at all: with
/// `n = 1600` samples and `360 deg/frame` every sample advances one sample's
/// worth of angle, so a circle comes out as the same circle traced twice per
/// frame, while `90 deg/frame` turns sample 0 a quarter turn per frame.
///
/// The base angle is kept in `[0, 360)`, so a whole number of revolutions is
/// exact (no drift, and `360 deg/frame` on a circle is bit-stable). `n == 0`
/// degrades to a constant rotation by the base angle; a non-finite spin leaves
/// the phase alone.
pub struct Rotate {
    /// Spin in degrees per frame.
    degrees_per_frame: f64,
    /// Samples per frame, from which the per-sample step `d / n` is derived.
    samples_per_frame: u32,
    /// Base angle at the start of the next frame, in `[0, 360)` degrees.
    phase_deg: f64,
}

impl Rotate {
    pub fn new(degrees_per_frame: f64, n: u32) -> Self {
        Self {
            degrees_per_frame,
            samples_per_frame: n,
            phase_deg: 0.0,
        }
    }

    pub fn process(&mut self, frame: &mut Frame) {
        // A frame's worth of rotation spread evenly over its samples.
        let step = if self.samples_per_frame == 0 || !self.degrees_per_frame.is_finite() {
            0.0
        } else {
            self.degrees_per_frame.to_radians() / self.samples_per_frame as f64
        };
        let base = self.phase_deg.to_radians();
        let n = samples(frame);
        for (i, s) in frame.xy[..2 * n].chunks_exact_mut(2).enumerate() {
            let (sin, cos) = (base + i as f64 * step).sin_cos();
            let (x, y) = (s[0] as f64, s[1] as f64);
            s[0] = (x * cos - y * sin) as f32;
            s[1] = (x * sin + y * cos) as f32;
        }
        if self.degrees_per_frame.is_finite() {
            self.phase_deg = (self.phase_deg + self.degrees_per_frame).rem_euclid(360.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    const TOL: f32 = 1.0e-5;

    fn frame(index: u64, n: u32, xy: &[f32]) -> Frame {
        Frame::from_xy(index, n, xy.to_vec())
    }

    /// `n` points on the unit circle, sampled uniformly (a closed loop).
    fn circle(n: u32) -> Frame {
        let mut xy = Vec::with_capacity(2 * n as usize);
        for i in 0..n as usize {
            let a = 2.0 * PI * i as f64 / n as f64;
            xy.push(a.cos() as f32);
            xy.push(a.sin() as f32);
        }
        Frame::from_xy(0, n, xy)
    }

    fn assert_close(actual: f32, expected: f32, what: &str) {
        assert!(
            (actual - expected).abs() <= TOL,
            "{what}: got {actual}, want {expected}"
        );
    }

    #[test]
    fn effects_gain_x2_doubles_a_frame() {
        let mut f = frame(7, 4, &[0.1, -0.25, 0.5, -0.75, -1.0, 1.0, 0.0, -0.0]);
        let before = f.clone();
        gain(&mut f, 2.0, 2.0);
        for i in 0..4 {
            assert_eq!(f.x(i), before.x(i) * 2.0, "x {i} not doubled");
            assert_eq!(f.y(i), before.y(i) * 2.0, "y {i} not doubled");
        }
        // Metadata survives an in-place op.
        assert_eq!(f.index, 7);
        assert_eq!(f.n, 4);
        assert_eq!(f.generation, before.generation);
    }

    #[test]
    fn effects_gain_is_per_channel() {
        let mut f = frame(0, 2, &[0.5, 0.5, -0.25, 2.0]);
        gain(&mut f, 0.5, -3.0);
        assert_eq!(f.x(0), 0.25);
        assert_eq!(f.y(0), -1.5);
        assert_eq!(f.x(1), -0.125);
        assert_eq!(f.y(1), -6.0);
    }

    #[test]
    fn effects_gain_unity_is_identity() {
        let mut f = frame(0, 3, &[0.1, 0.2, -0.3, 0.4, 0.5, -0.6]);
        let before = f.clone();
        gain(&mut f, 1.0, 1.0);
        assert_eq!(f.xy, before.xy);
    }

    #[test]
    fn effects_limit_clamps_both_channels_to_level() {
        let mut f = frame(0, 4, &[2.0, -3.0, 0.5, -0.5, 1.0, -1.0, 0.0, 0.0]);
        limit(&mut f, 1.0);
        assert_eq!(f.xy, vec![1.0, -1.0, 0.5, -0.5, 1.0, -1.0, 0.0, 0.0]);
    }

    #[test]
    fn effects_limit_respects_arbitrary_and_negative_levels() {
        let mut f = frame(0, 2, &[5.0, -5.0, 0.25, -0.25]);
        limit(&mut f, 0.5);
        assert_eq!(f.xy, vec![0.5, -0.5, 0.25, -0.25]);

        // A negative level is a magnitude, not an inversion, and must not panic.
        let mut g = frame(0, 2, &[5.0, -5.0, 0.25, -0.25]);
        limit(&mut g, -0.5);
        assert_eq!(g.xy, vec![0.5, -0.5, 0.25, -0.25]);

        // A non-finite level leaves the frame alone rather than NaN-ing it.
        let mut h = frame(0, 2, &[2.0, -2.0, 1.0, -1.0]);
        limit(&mut h, f64::NAN);
        assert_eq!(h.xy, vec![2.0, -2.0, 1.0, -1.0]);
        limit(&mut h, f64::INFINITY);
        assert_eq!(h.xy, vec![2.0, -2.0, 1.0, -1.0]);
    }

    #[test]
    fn effects_sum_of_two_identical_frames_is_double() {
        let a = frame(3, 4, &[0.1, -0.2, 0.3, -0.4, 0.5, -0.6, 0.7, -0.8]);
        let b = a.clone();
        let s = sum(&[&a, &b]);
        assert_eq!(s.n, 4);
        assert_eq!(s.index, 3);
        for i in 0..4 {
            assert_close(s.x(i), a.x(i) * 2.0, "summed x");
            assert_close(s.y(i), a.y(i) * 2.0, "summed y");
        }
    }

    #[test]
    fn effects_sum_is_elementwise_over_three_frames() {
        let a = frame(0, 2, &[1.0, 2.0, 3.0, 4.0]);
        let b = frame(1, 2, &[10.0, 20.0, 30.0, 40.0]);
        let c = frame(2, 2, &[-1.0, -2.0, -3.0, -4.0]);
        let s = sum(&[&a, &b, &c]);
        assert_eq!(s.xy, vec![10.0, 20.0, 30.0, 40.0]);
        // A single input is a copy.
        let one = sum(&[&a]);
        assert_eq!(one.xy, a.xy);
    }

    #[test]
    fn effects_sum_of_empty_input_is_an_empty_frame() {
        let s = sum(&[]);
        assert_eq!(s.n, 0);
        assert!(s.xy.is_empty());
        // Also no panic on an empty frame in the list.
        let empty = Frame::new(0, 0);
        assert_eq!(sum(&[&empty, &empty]).n, 0);
    }

    #[test]
    fn effects_sum_truncates_to_the_shortest_frame() {
        let a = frame(0, 4, &[1.0; 8]);
        let b = frame(0, 2, &[1.0; 4]);
        let s = sum(&[&a, &b]);
        assert_eq!(s.n, 2, "shortest n wins");
        assert_eq!(s.xy, vec![2.0, 2.0, 2.0, 2.0]);
    }

    #[test]
    fn effects_rotate_360_deg_per_frame_keeps_the_same_circle() {
        let n = 1600u32;
        let src = circle(n);
        let mut rot = Rotate::new(360.0, n);
        let mut prev: Option<Frame> = None;

        for turn in 0..4 {
            // Fresh copy each frame: the effect is what advances, not the data.
            let mut f = src.clone();
            rot.process(&mut f);

            for i in 0..n as usize {
                let (x, y) = (f.x(i) as f64, f.y(i) as f64);
                // Still exactly on the unit circle ...
                let r = (x * x + y * y).sqrt();
                assert!(
                    (r - 1.0).abs() < 1.0e-5,
                    "turn {turn} sample {i} left the circle: r = {r}"
                );
                // ... and at twice the original angle: the circle is the same
                // curve, traversed twice per frame, so the shape is unchanged.
                let theta = 2.0 * PI * i as f64 / n as f64;
                let (want_x, want_y) = ((2.0 * theta).cos(), (2.0 * theta).sin());
                assert!(
                    (x - want_x).abs() < 2.0e-5 && (y - want_y).abs() < 2.0e-5,
                    "turn {turn} sample {i} at ({x}, {y}), want ({want_x}, {want_y})"
                );
            }
            // A closed, uniformly sampled loop: the seam is a normal step.
            let step = ((f.x(1) - f.x(0)).powi(2) + (f.y(1) - f.y(0)).powi(2)).sqrt() as f64;
            assert!(
                (f.seam_jump() - step).abs() < 1.0e-5,
                "turn {turn} seam {} is not a normal step {step}",
                f.seam_jump()
            );

            // 360 deg/frame is one whole revolution: the phase stays at 0, so
            // every frame must be bit-identical to the one before.
            if let Some(p) = &prev {
                assert_eq!(f.xy, p.xy, "turn {turn} differs from turn {}", turn - 1);
            }
            prev = Some(f);
        }
    }

    /// Run one frame carrying a single point at sample 0 through `rot` and
    /// return where it ended up.
    fn rotated_point(rot: &mut Rotate, n: u32, x: f32, y: f32) -> (f32, f32) {
        let mut xy = vec![0.0f32; 2 * n as usize];
        xy[0] = x;
        xy[1] = y;
        let mut f = Frame::from_xy(0, n, xy);
        rot.process(&mut f);
        (f.x(0), f.y(0))
    }

    #[test]
    fn effects_rotate_90_deg_per_frame_is_a_quarter_turn() {
        // A fresh frame per call, the way a chain feeds it: the carried phase
        // does the work, not the data. n = 4, so sample 0 sees exactly the base
        // angle (the initial phase is 0, i.e. the first frame is the identity).
        let mut rot = Rotate::new(90.0, 4);
        for frame_idx in 0..5 {
            let (x, y) = rotated_point(&mut rot, 4, 1.0, 0.0);
            let want = (frame_idx as f64 * 90.0).to_radians();
            assert_close(
                x,
                want.cos() as f32,
                "x after a whole number of quarter turns",
            );
            assert_close(
                y,
                want.sin() as f32,
                "y after a whole number of quarter turns",
            );
        }
    }

    #[test]
    fn effects_rotate_state_carries_across_frames() {
        // One sample per frame: each frame is exactly one base-angle step, and
        // because the phase is kept in [0, 360) a whole revolution lands back on
        // the start exactly (no drift).
        let mut rot = Rotate::new(90.0, 1);
        let want = [
            (1.0f32, 0.0f32), // phase 0
            (0.0, 1.0),       // 90
            (-1.0, 0.0),      // 180
            (0.0, -1.0),      // 270
            (1.0, 0.0),       // 360 -> 0
        ];
        for (frame_idx, (wx, wy)) in want.iter().enumerate() {
            let (x, y) = rotated_point(&mut rot, 1, 1.0, 0.0);
            assert_close(x, *wx, "carried x");
            assert_close(y, *wy, "carried y");
            if frame_idx == want.len() - 1 {
                // A full revolution is exact, not merely close.
                assert_eq!((x, y), (1.0f32, 0.0f32), "phase drifted over 360 deg");
            }
        }
    }

    #[test]
    fn effects_rotate_per_sample_step_is_degrees_over_n() {
        // 90 deg/frame over n = 4 samples: 22.5 deg per sample. With the frame
        // at base phase `turn`, sample i sits at `turn * 90 + i * 22.5` degrees.
        let mut rot = Rotate::new(90.0, 4);
        for turn in 0..3 {
            let mut f = frame(0, 4, &[1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0]);
            rot.process(&mut f);
            for i in 0..4 {
                let want = (90.0 * turn as f64 + 22.5 * i as f64).to_radians();
                assert_close(f.x(i), want.cos() as f32, "per-sample x");
                assert_close(f.y(i), want.sin() as f32, "per-sample y");
            }
        }
    }

    #[test]
    fn effects_rotate_zero_degrees_is_identity() {
        let mut f = frame(0, 4, &[0.25, -0.5, 0.75, -1.0, 0.0, 0.0, 1.0, 1.0]);
        let before = f.clone();
        let mut rot = Rotate::new(0.0, 4);
        for _ in 0..3 {
            rot.process(&mut f);
        }
        assert_eq!(f.xy, before.xy);
    }

    #[test]
    fn effects_rotate_degenerate_input_does_not_panic() {
        // Empty frame, and n = 0 at construction: both are no-ops, not panics.
        let mut empty = Frame::new(0, 0);
        let mut rot = Rotate::new(45.0, 4);
        rot.process(&mut empty);
        assert!(empty.xy.is_empty());

        let mut rot0 = Rotate::new(45.0, 0);
        let mut f = frame(0, 1, &[1.0, 0.0]);
        rot0.process(&mut f);
        assert_eq!(f.xy, vec![1.0, 0.0], "n = 0 must not move sample 0");
    }

    #[test]
    fn effects_in_place_ops_do_not_touch_z() {
        let mut f = frame(0, 3, &[0.9, -0.9, 0.1, 0.2, 0.3, 0.4]);
        f.z = Some(vec![0.1, 0.2, 0.3]);
        let z = f.z.clone();
        gain(&mut f, 4.0, 4.0);
        limit(&mut f, 1.0);
        Rotate::new(30.0, 3).process(&mut f);
        assert_eq!(f.z, z, "z is intensity, not a channel: leave it alone");
    }

    #[test]
    fn effects_sum_sums_z_when_every_frame_has_it() {
        let mut a = frame(0, 2, &[1.0, 1.0, 1.0, 1.0]);
        let mut b = frame(0, 2, &[2.0, 2.0, 2.0, 2.0]);
        a.z = Some(vec![0.25, 0.5]);
        b.z = Some(vec![0.75, 0.5]);
        assert_eq!(sum(&[&a, &b]).z, Some(vec![1.0, 1.0]));

        // Mixed presence: no z rather than half a channel.
        let c = frame(0, 2, &[1.0, 1.0, 1.0, 1.0]);
        assert_eq!(sum(&[&a, &c]).z, None);
    }
}
