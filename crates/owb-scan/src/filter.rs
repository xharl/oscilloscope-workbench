//! Pre-filter and slew limiter.
//!
//! Both stages work in place on an interleaved `[x0, y0, x1, y1, ...]` buffer whose length is
//! `2 * n`, and are used as the scanner's post-processing (`scan.rs`) before a frame is emitted.
//! Neither allocates, both are deterministic, and degenerate input (`n < 2`, empty buffers) is a
//! no-op rather than a panic.

use std::f64::consts::PI;

/// Clamp |delta| between consecutive samples to `max_step`, in place (interleaved xy).
///
/// The step is shortened along its own direction (both channels scaled by the same factor), so
/// the path keeps its shape and only the moving end of an over-long step is pulled back. A
/// non-positive or non-finite `max_step`, or a short/degenerate buffer, leaves the data
/// untouched; a sample whose step is not finite is left for the next step to handle.
///
/// This is the **open-path** pass: it bounds the `n - 1` steps `i-1 -> i`, not the closing
/// step of a loop. Callers whose buffer is a closed frame want [`slew_limit_closed`].
pub fn slew_limit(xy: &mut [f64], max_step: f64) {
    let n = xy.len() / 2;
    if n < 2 || !max_step.is_finite() || max_step <= 0.0 {
        return;
    }
    for i in 1..n {
        let px = xy[2 * i - 2];
        let py = xy[2 * i - 1];
        let dx = xy[2 * i] - px;
        let dy = xy[2 * i + 1] - py;
        let step = (dx * dx + dy * dy).sqrt();
        if !step.is_finite() || step <= max_step {
            continue;
        }
        let scale = max_step / step;
        xy[2 * i] = px + dx * scale;
        xy[2 * i + 1] = py + dy * scale;
    }
}

/// Headroom the seam repair leaves under `max_step` (one part in `1e4`): the limiter works in
/// `f64` but a `Frame` stores `f32`, so a closure landing exactly on the bound could round a
/// few ulps above it.
const SEAM_MARGIN: f64 = 1e-4;

/// Length of the step from sample `a` to sample `b` of an interleaved xy buffer.
fn chord(xy: &[f64], a: usize, b: usize) -> f64 {
    let dx = xy[2 * b] - xy[2 * a];
    let dy = xy[2 * b + 1] - xy[2 * a + 1];
    (dx * dx + dy * dy).sqrt()
}

