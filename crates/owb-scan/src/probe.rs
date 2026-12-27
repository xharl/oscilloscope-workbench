//! Frame metrics / probe readouts.
use owb_core::frame::Frame;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameMetrics {
    /// Max |x|, |y| over the frame.
    pub peak: f64,
    /// sqrt(mean((x^2 + y^2) / 2)).
    pub rms: f64,
    /// Max 2D step between consecutive samples (i in 0..n-1).
    pub max_step: f64,
    /// Mean x (DC offset).
    pub mean_x: f64,
    /// Mean y (DC offset).
    pub mean_y: f64,
    /// Total path length including the closing seam N-1 -> 0.
    pub length: f64,
    /// |p[n-1] - p[0]|.
    pub seam: f64,
}

/// Measure the probe readouts of a frame.
///
/// Everything is accumulated in `f64` from the `f32` buffer:
///
/// - `peak`  = `max_i max(|x_i|, |y_i|)`
/// - `rms`   = `sqrt(mean((x^2 + y^2) / 2))`
/// - `mean_x` / `mean_y` = DC offsets
/// - `max_step` = max chord over `i in 0..n-1` (the seam is *not* a step)
/// - `length`   = sum of those chords plus the closing seam `|p[n-1] - p[0]|`
/// - `seam`     = that closing chord
///
/// `n == 0` reports all zeros. `n == 1` reports peak/rms/mean of the single
/// sample with zero steps, length and seam (the loop degenerates to a point).
/// A malformed frame whose buffer is shorter than `2 * n` is measured over the
/// samples that are actually present rather than panicking, and a non-finite
/// sample is read as `0.0` so the readouts never contain NaN.
pub fn measure(frame: &Frame) -> FrameMetrics {
    let n = (frame.n as usize).min(frame.xy.len() / 2);
    if n == 0 {
        return FrameMetrics {
            peak: 0.0,
            rms: 0.0,
            max_step: 0.0,
            mean_x: 0.0,
            mean_y: 0.0,
            length: 0.0,
            seam: 0.0,
        };
    }

    let mut sum_x = 0.0f64;
    let mut sum_y = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut peak = 0.0f64;
    let mut max_step = 0.0f64;
    let mut length = 0.0f64;

    let (mut first_x, mut first_y) = (0.0f64, 0.0f64);
    let (mut prev_x, mut prev_y) = (0.0f64, 0.0f64);

    for i in 0..n {
        let x = sane(frame.xy[2 * i]);
        let y = sane(frame.xy[2 * i + 1]);

        if i == 0 {
            first_x = x;
            first_y = y;
        } else {
            let step = dist(prev_x, prev_y, x, y);
            length += step;
            max_step = max_step.max(step);
        }
        prev_x = x;
        prev_y = y;

        sum_x += x;
        sum_y += y;
        sum_sq += x * x + y * y;
        peak = peak.max(x.abs()).max(y.abs());
    }

    let seam = dist(prev_x, prev_y, first_x, first_y);
    length += seam;

    let nf = n as f64;
    FrameMetrics {
        peak,
        rms: (sum_sq / (2.0 * nf)).sqrt(),
        max_step,
        mean_x: sum_x / nf,
        mean_y: sum_y / nf,
        length,
        seam,
    }
}

/// Euclidean distance between two `f64` points.
fn dist(ax: f64, ay: f64, bx: f64, by: f64) -> f64 {
    let dx = ax - bx;
    let dy = ay - by;
    (dx * dx + dy * dy).sqrt()
}

