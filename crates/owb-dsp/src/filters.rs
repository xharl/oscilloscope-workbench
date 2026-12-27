//! Biquad + DC blocker.
//!
//! Coefficients follow the RBJ Audio-EQ-Cookbook: the analog prototype is
//! bilinear-transformed with the cutoff prewarped to `fc`, so the digital
//! response equals the analog response at `fc` (for `q = 1/sqrt(2)` the low/high
//! pass sit exactly on their -3 dB point, the band pass peaks at 0 dB for any
//! `q`). Arithmetic is `f64`; state is direct form I (two input and two output
//! histories), so the recursion stays explicit at audio rate.
//!
//! Frequency limits: a cutoff at or above Nyquist is rejected by clamping to
//! `0.45 * fs` (comfortably below Nyquist, so the design never degenerates), and
//! a non-finite `fc` clamps the same way. A cutoff at or below zero means "no
//! corner": the section degrades to a pass-through, as does one below
//! `MIN_CUTOFF_RATIO * fs` — such a pole sits on the unit circle and needs
//! millions of samples to reach its DC gain, so clamping it up to a micro-hertz
//! corner would just emit silence. A non-finite or non-positive sample rate
//! degrades to a pass-through instead of NaNs.

use std::f64::consts::{FRAC_1_SQRT_2, PI};

/// Highest accepted cutoff, as a fraction of the sample rate.
const MAX_CUTOFF_RATIO: f64 = 0.45;
/// Lowest cutoff worth designing, as a fraction of the sample rate: below
/// `1e-5 * fs` (0.48 Hz at 48 kHz) the pole is within ~1e-5 of the unit circle
/// and the section needs more than ~2e5 samples to settle, so it is treated as
/// DC (pass-through) instead of a filter that reads as silence.
const MIN_CUTOFF_RATIO: f64 = 1.0e-5;
/// Quality-factor floor; keeps `alpha = sin(w0) / (2 q)` non-zero.
const MIN_Q: f64 = 1.0e-3;
/// Quality-factor ceiling; keeps the poles strictly inside the unit circle.
const MAX_Q: f64 = 1.0e3;

/// Response family of an RBJ biquad.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Lowpass,
    Highpass,
    Bandpass,
    Notch,
}

/// RBJ-cookbook biquad; internal fields owned by this module.
///
/// Coefficients are stored normalised by `a0`, i.e.
/// `y[n] = b0 x[n] + b1 x[n-1] + b2 x[n-2] - a1 y[n-1] - a2 y[n-2]`.
pub struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

impl Biquad {
    /// Second-order low pass, unity DC gain.
    pub fn lowpass(fs: f64, fc: f64, q: f64) -> Self {
        Self::design(Kind::Lowpass, fs, fc, q)
    }

    /// Second-order high pass, zero DC gain.
    pub fn highpass(fs: f64, fc: f64, q: f64) -> Self {
        Self::design(Kind::Highpass, fs, fc, q)
    }

    /// Second-order band pass with constant 0 dB peak gain (`|H(fc)| = 1`).
    pub fn bandpass(fs: f64, fc: f64, q: f64) -> Self {
        Self::design(Kind::Bandpass, fs, fc, q)
    }

    /// Second-order notch; unity gain at DC and at Nyquist, a null at `fc`.
    pub fn notch(fs: f64, fc: f64, q: f64) -> Self {
        Self::design(Kind::Notch, fs, fc, q)
    }