/// Clamp every step of a **closed** frame — interior `i-1 -> i` *and* the closing `n-1 -> 0`
/// seam — to `max_step`, in place (interleaved xy), **without ever changing the frame's size**.
///
/// A frame is a closed loop: `n-1 -> 0` is a real path segment with the same per-sample bound
/// as the interior steps, so [`slew_limit`]'s open-path pass alone is not enough when the seam
/// is over the limit. This wrapper first runs that pass unchanged, then measures the seam:
///
/// - **Seam already complies** (`<= max_step`): the buffer is returned exactly as
///   [`slew_limit`] left it — bit for bit the open-path result.
/// - **Seam over the limit**: the seam is closed *locally*, out of the headroom the two steps
///   that touch it already have. The seam's two endpoints are pulled toward each other along
///   the seam direction, each by at most the slack (`max_step * (1 - SEAM_MARGIN) - step`) of
///   the interior step it sits on, so the move can never lengthen an adjacent step past the
///   bound (the triangle
///   inequality: moving one endpoint of a step by `d` changes that step's length by at most
///   `d`) and **no other sample of the frame moves at all**. The repair is all-or-nothing: if
///   the two steps cannot afford the whole excess the frame is returned untouched rather than
///   half-repaired.
///
/// Policy (issue #43): the previous implementation scaled the *whole frame* about its sample
/// centroid by `max_step / seam` whenever the seam was over the bound. A local seam violation
/// — typically a closing transition the gap budget under-samples — then became a global
/// amplitude change that breathed as the closing jump changed (a 1.0-unit closing jump at
/// `max_step = 0.01` shrank the entire figure 100×, to a nearly invisible dot). The figure's
/// size is the one thing a slew cap must not spend: every sample of the drawn figure is left
/// where the scan put it, and the limiter only repairs what the frame's own slack can pay for.
///
/// A loop whose closing transition cannot fit the bound in its gap samples
/// (`jump / (gap + 1) > max_step`) therefore comes back with an over-long seam: that is a
/// budget defect, reported by [`crate::probe::measure`] (`seam`, `max_step`) and
/// [`crate::seam::probe`], and the fix for it is sizing the gap by jump distance (#38), not
/// shrinking the picture.
///
/// Degenerate input follows [`slew_limit`]: a short buffer or a non-positive/non-finite
/// `max_step` is a no-op, and a frame whose seam or an adjacent step is not finite is left as
/// the open-path pass left it (no NaN is invented).
pub(crate) fn slew_limit_closed(xy: &mut [f64], max_step: f64) {
    slew_limit(xy, max_step);
    let n = xy.len() / 2;
    if n < 2 || !max_step.is_finite() || max_step <= 0.0 {
        return;
    }
    let seam = chord(xy, n - 1, 0);
    // The repair aims just under the bound so the f32 frame cannot round back above it.
    let target = max_step * (1.0 - SEAM_MARGIN);
    if !seam.is_finite() || seam <= target {
        return;
    }
    // Headroom of the two steps that share an endpoint with the seam: 0 -> 1 and n-2 -> n-1.
    let slack_first = (target - chord(xy, 0, 1)).max(0.0);
    let slack_last = (target - chord(xy, n - 2, n - 1)).max(0.0);
    let excess = seam - target;
    if !slack_first.is_finite() || !slack_last.is_finite() || slack_first + slack_last < excess {
        return;
    }
    // Split the excess between the two endpoints, each strictly within its own step's slack.
    let mut d_first = (excess * 0.5).min(slack_first);
    let mut d_last = excess - d_first;
    if d_last > slack_last {
        d_last = slack_last;
        d_first = excess - d_last;
    }
    let ux = (xy[2 * (n - 1)] - xy[0]) / seam;
    let uy = (xy[2 * (n - 1) + 1] - xy[1]) / seam;
    xy[0] += ux * d_first;
    xy[1] += uy * d_first;
    xy[2 * (n - 1)] -= ux * d_last;
    xy[2 * (n - 1) + 1] -= uy * d_last;
}