/// Read a buffer sample as `f64`, mapping non-finite values to `0.0` so a
/// corrupt frame cannot poison the readouts with NaN/Inf.
fn sane(v: f32) -> f64 {
    let v = v as f64;
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    /// Unit circle sampled at `n` points (a closed loop: the seam is a normal step).
    fn circle(n: usize) -> Frame {
        let mut xy = Vec::with_capacity(2 * n);
        for i in 0..n {
            let a = 2.0 * PI * i as f64 / n as f64;
            xy.push(a.cos() as f32);
            xy.push(a.sin() as f32);
        }
        Frame::from_xy(0, n as u32, xy)
    }

    /// `n` copies of the same point.
    fn constant(n: usize, x: f32, y: f32) -> Frame {
        let mut xy = Vec::with_capacity(2 * n);
        for _ in 0..n {
            xy.push(x);
            xy.push(y);
        }
        Frame::from_xy(0, n as u32, xy)
    }

    #[test]
    fn probe_unit_circle_metrics() {
        let n = 800usize;
        let m = measure(&circle(n));

        assert!((m.peak - 1.0).abs() < 1e-6, "peak {}", m.peak);
        assert!(
            (m.rms - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-6,
            "rms {}",
            m.rms
        );
        assert!(m.mean_x.abs() < 1e-6, "mean_x {}", m.mean_x);
        assert!(m.mean_y.abs() < 1e-6, "mean_y {}", m.mean_y);

        let step = 2.0 * PI / n as f64;
        assert!(
            (m.max_step - step).abs() < 1e-6,
            "max_step {} vs {step}",
            m.max_step
        );
        assert!(
            (m.length - 2.0 * PI).abs() < 1e-3,
            "length {} vs 2pi",
            m.length
        );
        assert!(
            (m.seam - m.max_step).abs() < 1e-6,
            "seam {} vs max_step {}",
            m.seam,
            m.max_step
        );
        assert!(m.length >= m.max_step, "length must contain its steps");
    }

    #[test]
    fn probe_constant_point_frame() {
        let m = measure(&constant(64, 0.5, -0.25));

        assert_eq!(m.peak, 0.5);
        let expect_rms = ((0.5f64 * 0.5 + 0.25 * 0.25) / 2.0).sqrt();
        assert!((m.rms - expect_rms).abs() < 1e-12, "rms {}", m.rms);
        assert!((m.mean_x - 0.5).abs() < 1e-12, "mean_x {}", m.mean_x);
        assert!((m.mean_y + 0.25).abs() < 1e-12, "mean_y {}", m.mean_y);
        assert_eq!(m.max_step, 0.0);
        assert_eq!(m.seam, 0.0);
        assert_eq!(m.length, 0.0);
    }

    #[test]
    fn probe_empty_frame_is_all_zeros() {
        let m = measure(&Frame::new(0, 0));
        assert_eq!(
            m,
            FrameMetrics {
                peak: 0.0,
                rms: 0.0,
                max_step: 0.0,
                mean_x: 0.0,
                mean_y: 0.0,
                length: 0.0,
                seam: 0.0,
            }
        );
    }

    #[test]
    fn probe_single_sample_frame() {
        let m = measure(&constant(1, 0.75, 0.25));
        assert!((m.peak - 0.75).abs() < 1e-12, "peak {}", m.peak);
        let expect_rms = ((0.75f64 * 0.75 + 0.25 * 0.25) / 2.0).sqrt();
        assert!((m.rms - expect_rms).abs() < 1e-12, "rms {}", m.rms);
        assert!((m.mean_x - 0.75).abs() < 1e-12, "mean_x {}", m.mean_x);
        assert!((m.mean_y - 0.25).abs() < 1e-12, "mean_y {}", m.mean_y);
        assert_eq!(m.max_step, 0.0);
        assert_eq!(m.seam, 0.0);
        assert_eq!(m.length, 0.0);
    }

    #[test]
    fn probe_length_includes_the_seam() {
        // Right triangle: (0,0) -> (1,0) -> (0,1) -> back to (0,0).
        let frame = Frame::from_xy(0, 3, vec![0.0, 0.0, 1.0, 0.0, 0.0, 1.0]);
        let m = measure(&frame);
        let leg = 2f64.sqrt();
        assert!((m.seam - 1.0).abs() < 1e-12, "seam {}", m.seam);
        assert!((m.max_step - leg).abs() < 1e-12, "max_step {}", m.max_step);
        assert!(
            (m.length - (2.0 + leg)).abs() < 1e-12,
            "length {} vs {}",
            m.length,
            2.0 + leg
        );
        assert!((m.peak - 1.0).abs() < 1e-12);
    }

    #[test]
    fn probe_max_step_excludes_the_seam() {
        // Collinear points: interior steps are 0.1, the closing seam is 0.2.
        let frame = Frame::from_xy(0, 3, vec![0.0, 0.0, 0.1, 0.0, 0.2, 0.0]);
        let m = measure(&frame);
        assert!((m.max_step - 0.1).abs() < 1e-6, "max_step {}", m.max_step);
        assert!((m.seam - 0.2).abs() < 1e-6, "seam {}", m.seam);
        assert!((m.length - 0.4).abs() < 1e-6, "length {}", m.length);
    }

    #[test]
    fn probe_truncated_buffer_measures_present_samples() {
        // `n` claims 8 samples, the buffer only holds 4: measure what is there.
        let mut frame = Frame::new(0, 8);
        frame.xy.truncate(8);
        for i in 0..4usize {
            frame.xy[2 * i] = 0.25;
            frame.xy[2 * i + 1] = -0.5;
        }
        let m = measure(&frame);
        assert!((m.mean_x - 0.25).abs() < 1e-12, "{m:?}");
        assert!((m.mean_y + 0.5).abs() < 1e-12, "{m:?}");
        assert_eq!(m.max_step, 0.0, "{m:?}");
        assert_eq!(m.seam, 0.0, "{m:?}");

        // Shorter than a single sample: all zeros, no panic.
        let mut none = Frame::new(0, 8);
        none.xy.truncate(1);
        assert_eq!(measure(&none).peak, 0.0);
    }

    #[test]
    fn probe_non_finite_samples_stay_finite() {
        let mut frame = Frame::from_xy(0, 3, vec![0.0, 0.0, f32::NAN, 0.5, 0.25, f32::INFINITY]);
        frame.xy[0] = f32::NEG_INFINITY;
        let m = measure(&frame);
        assert!(m.peak.is_finite(), "{m:?}");
        assert!(m.rms.is_finite(), "{m:?}");
        assert!(m.max_step.is_finite(), "{m:?}");
        assert!(m.mean_x.is_finite(), "{m:?}");
        assert!(m.mean_y.is_finite(), "{m:?}");
        assert!(m.length.is_finite(), "{m:?}");
        assert!(m.seam.is_finite(), "{m:?}");
        // Only (0.0, 0.5) of the three samples survives; the rest read as zeros.
        assert!((m.peak - 0.5).abs() < 1e-12, "{m:?}");
    }
}