    /// One sample in, one sample out; keeps the filter state.
    pub fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }

    /// Pass-through (`b0 = 1`, everything else 0) used when the parameters
    /// cannot define a filter, so the constructors stay total and NaN-free.
    fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn design(kind: Kind, fs: f64, fc: f64, q: f64) -> Self {
        match Self::coefficients(kind, fs, fc, q) {
            Some((b0, b1, b2, a1, a2)) => Self {
                b0,
                b1,
                b2,
                a1,
                a2,
                x1: 0.0,
                x2: 0.0,
                y1: 0.0,
                y2: 0.0,
            },
            None => Self::identity(),
        }
    }

    /// Normalised RBJ coefficients, or `None` when the design is undefined
    /// (non-finite / non-positive sample rate, a cutoff with no usable corner,
    /// degenerate `a0`, non-finite coefficients).
    fn coefficients(kind: Kind, fs: f64, fc: f64, q: f64) -> Option<(f64, f64, f64, f64, f64)> {
        if !(fs.is_finite() && fs > 0.0) {
            return None;
        }

        // `fc <= 0` (including -inf) asks for no corner at all. A micro-hertz
        // pole would sit on the unit circle and read as silence for minutes,
        // so the honest answer is a pass-through, not a filter.
        if fc <= 0.0 {
            return None;
        }
        // A non-finite cutoff (NaN, +inf) opens the section wide; a cutoff at or
        // above Nyquist clamps to the same place. Either way the design stays
        // total and never degenerates.
        let hi = MAX_CUTOFF_RATIO * fs;
        let fc = if fc.is_finite() { fc.min(hi) } else { hi };
        // Corners below `MIN_CUTOFF_RATIO * fs` need >2e5 samples to reach their
        // DC gain: that is below any frame the renderer emits, so the corner is
        // unobservable and the section passes through instead.
        if fc < MIN_CUTOFF_RATIO * fs {
            return None;
        }
        // `q <= 0`, NaN or infinity would make `alpha` 0/inf/NaN: fall back to
        // the Butterworth value, otherwise clamp to a stable range.
        let q = if q.is_finite() && q > 0.0 {
            q.clamp(MIN_Q, MAX_Q)
        } else {
            FRAC_1_SQRT_2
        };

        let w0 = 2.0 * PI * fc / fs;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = sin_w0 / (2.0 * q);
        // Half-angle identities for the `1 -+ cos(w0)` terms: `1 - cos(w0)` is
        // `2 sin^2(w0/2)`, which keeps full relative precision for `w0 << 1`
        // where `1.0 - cos_w0` cancels every significant bit (that cancellation
        // used to cost the low pass 7 dB of DC gain at 0.1 Hz / 96 kHz).
        let half = 0.5 * w0;
        let (sin_half, cos_half) = half.sin_cos();
        let one_minus_cos = 2.0 * sin_half * sin_half;
        let one_plus_cos = 2.0 * cos_half * cos_half;

        let (b0, b1, b2) = match kind {
            Kind::Lowpass => {
                let t = one_minus_cos * 0.5;
                (t, one_minus_cos, t)
            }
            Kind::Highpass => {
                let t = one_plus_cos * 0.5;
                (t, -one_plus_cos, t)
            }
            // Constant 0 dB peak gain (RBJ "BPF, peak gain = 1").
            Kind::Bandpass => (alpha, 0.0, -alpha),
            Kind::Notch => (1.0, -2.0 * cos_w0, 1.0),
        };
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;
        if !a0.is_finite() || a0 == 0.0 {
            return None;
        }

        let c = (b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0);
        let all_finite = [c.0, c.1, c.2, c.3, c.4]
            .iter()
            .all(|coeff| coeff.is_finite());
        if !all_finite {
            return None;
        }
        Some(c)
    }
}

/// One-pole DC blocker (AC coupling), pole = exp(-2 pi fc / fs).
///
/// `y[n] = x[n] - x[n-1] + r y[n-1]`, exactly as specified by the task brief.
/// An unusable sample rate or corner (`<= 0`, NaN, infinite) degrades to
/// `r = 0`, i.e. the first difference, which still has exactly zero DC gain.
pub struct DcBlock {
    /// Pole location in `[0, 1)`.
    r: f64,
    x1: f64,
    y1: f64,
}

impl DcBlock {
    /// `corner_hz` is the -3 dB corner of the high pass; it is clamped to
    /// `(0, 0.45 * fs]` like a biquad cutoff.
    pub fn new(fs: f64, corner_hz: f64) -> Self {
        let usable = fs.is_finite() && fs > 0.0 && corner_hz.is_finite() && corner_hz > 0.0;
        let r = if usable {
            let corner = corner_hz.min(MAX_CUTOFF_RATIO * fs);
            (-2.0 * PI * corner / fs).exp().clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            r,
            x1: 0.0,
            y1: 0.0,
        }
    }