/// One-pole low-pass over the frame, in place; two passes (forward + backward) so the
/// net phase lag is zero. `cutoff_hz` is relative to `fs`.
///
/// The one-pole is `y += a * (x - y)` with `a = 1 - exp(-2*pi*cutoff_hz/fs)`. **The frame is a
/// closed loop, so both passes are circular over it** (issue #43): each pass starts from the
/// loop's *periodic* steady state instead of a cold seed on its first sample, so the seam is
/// filtered exactly like the interior — there is no start-up transient at the wrap, and the
/// result is invariant under rotating the frame (a frame rotated by `k` samples filters to the
/// same frame rotated by `k`).
///
/// The periodic state has a closed form. With `b = 1 - a`, a forward pass that starts at state
/// `s` (the state `y[-1]` entering sample 0) ends at `b^n * s + a * sum_i b^(n-1-i) x[i]`; the
/// fixed point `s = F(s)` is
///
/// ```text
///     s = a * sum_i b^(n-1-i) x[i] / (1 - b^n)
/// ```
///
/// which is computed in `O(n)` (Horner for the weighted sum, `-expm1(n * ln b)` for the
/// denominator so a small `a` does not cancel). The backward pass is the mirror image: it is
/// seeded with `a * sum_i b^i x[i] / (1 - b^n)` over the forward pass's output. No iteration
/// and no warm-up: the filter is exact for the loop, not converged toward it.
///
/// The composite magnitude response is still `|H|^2` of the one-pole and the phase is exactly
/// zero (a circular forward H followed by the same one-pole backwards is H·conj(H)). A DC
/// buffer comes back unchanged to within floating-point rounding (the exact fixed point is
/// `x` itself; the closed form lands within a few ulps of it and the pass contracts any
/// residual by `b` per sample).
pub fn prefilter(xy: &mut [f64], cutoff_hz: f64, fs: f64) {
    let n = xy.len() / 2;
    if n < 2 || !cutoff_hz.is_finite() || !fs.is_finite() || cutoff_hz <= 0.0 || fs <= 0.0 {
        return;
    }
    let a = 1.0 - (-2.0 * PI * cutoff_hz / fs).exp();
    // `a <= 0` cannot filter and `a >= 1` (cutoff far above Nyquist) is already transparent;
    // both would otherwise be a lossy no-op, so hand the buffer back untouched.
    if !a.is_finite() || a <= 0.0 || a >= 1.0 {
        return;
    }
    let b = 1.0 - a;
    // 1 - b^n without the cancellation of `1.0 - b.powi(n)` when `a` is small and `n` large.
    let denom = -(n as f64 * b.ln()).exp_m1();
    if !denom.is_finite() || denom <= 0.0 {
        return;
    }
    for ch in 0..2 {
        // Forward pass over the loop, seeded with its periodic state.
        let mut acc = 0.0;
        for i in 0..n {
            acc = acc * b + xy[2 * i + ch];
        }
        let mut y = a * acc / denom;
        for i in 0..n {
            let x = xy[2 * i + ch];
            y += a * (x - y);
            xy[2 * i + ch] = y;
        }
        // Backward pass: the same circular pass in reverse, cancelling the forward phase lag.
        let mut acc = 0.0;
        for i in (0..n).rev() {
            acc = acc * b + xy[2 * i + ch];
        }
        let mut y = a * acc / denom;
        for i in (0..n).rev() {
            let x = xy[2 * i + ch];
            y += a * (x - y);
            xy[2 * i + ch] = y;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic uniform draws in `[-1, 1)`; no RNG dependency, no wall clock.
    struct Lcg(u64);

    impl Lcg {
        fn new(seed: u64) -> Self {
            Self(seed | 1)
        }

        fn next_unit(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 33) as f64 / (1u64 << 31) as f64) * 2.0 - 1.0
        }
    }

    fn step(xy: &[f64], i: usize) -> f64 {
        let dx = xy[2 * i] - xy[2 * i - 2];
        let dy = xy[2 * i + 1] - xy[2 * i - 1];
        (dx * dx + dy * dy).sqrt()
    }

    fn worst_step(xy: &[f64]) -> f64 {
        let n = xy.len() / 2;
        (1..n).map(|i| step(xy, i)).fold(0.0f64, f64::max)
    }

    /// Distance from sample `n-1` back to sample `0` (the frame seam).
    fn closure_seam(xy: &[f64]) -> f64 {
        let n = xy.len() / 2;
        if n < 2 {
            return 0.0;
        }
        let dx = xy[0] - xy[2 * (n - 1)];
        let dy = xy[1] - xy[2 * (n - 1) + 1];
        (dx * dx + dy * dy).sqrt()
    }

    /// Worst of the `n` cyclic steps, the closing one included.
    fn cyclic_worst_step(xy: &[f64]) -> f64 {
        worst_step(xy).max(closure_seam(xy))
    }

    /// Peak |value| of one channel over the interior (edges skipped to exclude start-up).
    fn channel_peak(xy: &[f64], ch: usize, skip: usize) -> f64 {
        let n = xy.len() / 2;
        let lo = skip.min(n);
        let hi = n.saturating_sub(skip).max(lo);
        let mut peak = 0.0f64;
        for i in lo..hi {
            peak = peak.max(xy[2 * i + ch].abs());
        }
        peak
    }

    /// Two-channel sine buffer. 96 000 / 1 000 = 96 samples per cycle and the π/4 phase offset
    /// is 12 samples, so the sampled peaks hit the analytic amplitude exactly.
    fn sine_buffer(fs: f64, freq: f64, n: usize, amp_x: f64, amp_y: f64) -> Vec<f64> {
        let mut xy = Vec::with_capacity(2 * n);
        for i in 0..n {
            let ph = 2.0 * PI * freq * i as f64 / fs;
            xy.push(amp_x * ph.sin());
            xy.push(amp_y * (ph + std::f64::consts::FRAC_PI_4).cos());
        }
        xy
    }

    #[test]
    fn slew_limit_bounds_a_random_walk() {
        let n = 20_000usize;
        let max_step = 0.01f64;
        let mut rng = Lcg::new(0x5eed_0f_5ca7_1234);
        let mut xy = Vec::with_capacity(2 * n);
        let (mut x, mut y) = (0.0f64, 0.0f64);
        for _ in 0..n {
            x += 0.06 * rng.next_unit();
            y += 0.06 * rng.next_unit();
            xy.push(x);
            xy.push(y);
        }
        let before = worst_step(&xy);
        assert!(
            before > 0.05,
            "test input must contain over-long steps, worst was {before}"
        );

        slew_limit(&mut xy, max_step);

        assert_eq!(xy.len(), 2 * n, "length is preserved");
        let after = worst_step(&xy);
        assert!(
            after <= max_step + 1e-12,
            "worst step after limiting is {after}, above {max_step}"
        );
        assert!(
            (after - max_step).abs() < 1e-9,
            "limiter should reach the bound on this input, got {after}"
        );
    }

    #[test]
    fn slew_limit_preserves_step_direction() {
        let mut xy = [0.0f64, 0.0, 3.0, 4.0];
        slew_limit(&mut xy, 1.0);
        assert_eq!(xy[0], 0.0);
        assert_eq!(xy[1], 0.0);
        assert!((xy[2] - 0.6).abs() < 1e-15, "x = {}", xy[2]);
        assert!((xy[3] - 0.8).abs() < 1e-15, "y = {}", xy[3]);
    }

    #[test]
    fn slew_limit_leaves_compliant_and_degenerate_input_alone() {
        let mut short = [0.0f64, 0.0, 0.5, 0.0];
        slew_limit(&mut short, 1.0);
        assert_eq!(short, [0.0, 0.0, 0.5, 0.0]);

        let mut empty: [f64; 0] = [];
        slew_limit(&mut empty, 0.01);
        assert!(empty.is_empty());

        let mut single = [0.25f64, -0.25];
        slew_limit(&mut single, 0.01);
        assert_eq!(single, [0.25, -0.25]);

        // A non-positive bound is not a collapse instruction: it is ignored.
        let mut jump = [0.0f64, 0.0, 1.0, 0.0];
        slew_limit(&mut jump, 0.0);
        assert_eq!(jump, [0.0, 0.0, 1.0, 0.0]);
        slew_limit(&mut jump, -1.0);
        assert_eq!(jump, [0.0, 0.0, 1.0, 0.0]);
        slew_limit(&mut jump, f64::NAN);
        assert_eq!(jump, [0.0, 0.0, 1.0, 0.0]);
    }

    #[test]
    fn slew_limit_closed_never_rescales_the_frame_for_the_seam() {
        // 100 samples along a line with interior steps exactly at the limit: the open-path
        // pass is a no-op, the closing step is 0.099 = 99x the bound and the loop has no
        // slack anywhere to pay for it. Issue #43: the whole frame must NOT be rescaled
        // about its centroid to close the seam — the frame comes back exactly as the
        // open-path pass left it, seam and all.
        let n = 100usize;
        let max_step = 0.001f64;
        let mut xy: Vec<f64> = (0..n).flat_map(|i| [0.001 * i as f64, 0.0]).collect();
        let mut open_only = xy.clone();
        slew_limit(&mut open_only, max_step);
        assert!((closure_seam(&xy) - 0.099).abs() < 1e-12);

        slew_limit_closed(&mut xy, max_step);

        assert_eq!(xy.len(), 2 * n, "length is preserved");
        assert_eq!(
            xy, open_only,
            "a loop with no slack must be left alone, never rescaled"
        );
        // The residual is not hidden: the seam stays over the bound and the frame keeps
        // its size (a straight line still spans the same extent as the open-path result).
        let seam = closure_seam(&xy);
        assert!(seam > max_step, "seam {seam} reported {max_step}");
        let extent = |v: &[f64]| {
            v.chunks(2)
                .fold(f64::NEG_INFINITY, |m, p| m.max(p[0].abs()).max(p[1].abs()))
        };
        assert_eq!(extent(&xy), extent(&open_only));
    }

    #[test]
    fn slew_limit_closed_closes_the_seam_from_local_slack() {
        // Four samples: the interior pass clamps the last hop to the bound, which leaves the
        // seam at ~0.0542 against a 0.05 bound, and the step 0 -> 1 still has room.
        let max_step = 0.05f64;
        let mut xy = vec![0.0f64, 0.0, 0.01, 0.0, 0.02, 0.0, 0.03, 0.5];
        let mut open_only = xy.clone();
        slew_limit(&mut open_only, max_step);
        assert!(closure_seam(&open_only) > max_step);

        slew_limit_closed(&mut xy, max_step);

        assert_eq!(xy.len(), open_only.len());
        // The seam is closed, and nothing else violated: the whole loop obeys the bound.
        let seam = closure_seam(&xy);
        assert!(seam <= max_step, "seam {seam} above {max_step}");
        let worst = cyclic_worst_step(&xy);
        assert!(
            worst <= max_step + 1e-12,
            "repair created a step of {worst} against {max_step}"
        );
        // Only the two seam endpoints moved; the rest of the frame is untouched.
        assert_eq!(
            &xy[2..2 * 4 - 2],
            &open_only[2..2 * 4 - 2],
            "samples 1..n-1 must not move"
        );
        // The figure keeps its size: the extreme sample (3) is where it was.
        assert!((xy[2 * 3 + 1] - open_only[2 * 3 + 1]).abs() < 1e-15);
        assert!((xy[2 * 3] - open_only[2 * 3]).abs() < 1e-15);
    }

    #[test]
    fn slew_limit_closed_leaves_a_compliant_loop_untouched() {
        // Unit circle at 100 points: every step (seam included) is ~0.0628 < 0.1.
        let mut xy = Vec::with_capacity(200);
        for i in 0..100 {
            let a = std::f64::consts::TAU * i as f64 / 100.0;
            xy.push(a.cos());
            xy.push(a.sin());
        }
        let original = xy.clone();
        assert!(cyclic_worst_step(&xy) <= 0.1);
        slew_limit_closed(&mut xy, 0.1);
        assert_eq!(
            xy, original,
            "a closed loop that already meets the bound must not be rescaled"
        );
    }

    #[test]
    fn slew_limit_closed_handles_degenerate_input() {
        let mut empty: [f64; 0] = [];
        slew_limit_closed(&mut empty, 0.01);
        assert!(empty.is_empty());

        let mut single = [0.25f64, -0.25];
        slew_limit_closed(&mut single, 0.01);
        assert_eq!(single, [0.25, -0.25]);

        // n = 2: the two cyclic steps are the same distance, so the open-path pass
        // already closes the loop.
        let mut pair = [0.0f64, 0.0, 1.0, 0.0];
        slew_limit_closed(&mut pair, 0.1);
        assert!((pair[2] - 0.1).abs() < 1e-15, "x = {}", pair[2]);
        assert!(pair[3].abs() < 1e-15);

        // A non-positive/non-finite bound is still "limiter off", and a non-finite seam
        // must not be allowed to poison the rest of the frame.
        let mut jump = [0.0f64, 0.0, 1.0, 0.0];
        slew_limit_closed(&mut jump, 0.0);
        assert_eq!(jump, [0.0, 0.0, 1.0, 0.0]);
        slew_limit_closed(&mut jump, f64::NAN);
        assert_eq!(jump, [0.0, 0.0, 1.0, 0.0]);

        let mut nan_seam = [0.0f64, 0.0, f64::NAN, 0.0, 0.5, 0.0];
        slew_limit_closed(&mut nan_seam, 0.001);
        assert_eq!(nan_seam[0], 0.0);
        assert_eq!(nan_seam[1], 0.0);
        assert_eq!(nan_seam[4], 0.5);
        assert_eq!(nan_seam[5], 0.0);
    }

    #[test]
    fn prefilter_keeps_a_1khz_sine_at_20khz_cutoff() {
        let (fs, freq, n) = (96_000.0f64, 1_000.0f64, 9_600usize);
        let amps = [1.0f64, 0.5f64];
        let mut xy = sine_buffer(fs, freq, n, amps[0], amps[1]);
        prefilter(&mut xy, 20_000.0, fs);

        // Composite (two-pass) magnitude response: |H|^2 of the one-pole.
        let a = 1.0 - (-2.0 * PI * 20_000.0 / fs).exp();
        let w = 2.0 * PI * freq / fs;
        let re = 1.0 - (1.0 - a) * w.cos();
        let im = (1.0 - a) * w.sin();
        let gain = (a / (re * re + im * im).sqrt()).powi(2);

        for (ch, amp_in) in amps.iter().enumerate() {
            let amp = channel_peak(&xy, ch, 600);
            assert!(
                amp >= 0.99 * amp_in,
                "channel {ch}: passband amplitude {amp} dropped below 0.99 x {amp_in}"
            );
            let expected = amp_in * gain;
            assert!(
                (amp - expected).abs() < 1e-3 * amp_in,
                "channel {ch}: amplitude {amp}, expected {expected}"
            );
        }
    }

    #[test]
    fn prefilter_leaves_dc_unchanged() {
        let mut xy = vec![1.0f64; 2 * 1_600];
        prefilter(&mut xy, 20_000.0, 96_000.0);
        for (i, v) in xy.iter().enumerate() {
            assert!(
                (v - 1.0).abs() < 1e-12,
                "sample {i} drifted to {v} (the circular fixed point is 1.0)"
            );
        }
    }

    #[test]
    fn prefilter_is_circular_and_exact_over_the_seam() {
        // 100 whole cycles in the buffer: the input is periodic, so the circular filter has
        // to reproduce the analytic two-pass response at *every* sample — sample 0 and the
        // closing seam included. A cold-seeded pass puts its start-up transient right there.
        let (fs, freq, n) = (96_000.0f64, 1_000.0f64, 9_600usize);
        let (amp_x, amp_y) = (1.0f64, 0.5f64);
        let input = sine_buffer(fs, freq, n, amp_x, amp_y);
        let mut xy = input.clone();
        prefilter(&mut xy, 20_000.0, fs);

        let a = 1.0 - (-2.0 * PI * 20_000.0 / fs).exp();
        let w = 2.0 * PI * freq / fs;
        let re = 1.0 - (1.0 - a) * w.cos();
        let im = (1.0 - a) * w.sin();
        let gain = (a / (re * re + im * im).sqrt()).powi(2);

        for i in 0..n {
            for ch in 0..2 {
                let want = gain * input[2 * i + ch];
                let got = xy[2 * i + ch];
                assert!(
                    (got - want).abs() < 1e-9,
                    "sample {i} ch {ch}: {got} vs {want} (gain {gain})"
                );
            }
        }
    }

    #[test]
    fn prefilter_treats_the_frame_as_a_cycle() {
        // Rotating the frame must rotate the filtered frame: with a cold seed the samples
        // downstream of the wrap sit in the start-up transient and the two differ.
        let n = 97usize;
        let mut rng = Lcg::new(0x0f43_c17c_1e5a_9b37);
        let mut xy = Vec::with_capacity(2 * n);
        for _ in 0..n {
            xy.push(rng.next_unit());
            xy.push(rng.next_unit());
        }
        let rotate = |v: &[f64], k: usize| -> Vec<f64> {
            let mut out = v.to_vec();
            out.rotate_left(2 * (k % n));
            out
        };

        let mut base = xy.clone();
        prefilter(&mut base, 5_000.0, 96_000.0);
        let k = 40usize;
        let mut rotated = rotate(&xy, k);
        prefilter(&mut rotated, 5_000.0, 96_000.0);

        let want = rotate(&base, k);
        for (i, (got, want)) in rotated.iter().zip(want.iter()).enumerate() {
            assert!(
                (got - want).abs() < 1e-12,
                "sample {i}: rotated {got} vs rotated-filtered {want}"
            );
        }
    }

    #[test]
    fn prefilter_attenuates_above_cutoff() {
        let (fs, n) = (96_000.0f64, 9_600usize);
        let mut pass = sine_buffer(fs, 1_000.0, n, 1.0, 1.0);
        let mut stop = sine_buffer(fs, 30_000.0, n, 1.0, 1.0);
        prefilter(&mut pass, 20_000.0, fs);
        prefilter(&mut stop, 20_000.0, fs);
        let pass_amp = channel_peak(&pass, 0, 600);
        let stop_amp = channel_peak(&stop, 0, 600);
        assert!(
            stop_amp < 0.5 * pass_amp,
            "30 kHz should be well down: pass {pass_amp}, stop {stop_amp}"
        );
    }

    #[test]
    fn prefilter_is_zero_phase() {
        // A symmetric bump must stay symmetric: any net phase lag would skew it.
        let n = 2_001usize;
        let centre = 1_000usize;
        let sigma = 20.0f64;
        let mut xy = Vec::with_capacity(2 * n);
        for i in 0..n {
            let d = i as f64 - centre as f64;
            let g = (-(d * d) / (2.0 * sigma * sigma)).exp();
            xy.push(g);
            xy.push(0.0);
        }
        prefilter(&mut xy, 20_000.0, 96_000.0);
        for k in 1..=200 {
            let l = xy[2 * (centre - k)];
            let r = xy[2 * (centre + k)];
            assert!(
                (l - r).abs() < 1e-12,
                "asymmetric at +/-{k}: {l} vs {r} (net phase lag)"
            );
        }
    }

    #[test]
    fn prefilter_handles_degenerate_parameters() {
        let original = sine_buffer(96_000.0, 1_000.0, 32, 1.0, 1.0);
        let mut buf = original.clone();
        prefilter(&mut buf, 20_000.0, 0.0);
        assert_eq!(buf, original);
        prefilter(&mut buf, 20_000.0, -1.0);
        assert_eq!(buf, original);
        prefilter(&mut buf, 0.0, 96_000.0);
        assert_eq!(buf, original);
        prefilter(&mut buf, -20_000.0, 96_000.0);
        assert_eq!(buf, original);
        prefilter(&mut buf, f64::NAN, 96_000.0);
        assert_eq!(buf, original);

        let mut empty: [f64; 0] = [];
        prefilter(&mut empty, 20_000.0, 96_000.0);
        assert!(empty.is_empty());

        let mut single = [0.25f64, -0.25];
        prefilter(&mut single, 20_000.0, 96_000.0);
        assert_eq!(single, [0.25, -0.25]);
    }
}
