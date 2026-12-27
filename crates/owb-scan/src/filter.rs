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

/// Headroom the closing contraction leaves under `max_step` (one part in `1e4`): the limiter
/// works in `f64` but a `Frame` stores `f32`, so a closure landing exactly on the bound could
/// round a few ulps above it.
const CLOSURE_MARGIN: f64 = 1e-4;

/// Clamp every step of a **closed** frame — interior `i-1 -> i` *and* the closing `n-1 -> 0`
/// seam — to `max_step`, in place (interleaved xy).
///
/// A frame is a closed loop: `n-1 -> 0` is a real path segment with the same per-sample bound
/// as the interior steps, so [`slew_limit`]'s open-path pass alone is not enough when the seam
/// is over the limit. This wrapper first runs that pass unchanged, then measures the seam:
///
/// - **Seam already complies** (`<= max_step`): the buffer is returned exactly as
/// [`slew_limit`] left it — bit for bit the open-path result.
/// - **Seam over the limit**: the whole frame is scaled about its sample centroid by
/// `(1 - CLOSURE_MARGIN) * max_step / seam`. A homothety scales every step by the same
/// factor, so the seam lands just under the bound and the interior steps shrink with it; the
/// frame keeps its shape, only its amplitude is lowered.
///
/// Policy: the open-path pass anchors the frame at sample 0, which makes the limit deterministic
/// and exact where it is already satisfiable. The closing correction is the *minimal uniform*
/// contraction that meets the bound (the factor is fixed by the measured seam), centred on the
/// centroid so the picture collapses onto its own centre rather than onto an arbitrary sample.
/// A closed path whose length exceeds `n * max_step` cannot satisfy the bound at its requested
/// size, and amplitude is the dimension a speed cap is allowed to spend — leaving the seam
/// over-long would hand the transport a step the cap was set to forbid.
///
/// Degenerate input follows [`slew_limit`]: a short buffer or a non-positive/non-finite
/// `max_step` is a no-op, and a frame whose seam or centroid is not finite is left as the
/// open-path pass left it (no NaN is invented).
pub(crate) fn slew_limit_closed(xy: &mut [f64], max_step: f64) {
    slew_limit(xy, max_step);
    let n = xy.len() / 2;
    if n < 2 || !max_step.is_finite() || max_step <= 0.0 {
        return;
    }
    let dx = xy[0] - xy[2 * (n - 1)];
    let dy = xy[1] - xy[2 * (n - 1) + 1];
    let seam = (dx * dx + dy * dy).sqrt();
    if !seam.is_finite() || seam <= max_step {
        return;
    }
    let mut cx = 0.0;
    let mut cy = 0.0;
    for i in 0..n {
        cx += xy[2 * i];
        cy += xy[2 * i + 1];
    }
    cx /= n as f64;
    cy /= n as f64;
    if !cx.is_finite() || !cy.is_finite() {
        return;
    }
    let scale = (1.0 - CLOSURE_MARGIN) * max_step / seam;
    for i in 0..n {
        xy[2 * i] = cx + (xy[2 * i] - cx) * scale;
        xy[2 * i + 1] = cy + (xy[2 * i + 1] - cy) * scale;
    }
}

/// One-pole low-pass over the frame, in place; two passes (forward + backward) so the
/// net phase lag is zero. `cutoff_hz` is relative to `fs`.
///
/// The one-pole is `y += a * (x - y)` with `a = 1 - exp(-2*pi*cutoff_hz/fs)`. Each pass is
/// seeded with the sample it starts on, which is the steady state for a constant input: a DC
/// buffer therefore comes out bit-identical, and the passband edge has no start-up transient
/// beyond one time constant (`1/a` samples). The second pass runs over the first pass's output,
/// i.e. the composite magnitude response is `|H|^2` and the phase is exactly zero.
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
    for ch in 0..2 {
        // Forward pass: y[0] = x[0] (steady state of the DC term).
        let mut y = xy[ch];
        for i in 1..n {
            let x = xy[2 * i + ch];
            y += a * (x - y);
            xy[2 * i + ch] = y;
        }
        // Backward pass: mirror image, cancels the forward phase lag.
        y = xy[2 * (n - 1) + ch];
        for i in (0..n - 1).rev() {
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
    fn slew_limit_closed_bounds_the_closing_seam() {
        // 100 samples along a line with interior steps exactly at the limit: the open-path
        // pass is a no-op, so the closing step stays at 0.099 = 99x the bound.
        let n = 100usize;
        let max_step = 0.001f64;
        let mut xy: Vec<f64> = (0..n).flat_map(|i| [0.001 * i as f64, 0.0]).collect();
        assert!((closure_seam(&xy) - 0.099).abs() < 1e-12);

        slew_limit_closed(&mut xy, max_step);

        assert_eq!(xy.len(), 2 * n, "length is preserved");
        let worst = cyclic_worst_step(&xy);
        assert!(
            worst <= max_step,
            "worst cyclic step {worst} above {max_step}"
        );
        // The closure spends its allowance instead of over-shrinking, ...
        let seam = closure_seam(&xy);
        assert!(seam > 0.99 * max_step, "seam {seam} over-shrunk");
        // ... and the shape survives: a straight line stays straight.
        assert!(xy.iter().skip(1).step_by(2).all(|&v| v == 0.0));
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
            assert_eq!(*v, 1.0, "sample {i} drifted to {v}");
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