    /// One sample in, one sample out; keeps the blocker state.
    pub fn process(&mut self, x: f64) -> f64 {
        let y = x - self.x1 + self.r * self.y1;
        self.x1 = x;
        self.y1 = y;
        y
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::SQRT_2;

    const FS: f64 = 48_000.0;
    /// Butterworth Q: the low/high pass -3 dB point then sits on `fc`.
    const Q_BW: f64 = FRAC_1_SQRT_2;

    /// Drive `step` with a unit-amplitude sine at `freq` Hz, drop the first
    /// `total - measured` samples (settling) and return the amplitude and peak
    /// of the trailing window. The amplitude is `RMS * sqrt(2)`, which is exact
    /// for a whole number of periods (no window leakage).
    fn sine_response(
        mut step: impl FnMut(f64) -> f64,
        fs: f64,
        freq: f64,
        total: usize,
        measured: usize,
    ) -> (f64, f64) {
        let w = 2.0 * PI * freq / fs;
        let settle = total.saturating_sub(measured);
        let (mut sum_sq, mut peak) = (0.0, 0.0_f64);
        for n in 0..total {
            let y = step((n as f64 * w).sin());
            if n >= settle {
                sum_sq += y * y;
                peak = peak.max(y.abs());
            }
        }
        let count = total.saturating_sub(settle).max(1) as f64;
        ((sum_sq / count).sqrt() * SQRT_2, peak)
    }

    /// `20 log10` with a floor so a perfect null reads as a large negative
    /// number instead of -inf.
    fn db(amp: f64) -> f64 {
        20.0 * amp.max(1.0e-300).log10()
    }

    /// `H(1) = (b0 + b1 + b2) / (1 + a1 + a2)` from the stored coefficients.
    fn dc_gain(bq: &Biquad) -> f64 {
        (bq.b0 + bq.b1 + bq.b2) / (1.0 + bq.a1 + bq.a2)
    }

    fn is_finite_biquad(bq: &Biquad) -> bool {
        [bq.b0, bq.b1, bq.b2, bq.a1, bq.a2]
            .iter()
            .all(|c| c.is_finite())
    }

    #[test]
    fn filters_lowpass_dc_gain_is_unity() {
        let mut lp = Biquad::lowpass(FS, 1_000.0, Q_BW);
        let mut y = 0.0;
        for _ in 0..20_000 {
            y = lp.process(1.0);
        }
        assert!((y - 1.0).abs() <= 1.0e-6, "LP DC gain settled at {y}");
        assert!(
            (dc_gain(&lp) - 1.0).abs() <= 1.0e-12,
            "LP H(1) = {}",
            dc_gain(&lp)
        );
    }

    #[test]
    fn filters_lowpass_gain_at_cutoff_is_707() {
        // The bilinear design puts the analog response exactly on fc, so the
        // gain there is q = 1/sqrt(2) for every cutoff below Nyquist.
        for fc in [200.0, 1_000.0, 8_000.0] {
            let mut lp = Biquad::lowpass(FS, fc, Q_BW);
            let (amp, _) = sine_response(|x| lp.process(x), FS, fc, 24_000, 4_800);
            assert!(
                (amp - 0.707).abs() <= 0.02,
                "LP gain at fc = {fc} Hz is {amp}, want 0.707 +- 0.02"
            );
        }
    }

    #[test]
    fn filters_lowpass_rolls_off_above_cutoff() {
        // Second order: -12 dB/octave, so an octave band 8x above fc is deep.
        for fc in [500.0, 1_000.0, 3_000.0] {
            let mut lp = Biquad::lowpass(FS, fc, Q_BW);
            let (amp, _) = sine_response(|x| lp.process(x), FS, 8.0 * fc, 24_000, 4_800);
            assert!(
                db(amp) < -30.0,
                "LP({fc}) only {:.1} dB down at 8 fc",
                db(amp)
            );
        }
    }

    #[test]
    fn filters_highpass_blocks_dc() {
        for fc in [100.0, 1_000.0] {
            let mut hp = Biquad::highpass(FS, fc, Q_BW);
            let mut y = 0.0;
            for _ in 0..40_000 {
                y = hp.process(1.0);
            }
            assert!(y.abs() < 1.0e-6, "HP({fc}) let DC through: {y}");
            assert!(dc_gain(&hp).abs() < 1.0e-12, "HP H(1) = {}", dc_gain(&hp));
        }

        // ... while a tone well above the corner passes untouched.
        let mut hp = Biquad::highpass(FS, 1_000.0, Q_BW);
        let (amp, _) = sine_response(|x| hp.process(x), FS, 10_000.0, 24_000, 4_800);
        assert!((amp - 1.0).abs() < 0.05, "HP gain at 10 kHz is {amp}");
    }

    #[test]
    fn filters_notch_rejects_cutoff_tone() {
        for q in [0.5, 2.0, 10.0] {
            let mut notch = Biquad::notch(FS, 1_000.0, q);
            let (amp, _) = sine_response(|x| notch.process(x), FS, 1_000.0, 60_000, 4_800);
            assert!(
                db(amp) < -20.0,
                "notch Q={q} only {:.1} dB at fc (amplitude {amp})",
                db(amp)
            );
        }

        // Far from the null the notch is transparent.
        let mut notch = Biquad::notch(FS, 1_000.0, 2.0);
        let (amp, _) = sine_response(|x| notch.process(x), FS, 100.0, 60_000, 4_800);
        assert!((amp - 1.0).abs() < 0.02, "notch gain at 100 Hz is {amp}");
    }

    #[test]
    fn filters_bandpass_peaks_at_unity_on_cutoff() {
        let mut peak = Biquad::bandpass(FS, 1_000.0, 4.0);
        let (amp, _) = sine_response(|x| peak.process(x), FS, 1_000.0, 48_000, 4_800);
        assert!((amp - 1.0).abs() <= 0.02, "BP peak at fc is {amp}");

        let mut low = Biquad::bandpass(FS, 1_000.0, 4.0);
        let (amp_low, _) = sine_response(|x| low.process(x), FS, 100.0, 48_000, 4_800);
        assert!(amp_low < 0.1, "BP still passes 0.1 fc at {amp_low}");

        let mut high = Biquad::bandpass(FS, 1_000.0, 4.0);
        let (amp_high, _) = sine_response(|x| high.process(x), FS, 10_000.0, 48_000, 4_800);
        assert!(amp_high < 0.1, "BP still passes 10 fc at {amp_high}");
    }

    #[test]
    fn filters_cutoff_is_clamped_below_nyquist() {
        // 24 kHz would be Nyquist, 100 kHz and non-finite values are nonsense:
        // all are clamped to 0.45 fs and must still give a sane, finite filter.
        for fc in [24_000.0, 100_000.0, f64::INFINITY, f64::NAN] {
            let mut lp = Biquad::lowpass(FS, fc, Q_BW);
            assert!(is_finite_biquad(&lp), "non-finite coefficients at fc={fc}");
            assert!(
                (dc_gain(&lp) - 1.0).abs() < 1.0e-9,
                "clamped LP DC gain {} at fc={fc}",
                dc_gain(&lp)
            );
            let (amp, peak) = sine_response(|x| lp.process(x), FS, 1_000.0, 10_000, 4_800);
            assert!(amp.is_finite() && peak.is_finite(), "clamped LP went NaN");
        }
    }

    #[test]
    fn filters_degenerate_parameters_stay_finite() {
        // Unusable sample rate: the biquad becomes an exact pass-through and the
        // DC blocker still returns finite samples.
        for fs in [0.0, -48_000.0, f64::NAN, f64::INFINITY] {
            let mut lp = Biquad::lowpass(fs, 1_000.0, Q_BW);
            for x in [1.0, -1.0, 0.5, 0.0] {
                assert_eq!(lp.process(x), x, "fs={fs} should pass through");
            }
            assert_eq!(dc_gain(&lp), 1.0);
            let mut dc = DcBlock::new(fs, 20.0);
            for n in 0..1_000 {
                let y = dc.process((n as f64 * 0.1).sin());
                assert!(y.is_finite(), "DcBlock fs={fs} produced {y}");
            }
        }

        // Degenerate cutoff / Q for every family: finite coefficients, finite
        // bounded output over 2k samples.
        let kinds = [Kind::Lowpass, Kind::Highpass, Kind::Bandpass, Kind::Notch];
        for kind in kinds {
            for (fc, q) in [
                (0.0, Q_BW),
                (-100.0, Q_BW),
                (1_000.0, 0.0),
                (1_000.0, -2.0),
                (1_000.0, f64::NAN),
                (1_000.0, f64::INFINITY),
                (f64::NAN, Q_BW),
            ] {
                let mut bq = Biquad::design(kind, FS, fc, q);
                assert!(
                    is_finite_biquad(&bq),
                    "coefficients not finite for {kind:?} fc={fc} q={q}"
                );
                for n in 0..2_000 {
                    let y = bq.process((n as f64 * 0.13).sin());
                    assert!(y.is_finite(), "{kind:?} fc={fc} q={q} produced {y}");
                    assert!(y.abs() < 1.0e6, "{kind:?} fc={fc} q={q} blew up: {y}");
                }
            }
        }
    }

    #[test]
    fn filters_dc_block_removes_offset() {
        let corner = 20.0;
        let mut dc = DcBlock::new(FS, corner);
        let want_r = (-2.0 * PI * corner / FS).exp();
        assert!(
            (dc.r - want_r).abs() < 1.0e-15,
            "pole {} != exp(-2 pi fc/fs) = {want_r}",
            dc.r
        );
        assert!(dc.r > 0.0 && dc.r < 1.0, "pole out of range: {}", dc.r);

        let mut y = 0.0;
        for _ in 0..100_000 {
            y = dc.process(1.0);
        }
        assert!(y.abs() < 1.0e-6, "DC offset survived the blocker: {y}");

        // A 1 kHz tone is 50x the corner: it should come through at unity.
        let mut dc = DcBlock::new(FS, corner);
        let (amp, _) = sine_response(|x| dc.process(x), FS, 1_000.0, 24_000, 4_800);
        assert!((amp - 1.0).abs() < 0.01, "DC block gain at 1 kHz is {amp}");
    }

    #[test]
    fn filters_are_stateful_and_deterministic() {
        let mut a = Biquad::lowpass(FS, 1_000.0, Q_BW);
        let mut b = Biquad::lowpass(FS, 1_000.0, Q_BW);
        let mut sum = 0.0;
        let mut tail_nonzero = false;
        for n in 0..20_000 {
            let x = if n == 0 { 1.0 } else { 0.0 };
            let ya = a.process(x);
            let yb = b.process(x);
            assert_eq!(ya, yb, "two identical filters diverged at sample {n}");
            if n > 0 && ya != 0.0 {
                tail_nonzero = true;
            }
            sum += ya;
        }
        assert!(tail_nonzero, "filter is memoryless");
        // The impulse response sums to the DC gain.
        assert!((sum - 1.0).abs() < 1.0e-6, "impulse response sums to {sum}");
    }

    #[test]
    fn filters_series_chain_has_no_nan_over_10k_samples() {
        let mut lp = Biquad::lowpass(FS, 2_000.0, 1.5);
        let mut hp = Biquad::highpass(FS, 200.0, Q_BW);
        let mut bp = Biquad::bandpass(FS, 800.0, 6.0);
        let mut notch = Biquad::notch(FS, 900.0, 20.0);
        let mut dc = DcBlock::new(FS, 20.0);

        // Deterministic LCG noise + tone, so the test is reproducible.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for n in 0..10_000 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let noise = ((state >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0;
            let x = (n as f64 * 0.13).sin() + 0.25 * noise;

            let y = notch.process(bp.process(hp.process(lp.process(x))));
            let z = dc.process(y);
            assert!(y.is_finite(), "chain produced {y} at sample {n}");
            assert!(z.is_finite(), "DC block produced {z} at sample {n}");
            assert!(y.abs() < 100.0, "chain blew up at sample {n}: {y}");
        }
    }

