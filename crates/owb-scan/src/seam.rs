//! Frame-seam probe.
use owb_core::frame::Frame;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SeamReport {
    /// Distance from sample n-1 back to sample 0.
    pub jump: f64,
    /// Median step between consecutive samples inside the frame.
    pub median_step: f64,
    /// jump / median_step.
    pub ratio: f64,
    /// true when ratio <= 1.5 (the seam is a normal path segment).
    pub ok: bool,
}

/// Ratio above which the seam counts as a discontinuity (a retrace, not a path segment).
const SEAM_RATIO_LIMIT: f64 = 1.5;

/// Absolute seam tolerance used when the frame has no measurable step (all samples coincide).
const SEAM_ZERO_EPS: f64 = 1e-12;

/// Probe the closing seam of a frame.
///
/// The reference scale is the median of the `n - 1` steps between adjacent samples *inside* the
/// frame (the seam itself is deliberately excluded, otherwise the thing being measured would
/// inflate its own baseline). `jump` is `|p[n-1] - p[0]|`; a closed loop whose last sample sits
/// one normal step from the first gives `ratio` ~ 1 and `ok`.
///
/// A frame with fewer than two usable samples, or one whose samples all coincide, reports zeros
/// and `ok` (see [`SEAM_ZERO_EPS`]). A malformed frame whose buffer is shorter than `2 * n` is
/// measured over the samples that are actually present rather than panicking.
pub fn probe(frame: &Frame) -> SeamReport {
    let n = (frame.n as usize).min(frame.xy.len() / 2);
    if n < 2 {
        return SeamReport {
            jump: 0.0,
            median_step: 0.0,
            ratio: 0.0,
            ok: true,
        };
    }

    let mut steps: Vec<f64> = Vec::with_capacity(n - 1);
    for i in 1..n {
        steps.push(dist(&frame.xy, i - 1, i));
    }
    // total_cmp keeps a non-finite step from panicking the comparator.
    steps.sort_unstable_by(|a, b| a.total_cmp(b));
    let median_step = median_sorted(&steps);

    let jump = dist(&frame.xy, n - 1, 0);
    let (ratio, ok) = if median_step > 0.0 {
        let ratio = jump / median_step;
        (ratio, ratio <= SEAM_RATIO_LIMIT)
    } else if jump < SEAM_ZERO_EPS {
        (0.0, true)
    } else {
        (f64::INFINITY, false)
    };

    SeamReport {
        jump,
        median_step,
        ratio,
        ok,
    }
}

/// Distance between samples `a` and `b` of an interleaved xy buffer, in `f64`.
fn dist(xy: &[f32], a: usize, b: usize) -> f64 {
    let dx = xy[2 * a] as f64 - xy[2 * b] as f64;
    let dy = xy[2 * a + 1] as f64 - xy[2 * b + 1] as f64;
    (dx * dx + dy * dy).sqrt()
}

/// Median of a non-empty, already sorted slice (mean of the two middles when even).
fn median_sorted(sorted: &[f64]) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 0 {
        0.5 * (sorted[mid - 1] + sorted[mid])
    } else {
        sorted[mid]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn circle(n: usize) -> Frame {
        let mut xy = Vec::with_capacity(2 * n);
        for i in 0..n {
            let a = 2.0 * std::f64::consts::PI * i as f64 / n as f64;
            xy.push(a.cos() as f32);
            xy.push(a.sin() as f32);
        }
        Frame::from_xy(0, n as u32, xy)
    }

    #[test]
    fn closed_unit_circle_probes_ok() {
        let report = probe(&circle(1_600));
        assert!(report.ok, "{report:?}");
        assert!(
            (report.ratio - 1.0).abs() < 0.01,
            "seam should be one normal step: {report:?}"
        );
        assert!(report.jump > 0.0, "a unit circle has a non-zero step");
        assert!(report.median_step > 0.0);
        let step = 2.0 * std::f64::consts::PI / 1_600.0;
        assert!(
            (report.jump - step).abs() < 1e-5,
            "jump {} vs step {step}",
            report.jump
        );
    }

    #[test]
    fn half_unit_jump_probes_not_ok() {
        // Interior steps of 0.002, but the frame returns to its start from 0.5 away.
        let n = 800usize;
        let mut xy = Vec::with_capacity(2 * n);
        for i in 0..n - 1 {
            xy.push(i as f32 * 0.002);
            xy.push(0.0);
        }
        xy.push(0.5);
        xy.push(0.0);
        let frame = Frame::from_xy(0, n as u32, xy);

        let report = probe(&frame);
        assert!(!report.ok, "{report:?}");
        assert!((report.jump - 0.5).abs() < 1e-6, "{report:?}");
        assert!(
            (report.median_step - 0.002).abs() < 1e-6,
            "median should ignore the seam and the long inner step: {report:?}"
        );
        assert!(report.ratio > 200.0, "{report:?}");
    }

    #[test]
    fn median_uses_the_internal_steps_only() {
        // Steps inside the frame: 0.001, 0.002, 0.003 -> median 0.002.
        // The seam (0.006) is excluded from the median by construction.
        let mut xy = Vec::new();
        for x in [0.0f32, 0.001, 0.003, 0.006] {
            xy.push(x);
            xy.push(0.0);
        }
        let frame = Frame::from_xy(0, 4, xy);
        let report = probe(&frame);
        assert!((report.median_step - 0.002).abs() < 1e-7, "{report:?}");
        assert!((report.jump - 0.006).abs() < 1e-7, "{report:?}");
        assert!((report.ratio - 3.0).abs() < 1e-4, "{report:?}");
        assert!(!report.ok, "ratio 3.0 is a jump, not a path step");
    }

    #[test]
    fn degenerate_frames_report_zeros_and_ok() {
        let empty = Frame::new(0, 0);
        assert_eq!(
            probe(&empty),
            SeamReport {
                jump: 0.0,
                median_step: 0.0,
                ratio: 0.0,
                ok: true,
            }
        );

        let single = Frame::new(0, 1);
        let report = probe(&single);
        assert!(report.ok);
        assert_eq!(report.jump, 0.0);
        assert_eq!(report.median_step, 0.0);

        // All samples coincide: no measurable step, no seam -> ok.
        let mut same = Frame::new(0, 64);
        for i in 0..64usize {
            same.xy[2 * i] = 0.25;
            same.xy[2 * i + 1] = -0.5;
        }
        let flat = probe(&same);
        assert_eq!(flat.median_step, 0.0, "{flat:?}");
        assert_eq!(flat.jump, 0.0, "{flat:?}");
        assert!(flat.ok, "{flat:?}");

        // A zero median with a real seam is a jump, not a closed loop.
        let mut degenerate = Frame::new(0, 64);
        for i in 0..63usize {
            degenerate.xy[2 * i] = 0.25;
            degenerate.xy[2 * i + 1] = -0.5;
        }
        degenerate.xy[126] = 1.0;
        degenerate.xy[127] = -0.5;
        let bad = probe(&degenerate);
        assert_eq!(bad.median_step, 0.0, "{bad:?}");
        assert!(bad.jump > 0.7, "{bad:?}");
        assert!(!bad.ok, "{bad:?}");
        assert!(bad.ratio.is_infinite(), "{bad:?}");
    }

    #[test]
    fn truncated_buffer_is_probed_not_panicked() {
        // `n` claims 8 samples, the buffer only holds 4: measure what is there.
        let mut frame = Frame::new(0, 8);
        frame.xy.truncate(8);
        let report = probe(&frame);
        assert!(report.ok, "{report:?}");
        assert_eq!(report.median_step, 0.0);
    }
}