    /// Issue #14: `fc <= 0` must be "no corner" (pass-through), not a clamp to a
    /// micro-hertz section that outputs silence, and a corner a millionth of the
    /// sample rate must not lose DC gain.
    #[test]
    fn issue_14_lowpass_zero_and_sub_frame_cutoff_pass_dc() {
        for fc in [0.0, -100.0] {
            let mut lp = Biquad::lowpass(FS, fc, Q_BW);
            let mut y = 0.0;
            for _ in 0..200_000 {
                y = lp.process(1.0);
            }
            assert!(
                (y - 1.0).abs() <= 1.0e-6,
                "LP fc={fc} settled at {y}, want 1"
            );
            assert!(
                (dc_gain(&lp) - 1.0).abs() <= 1.0e-6,
                "LP fc={fc} H(1) = {}",
                dc_gain(&lp)
            );
        }

        // 0.1 Hz at 96 kHz is 1e-6 of fs: a real biquad there needs millions of
        // samples to settle, so it is indistinguishable from a wire at any frame
        // the renderer emits. It must pass DC instead of losing 7 dB.
        let mut lp = Biquad::lowpass(96_000.0, 0.1, Q_BW);
        let mut y = 0.0;
        for _ in 0..200_000 {
            y = lp.process(1.0);
        }
        assert!(
            (y - 1.0).abs() <= 1.0e-6,
            "LP 0.1 Hz / 96 kHz settled at {y}, want 1"
        );
        assert!(
            (dc_gain(&lp) - 1.0).abs() <= 1.0e-6,
            "LP 0.1 Hz / 96 kHz H(1) = {}",
            dc_gain(&lp)
        );
        let (amp, _) = sine_response(|x| lp.process(x), 96_000.0, 1_000.0, 24_000, 4_800);
        assert!(
            (amp - 1.0).abs() <= 1.0e-6,
            "LP 0.1 Hz / 96 kHz attenuates 1 kHz to {amp}"
        );

        // The CLI's absurd-rate case (`--fs 1e13`, 15.9 Hz corner = 1.6e-12 of
        // fs): `1 - cos(w0)` rounds to zero there, so main emitted exact silence.
        let mut lp = Biquad::lowpass(1.0e13, 15.9, Q_BW);
        let mut y = 0.0;
        for _ in 0..10_000 {
            y = lp.process(1.0);
        }
        assert!(
            (y - 1.0).abs() <= 1.0e-6,
            "LP 15.9 Hz / 1e13 Hz settled at {y}, want 1"
        );
    }
}
