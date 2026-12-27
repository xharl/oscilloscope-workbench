//! Real-scope calibration harness.
//!
//! Implements the M6 protocol of `docs/calibration.md` §1: generate the calibration
//! patterns, measure a captured stereo XY signal (`left = X`, `right = Y`), and re-fit a
//! [`ScopeProfile`] from the measurements. With no scope on the host the acceptance is a
//! simulator round trip: render the patterns through [`crate::ScopeSim`] with a perturbed
//! profile, measure the capture, and recover the perturbation (see `tasks/calib-scope.md`).
//!
//! # Metric conventions
//!
//! Each field is a plain number in the unit the profile uses, so [`fit_profile`] is a
//! direct inverse and the numbers can be compared with `tests/data/numbers.json` (the
//! oracle) and with `selftest.rs` (the same estimators):
//!
//! | field | unit | estimator |
//! |---|---|---|
//! | `axis_gain_ratio` | Y/X | `sqrt(var Y / var X)` of the mean-removed capture |
//! | `phase_deg` | degrees, **+ = Y lags X** | quadrature phase `asin(cov(X,Y)/(sigma_x sigma_y))` — the correlation of the two channels is the sine of the angle between them, so it is independent of their gains (for equal gains it equals the eigen-ratio form `acos(2*sqrt(l1*l2)/(l1+l2))` of `selftest::case_skew`, i.e. numbers.json `skew_1sample`) |
//! | `minor_major` | 0..1 | `sqrt(l2/l1)`, the axis ratio of the covariance ellipse (axis-aligned ⇒ gain mismatch, rotated ⇒ phase) |
//! | `droop` | fraction of the level, negative = sag | `exp(slope * 0.25 s) - 1`, `slope` from the OLS fit of `ln|x|` over the hold (protocol #5's 0.25 s hold) |
//! | `lsb_step` | fraction of the ±1 full-scale span | robust mode of the non-zero sample-to-sample steps of a ramp, halved: 1/65536 for 16 bits = numbers.json `quant["16"].lsb_frac` |
//! | `noise_rms` | signal units | residual against the pattern model (circle: radial distance from the fitted ellipse; static and square: consecutive-difference RMS on the settled tail; ramp: jitter inside a code tread) |
//! | `overshoot` | fraction of the step | `(peak - final) / (final - initial)` on the step edge — the control-theory definition; `selftest::case_step` reports the same 0.071 for the 20 kHz low-pass |
//! | `dc_after_025s` | signal level | signed mean of the level channel over the last 5 ms of the capture |
//!
//! `measure` computes the metrics that its pattern can expose and leaves the others at
//! [`CaptureMetrics::default`] (the 16-bit reference), so a capture never invents a number
//! it did not see. It never panics: an empty, short or non-finite capture returns the
//! default metrics.
//!
//! # What a pattern is
//!
//! Patterns are closed frames wherever the protocol allows it (`Frame`'s seam is a real
//! path segment): the circle and Lissajous patterns use the nearest *integer* number of
//! cycles per frame, so their nominal frequency is exact only when `n = fs / f`
//! (1 kHz at 48 kHz is `n = 480`). `Square`, `Sawtooth` and the static holds are not
//! closed by nature.
//!
//! # Limits of a one-capture fit
//!
//! `fit_profile` recovers what the metrics carry and nothing else: skew from the ellipse
//! phase at the protocol's 1 kHz reference, gain from the axis ratio, AC coupling from the
//! hold's sag, the quantiser from the ramp's step, the bandwidth from the step overshoot,
//! noise from the residual. `Reconstruction`/`zoh_os` (ZOH droop needs a level sweep) and
//! the display fields (phosphor, spot, exposure, raster) are not visible in a stereo
//! capture and keep the `ideal_dc` defaults.

use std::f64::consts::PI;

use owb_core::frame::Frame;

use crate::profile::{Coupling, ScopeProfile};

/// The M6 protocol's phase reference for the skew fit (`docs/calibration.md` #1, numbers.json
/// `skew_1sample` at 1 kHz).
const SKEW_REF_HZ: f64 = 1000.0;
/// Length of the static-line hold (protocol #5): a DC path keeps the level, an AC path sags.
const HOLD_S: f64 = 0.25;
/// Length of the "end of the hold" / "settled level" window.
const WINDOW_S: f64 = 0.005;
/// Length of the settled window the noise estimate reads (capped at a quarter of the
/// capture so a short frame still has a flat stretch to look at).
const NOISE_S: f64 = 0.05;
/// Shortest capture `measure` will read (sample pairs).
const MIN_SAMPLES: usize = 8;
/// A 2nd-order Butterworth's step overshoot, `exp(-pi)`: the analog floor of the model's
/// deflection amplifier (`analog::Biquad::lowpass`, Q = 1/sqrt(2)).
const BUTTERWORTH_OVERSHOOT: f64 = 0.043_213_6;
/// Quadratic bilinear-warping coefficient of the chain's *digital* step overshoot,
/// `O(fc/fs) = BUTTERWORTH_OVERSHOOT + WARPING_COEFF * (fc/fs)^2`. Measured on the chain's
/// own low-pass by least squares over `fc/fs` in [0.02, 0.25]; inverting it recovers a
/// corner to within ±10 % for `fc/fs` in [0.005, 0.21]. Bilinear warping is `tan(w/2)`
/// shaped, i.e. quadratic to first order, which is why the model fits.
const WARPING_COEFF: f64 = 0.649;
/// A sag of more than this fraction over the 0.25 s hold means the path is AC coupled
/// (a DC-coupled scope sags by well under 1 %; 10 % is a corner of 0.07 Hz).
const AC_DROOP: f64 = -0.1;

/// The protocol patterns of `docs/calibration.md` §1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalPattern {
    /// Pattern 1/3/7: 1 kHz circle (`X = cos`, `Y = sin` — the numbers.json
    /// `skew_1sample` quadrature), one full cycle per frame at `n = fs / 1 kHz`.
    Circle1k,
    /// Pattern 2: 1:2 Lissajous.
    Lissajous12,
    /// Pattern 2: 2:3 Lissajous.
    Lissajous23,
    /// Pattern 2: 3:4 Lissajous.
    Lissajous34,
    /// Pattern 4: square / step across the frame (first half low, second half high).
    Square,
    /// Pattern 6: 100-step staircase ramp (mid-tread, 1 % of full scale per tread).
    Stair100,
    /// Pattern 5: static horizontal line — the beam parked at X = 0.5, Y = 0.
    ///
    /// The hold has to sit at a non-zero level: a parked beam at (0, 0) is
    /// indistinguishable from silence, and only a level can sag. `selftest::case_static`
    /// probes the same 0.5.
    StaticH,
    /// Pattern 5: static diagonal (X = Y = 0.5 hold).
    StaticV,
    /// Pattern 5: frame-rate sawtooth (X ramp -1 → +1, Y = 0; the flyback is the seam).
    Sawtooth,
    /// Pattern 3: circle at 100 Hz.
    Circle100,
    /// Pattern 3: circle at 5 kHz.
    Circle5k,
    /// Pattern 3: circle at 10 kHz.
    Circle10k,
}

impl CalPattern {
    /// Every pattern, in the order of `docs/calibration.md` §1.
    pub const ALL: [CalPattern; 12] = [
        CalPattern::Circle1k,
        CalPattern::Lissajous12,
        CalPattern::Lissajous23,
        CalPattern::Lissajous34,
        CalPattern::Square,
        CalPattern::Stair100,
        CalPattern::StaticH,
        CalPattern::StaticV,
        CalPattern::Sawtooth,
        CalPattern::Circle100,
        CalPattern::Circle5k,
        CalPattern::Circle10k,
    ];
}

/// One frame of `kind` with `n` samples at `fs` Hz (XY in `[-1, 1]`).
///
/// `n = 0` yields an empty frame; a non-finite or non-positive `fs` is read as 48 kHz (the
/// cycle count would otherwise be meaningless). Never panics.
pub fn pattern(kind: CalPattern, n: u32, fs: f64) -> Frame {
    let m = n as usize;
    let fs = sane_rate(fs);
    let mut xy = Vec::with_capacity(2 * m);
    for i in 0..m {
        let (x, y) = pattern_sample(kind, i, m, fs);
        xy.push(x as f32);
        xy.push(y as f32);
    }
    Frame::from_xy(0, n, xy)
}

/// Stable name of a pattern (used in result files / CLI output).
pub fn pattern_name(kind: CalPattern) -> &'static str {
    match kind {
        CalPattern::Circle1k => "circle-1k",
        CalPattern::Lissajous12 => "lissajous-1-2",
        CalPattern::Lissajous23 => "lissajous-2-3",
        CalPattern::Lissajous34 => "lissajous-3-4",
        CalPattern::Square => "square",
        CalPattern::Stair100 => "stair-100",
        CalPattern::StaticH => "static-h",
        CalPattern::StaticV => "static-v",
        CalPattern::Sawtooth => "sawtooth",
        CalPattern::Circle100 => "circle-100",
        CalPattern::Circle5k => "circle-5k",
        CalPattern::Circle10k => "circle-10k",
    }
}

/// Metrics measured on a capture (see the module docs for each estimator).
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureMetrics {
    pub axis_gain_ratio: f64,
    pub phase_deg: f64,
    pub minor_major: f64,
    pub droop: f64,
    pub lsb_step: f64,
    pub noise_rms: f64,
    pub overshoot: f64,
    pub dc_after_025s: f64,
}

impl Default for CaptureMetrics {
    fn default() -> Self {
        Self {
            axis_gain_ratio: 1.0,
            phase_deg: 0.0,
            minor_major: 1.0,
            droop: 0.0,
            lsb_step: 1.0 / 65536.0,
            noise_rms: 0.0,
            overshoot: 0.0,
            dc_after_025s: 1.0,
        }
    }
}

/// Measure `capture` (interleaved L,R = X,Y f32 samples) recorded for `kind` at `fs`.
/// Never panics: an empty/short/non-finite capture returns the default metrics.
pub fn measure(kind: CalPattern, capture: &[f32], fs: f64) -> CaptureMetrics {
    let mut m = CaptureMetrics::default();
    let n = capture.len() / 2;
    if n < MIN_SAMPLES || !(fs.is_finite() && fs > 0.0) {
        return m;
    }
    // A non-finite sample is a transport fault, not a big number: no metric of the capture
    // is trustworthy any more (the chain reads it as silence; see `analog.rs` issue #10).
    if capture.iter().any(|v| !v.is_finite()) {
        return m;
    }
    let x: Vec<f64> = (0..n).map(|i| f64::from(capture[2 * i])).collect();
    let y: Vec<f64> = (0..n).map(|i| f64::from(capture[2 * i + 1])).collect();

    match kind {
        CalPattern::Circle1k
        | CalPattern::Circle100
        | CalPattern::Circle5k
        | CalPattern::Circle10k
        | CalPattern::Lissajous12
        | CalPattern::Lissajous23
        | CalPattern::Lissajous34 => {
            let (minor_major, phase_deg, axis_gain_ratio) = ellipse(&x, &y);
            m.minor_major = minor_major;
            m.phase_deg = phase_deg;
            m.axis_gain_ratio = axis_gain_ratio;
            m.noise_rms = ellipse_residual_rms(&x, &y);
        }
        CalPattern::Square => {
            m.overshoot = step_overshoot(&x);
            m.noise_rms = settled_noise(&x, fs);
        }
        CalPattern::Sawtooth | CalPattern::Stair100 => {
            // `lsb_step` is a fraction of the full-scale span (±1 = 2 units).
            m.lsb_step = modal_step(&x) / 2.0;
            m.noise_rms = tread_noise(&x);
        }
        CalPattern::StaticH | CalPattern::StaticV => {
            let level = level_channel(&x, &y);
            m.dc_after_025s = tail_mean(level, fs);
            m.droop = droop_from_decay(level, fs);
            m.noise_rms = settled_noise(level, fs);
        }
    }
    m
}

/// Re-fit a [`ScopeProfile`] from measured metrics at `fs`; every number clamped, never
/// NaN (see `docs/calibration.md` and `tests/data/numbers.json`).
///
/// `fs` is the *device* rate the frame stream runs at, i.e. the unit of `skew_samples`
/// (not the chain's oversampled `fs_eff`). The display fields (phosphor, spot, exposure,
/// raster) and the reconstruction mode are not measurable from a stereo capture and keep
/// their `ideal_dc` values.
pub fn fit_profile(m: &CaptureMetrics, fs: f64) -> ScopeProfile {
    let fs = if fs.is_finite() && fs > 0.0 {
        fs.clamp(8_000.0, 768_000.0)
    } else {
        48_000.0
    };
    let mut p = ScopeProfile::ideal_dc();
    p.name = "calib-fit".into();
    p.fs = fs;

    // Skew: the protocol's 1 kHz circle, in samples at `fs` (positive = Y lags X).
    let phase_deg = finite_or(m.phase_deg, 0.0).clamp(-90.0, 90.0);
    let per_sample_rad = std::f64::consts::TAU * SKEW_REF_HZ / fs;
    p.skew_samples = (phase_deg.to_radians() / per_sample_rad).clamp(-64.0, 64.0);

    p.gain_ratio = finite_or(m.axis_gain_ratio, 1.0).clamp(0.5, 2.0);

    // AC coupling: a level that is gone by the end of the 0.25 s hold.
    let droop = finite_or(m.droop, 0.0).clamp(-1.0, 1.0);
    p.coupling = if droop <= AC_DROOP {
        Coupling::HighPass {
            corner_hz: corner_from_droop(droop, fs),
        }
    } else {
        Coupling::Dc
    };

    let corner = amp_lp_from_overshoot(finite_or(m.overshoot, 0.0), fs);
    p.amp_lp_x_hz = corner;
    p.amp_lp_y_hz = corner;

    let lsb = finite_or(m.lsb_step, 1.0 / 65536.0).clamp(f64::powi(2.0, -24), 1.0);
    p.quant_bits = bits_from_lsb(lsb);

    p.noise_rms = finite_or(m.noise_rms, 0.0).clamp(0.0, 0.1);
    p
}

// ---------------------------------------------------------------- pattern generation

fn sane_rate(fs: f64) -> f64 {
    if fs.is_finite() && fs > 0.0 {
        fs
    } else {
        48_000.0
    }
}

fn pattern_sample(kind: CalPattern, i: usize, m: usize, fs: f64) -> (f64, f64) {
    let s = if m > 0 { i as f64 / m as f64 } else { 0.0 };
    match kind {
        CalPattern::Circle1k => circle(s, cycles(1_000.0, m, fs)),
        CalPattern::Circle100 => circle(s, cycles(100.0, m, fs)),
        CalPattern::Circle5k => circle(s, cycles(5_000.0, m, fs)),
        CalPattern::Circle10k => circle(s, cycles(10_000.0, m, fs)),
        CalPattern::Lissajous12 => lissajous(s, 1.0, 2.0, cycles(1_000.0, m, fs), m),
        CalPattern::Lissajous23 => lissajous(s, 2.0, 3.0, cycles(1_000.0, m, fs), m),
        CalPattern::Lissajous34 => lissajous(s, 3.0, 4.0, cycles(1_000.0, m, fs), m),
        CalPattern::Square => (if i < m / 2 { -1.0 } else { 1.0 }, 0.0),
        CalPattern::Stair100 => (stair_level(i, m), 0.0),
        CalPattern::Sawtooth => {
            let x = if m > 1 {
                2.0 * i as f64 / (m as f64 - 1.0) - 1.0
            } else {
                -1.0
            };
            (x, 0.0)
        }
        CalPattern::StaticH => (0.5, 0.0),
        CalPattern::StaticV => (0.5, 0.5),
    }
}

/// Cycles of `f_nom` that fit a closed frame of `m` samples at `fs`: the nearest integer,
/// at least one, never at or above Nyquist.
fn cycles(f_nom: f64, m: usize, fs: f64) -> f64 {
    if m < 2 {
        return 1.0;
    }
    let c = (f_nom * m as f64 / fs).round().max(1.0);
    c.min((m as f64 / 2.0).max(1.0))
}

fn circle(s: f64, c: f64) -> (f64, f64) {
    let th = std::f64::consts::TAU * c * s;
    (th.cos(), th.sin())
}

fn lissajous(s: f64, a: f64, b: f64, base: f64, m: usize) -> (f64, f64) {
    let cap = (m as f64 / 2.0).max(1.0);
    let cx = (base * a).min(cap);
    let cy = (base * b).min(cap);
    (circle(s, cx).0, circle(s, cy).1)
}

/// Mid-tread 100-level staircase over [-0.5, 0.5]: 1 % of full scale per tread.
fn stair_level(i: usize, m: usize) -> f64 {
    if m == 0 {
        return -0.5;
    }
    let treads = m.min(100);
    let k = (i * treads / m).min(treads - 1);
    -0.5 + (k as f64 + 0.5) / treads as f64
}

// ---------------------------------------------------------------- measurement helpers

fn finite_or(v: f64, fallback: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

fn mean(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.iter().sum::<f64>() / v.len() as f64
}

fn median(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s: Vec<f64> = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    s[s.len() / 2]
}

/// Covariance ellipse of the XY capture: `(minor/major, phase_deg, gain ratio)`.
///
/// `l1`, `l2` are the eigenvalues of the covariance matrix and `minor_major = sqrt(l2/l1)`
/// is the on-screen axis ratio: an axis-aligned ellipse is a gain mismatch, a rotated one a
/// phase error (the split `docs/calibration.md` §1 pattern 1 asks for).
///
/// The phase comes from the *correlation* `rho = cov(X,Y)/(sigma_x sigma_y) = sin(delta)`,
/// which is the sine of the angle between the channels and therefore independent of their
/// gains: a 5 % gain mismatch must not read as 2.8 deg of skew the way the eigen-ratio form
/// does. With equal gains `rho` and `sqrt(l2/l1)` carry the same angle, so the numbers line
/// up with numbers.json `skew_1sample` (a 7.5 deg lag: `sqrt(l2/l1)` = 0.877). The sign is
/// the protocol's: `X = cos`, `Y = sin(theta - delta)` has `cov < 0` and Y *lags*, so a lag
/// is positive. |delta| is read up to 90 deg, the protocol's range (one sample at 10 kHz and
/// 44.1 kHz is 82 deg).
fn ellipse(x: &[f64], y: &[f64]) -> (f64, f64, f64) {
    let n = x.len() as f64;
    let (mx, my) = (mean(x), mean(y));
    let (mut cxx, mut cyy, mut cxy) = (0.0, 0.0, 0.0);
    for i in 0..x.len() {
        let dx = x[i] - mx;
        let dy = y[i] - my;
        cxx += dx * dx;
        cyy += dy * dy;
        cxy += dx * dy;
    }
    cxx /= n;
    cyy /= n;
    cxy /= n;

    let tr = cxx + cyy;
    if !(tr > 0.0) || !tr.is_finite() {
        return (1.0, 0.0, 1.0);
    }
    let det = cxx * cyy - cxy * cxy;
    let disc = (tr * tr / 4.0 - det).max(0.0).sqrt();
    let l1 = tr / 2.0 + disc;
    let l2 = (tr / 2.0 - disc).max(0.0);
    let minor_major = if l1 > 0.0 {
        (l2 / l1).sqrt().clamp(0.0, 1.0)
    } else {
        1.0
    };
    let denom = (cxx * cyy).sqrt();
    let rho = if denom > 0.0 {
        (cxy / denom).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let phase_deg = -rho.asin().to_degrees();
    let axis_gain_ratio = if cxx > 0.0 {
        (cyy / cxx).sqrt().clamp(1e-3, 1e3)
    } else {
        1.0
    };
    (minor_major, phase_deg, axis_gain_ratio)
}

/// RMS radial deviation from the covariance ellipse (the trace's own thickness): the
/// residual against the pattern model, so isotropic noise of RMS `sigma` reads `~sigma`
/// whether or not the ellipse is axis-aligned.
fn ellipse_residual_rms(x: &[f64], y: &[f64]) -> f64 {
    let n = x.len() as f64;
    if n < 3.0 {
        return 0.0;
    }
    let (mx, my) = (mean(x), mean(y));
    let (mut cxx, mut cyy, mut cxy) = (0.0, 0.0, 0.0);
    for i in 0..x.len() {
        let dx = x[i] - mx;
        let dy = y[i] - my;
        cxx += dx * dx;
        cyy += dy * dy;
        cxy += dx * dy;
    }
    cxx /= n;
    cyy /= n;
    cxy /= n;
    if !(cxx > 0.0) || !(cyy > 0.0) {
        return 0.0;
    }
    // Principal axes of the covariance: the ellipse's own frame.
    let theta = 0.5 * (2.0 * cxy).atan2(cxx - cyy);
    let (st, ct) = theta.sin_cos();
    let (mut vp, mut vq) = (0.0, 0.0);
    for i in 0..x.len() {
        let dx = x[i] - mx;
        let dy = y[i] - my;
        let p = dx * ct + dy * st;
        let q = -dx * st + dy * ct;
        vp += p * p;
        vq += q * q;
    }
    vp /= n;
    vq /= n;
    if !(vp > 0.0) || !(vq > 0.0) {
        return 0.0;
    }
    // A full cycle has var = A^2/2 on each axis, so sqrt(2 var) is the axis length.
    let (ap, aq) = ((2.0 * vp).sqrt(), (2.0 * vq).sqrt());
    let mut acc = 0.0;
    for i in 0..x.len() {
        let dx = x[i] - mx;
        let dy = y[i] - my;
        let p = dx * ct + dy * st;
        let q = -dx * st + dy * ct;
        let rho = ((p / ap).powi(2) + (q / aq).powi(2)).sqrt();
        let r = (dx * dx + dy * dy).sqrt();
        let d = (rho - 1.0) * r;
        acc += d * d;
    }
    (acc / n).sqrt()
}

/// Step overshoot of the X capture, as a fraction of the step amplitude.
///
/// The edge is the first crossing of the mid level after the first 10 % of the frame, so
/// the filter's start-up transient (from rest) cannot be mistaken for it; the initial level
/// is the mean of the 10 % window before the edge, the final level the mean of the last
/// 10 %. `selftest::case_step` measures the same quantity (0.071 for a 20 kHz low-pass at
/// 96 kHz).
fn step_overshoot(x: &[f64]) -> f64 {
    let n = x.len();
    if n < 8 {
        return 0.0;
    }
    let q = (n / 4).max(1);
    let w = (n / 10).max(1);
    let v_low = median(&x[..q]);
    let v_high = median(&x[n - q..]);
    let step = v_high - v_low;
    if !step.is_finite() || step.abs() < 1e-9 {
        return 0.0;
    }
    let mid = 0.5 * (v_low + v_high);
    let up = step > 0.0;
    let start = w.min(n - 1);
    let mut edge = n;
    for i in start..n {
        if (up && x[i] >= mid) || (!up && x[i] <= mid) {
            edge = i;
            break;
        }
    }
    if edge >= n || edge == 0 {
        return 0.0;
    }
    let v0 = mean(&x[edge.saturating_sub(w)..edge]);
    let v_end = mean(&x[n - w..]);
    let span = v_end - v0;
    if !span.is_finite() || span.abs() < 1e-12 {
        return 0.0;
    }
    let peak = if up {
        x[edge..].iter().copied().fold(f64::MIN, f64::max)
    } else {
        x[edge..].iter().copied().fold(f64::MAX, f64::min)
    };
    ((peak - v_end) / span).clamp(0.0, 1.0)
}

/// Robust modal step of a ramp / staircase capture (in signal units).
///
/// Non-zero consecutive differences are collected (a jump larger than a quarter of the span
/// is the pattern's flyback, not a code step), the median picks the quantum and the mean of
/// the cluster within ±25 % of it removes the odd double step.
fn modal_step(x: &[f64]) -> f64 {
    let n = x.len();
    if n < 2 {
        return 0.0;
    }
    let (mut lo, mut hi) = (f64::MAX, f64::MIN);
    for &v in x {
        lo = lo.min(v);
        hi = hi.max(v);
    }
    let span = hi - lo;
    if !(span > 0.0) || !span.is_finite() {
        return 0.0;
    }
    let mut d: Vec<f64> = Vec::with_capacity(n - 1);
    for i in 1..n {
        let a = (x[i] - x[i - 1]).abs();
        if a > 0.0 && a <= 0.25 * span {
            d.push(a);
        }
    }
    if d.is_empty() {
        return 0.0;
    }
    let med = median(&d);
    if !(med > 0.0) {
        return 0.0;
    }
    let (mut acc, mut k) = (0.0, 0usize);
    for &v in &d {
        if v >= 0.75 * med && v <= 1.25 * med {
            acc += v;
            k += 1;
        }
    }
    if k == 0 {
        med
    } else {
        acc / k as f64
    }
}

/// RMS jitter *inside* a code tread (diffs well below the modal step): the noise a
/// staircase can show without confusing it with the quantiser's own steps.
fn tread_noise(x: &[f64]) -> f64 {
    let step = modal_step(x);
    if !(step > 0.0) {
        return 0.0;
    }
    let (mut acc, mut k) = (0.0, 0usize);
    for i in 1..x.len() {
        let a = (x[i] - x[i - 1]).abs();
        if a < 0.5 * step {
            acc += a * a;
            k += 1;
        }
    }
    if k == 0 {
        0.0
    } else {
        (acc / k as f64).sqrt() / std::f64::consts::SQRT_2
    }
}

/// The channel that carries the static level (the larger |mean|; ties go to X).
fn level_channel<'a>(x: &'a [f64], y: &'a [f64]) -> &'a [f64] {
    if mean(x).abs() >= mean(y).abs() {
        x
    } else {
        y
    }
}

fn window_len(n: usize, fs: f64) -> usize {
    let w = (WINDOW_S * fs).round().max(1.0) as usize;
    w.min(n).max(1)
}

/// Signed mean of the level over the last [`WINDOW_S`] of the capture.
fn tail_mean(v: &[f64], fs: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let w = window_len(v.len(), fs);
    mean(&v[v.len() - w..])
}

/// Noise of a settled level: the RMS of consecutive differences on the tail divided by
/// sqrt(2), which turns the pair variance back into a per-sample one and ignores any
/// residual slope (a decaying line, a slightly tilted plate).
///
/// The window is [`NOISE_S`] capped at a quarter of the capture: a whole frame of a square
/// would otherwise average across its edge.
fn settled_noise(v: &[f64], fs: f64) -> f64 {
    let n = v.len();
    if n < 3 {
        return 0.0;
    }
    let cap = (n / 4).max(2);
    let w = ((NOISE_S * fs).round().max(2.0) as usize).min(cap).min(n);
    let tail = &v[n - w..];
    let mut acc = 0.0;
    for i in 1..tail.len() {
        let d = tail[i] - tail[i - 1];
        acc += d * d;
    }
    let pairs = tail.len() - 1;
    if pairs == 0 {
        return 0.0;
    }
    let var = acc / pairs as f64;
    if var.is_finite() && var > 0.0 {
        (var / 2.0).sqrt()
    } else {
        0.0
    }
}

/// Fractional sag over the protocol's [`HOLD_S`] hold.
///
/// A one-pole DC blocker answers a step with `v(t) = V * exp(-t/tau)` (exactly geometric on
/// the sample grid: `r = exp(-2 pi fc / fs)` per sample), so the OLS slope of `ln|v|`
/// against the sample index is `-2 pi fc / fs` and `exp(slope * HOLD_S * fs)` is the
/// level's ratio across the hold. Extrapolating to the protocol's 0.25 s makes the metric
/// independent of how many frames the capture holds, and the inversion in
/// [`corner_from_droop`] is then exact instead of a two-point estimate.
fn droop_from_decay(v: &[f64], fs: f64) -> f64 {
    let n = v.len();
    if n < 2 {
        return 0.0;
    }
    let (mut sx, mut sy, mut sxx, mut sxy, mut k) = (0.0, 0.0, 0.0, 0.0, 0usize);
    for (i, &val) in v.iter().enumerate() {
        let a = val.abs();
        if a > 0.0 && a.is_finite() {
            let t = i as f64;
            let l = a.ln();
            sx += t;
            sy += l;
            sxx += t * t;
            sxy += t * l;
            k += 1;
        }
    }
    if k < 2 {
        return 0.0;
    }
    let kf = k as f64;
    let den = sxx - sx * sx / kf;
    if !(den > 0.0) {
        return 0.0;
    }
    let slope = (sxy - sx * sy / kf) / den;
    if !slope.is_finite() {
        return 0.0;
    }
    let ratio = (slope * HOLD_S * fs).exp();
    if !ratio.is_finite() {
        return 0.0;
    }
    (ratio - 1.0).clamp(-1.0, 1.0)
}

/// Corner of a one-pole high-pass whose level ratio over the [`HOLD_S`] hold is `1 + droop`:
/// `1 + droop = exp(-pi fc / 2)` (see [`droop_from_decay`]).
///
/// The hold resolves corners to about 18 Hz (`exp(-pi * fc / 2) = 1e-12`); a faster sag
/// saturates there, the smallest corner consistent with "the line is gone".
fn corner_from_droop(droop: f64, fs: f64) -> f64 {
    let ratio = (1.0 + droop).max(1e-12);
    let corner = -ratio.ln() / (PI / 2.0);
    corner.clamp(0.05, 0.45 * fs)
}

/// Deflection-amp corner implied by the step overshoot; `0.0` = transparent.
///
/// The chain's only filter is a 2nd-order Butterworth (`analog::Biquad::lowpass`, RBJ
/// cookbook, Q = 1/sqrt(2)), whose *analog* step overshoot is 4.32 % at any corner. What the
/// overshoot does encode is the bilinear warping of the digital design, which grows as
/// `(fc/fs)^2`; inverting it recovers the corner an analog prototype would need to show the
/// same number. An overshoot at or below the analog floor means the corner is too low for
/// the step probe to place (an analog front end shows 4.32 % at *any* corner — placing it
/// needs a rise time, which a one-capture fit does not have), and the fit reports
/// transparent rather than invent a corner.
fn amp_lp_from_overshoot(overshoot: f64, fs: f64) -> f64 {
    if !(overshoot > BUTTERWORTH_OVERSHOOT) {
        return 0.0;
    }
    let x = ((overshoot - BUTTERWORTH_OVERSHOOT) / WARPING_COEFF).sqrt();
    (x * fs).clamp(fs / 1000.0, fs / 4.0)
}

/// Quantiser bits implied by an `lsb_step` (a fraction of the ±1 span): `1/lsb` levels.
fn bits_from_lsb(lsb: f64) -> Option<u8> {
    let bits = (1.0 / lsb).log2().round();
    if (1.0..=24.0).contains(&bits) {
        Some(bits as u8)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS48: f64 = 48_000.0;
    const FS96: f64 = 96_000.0;

    /// The oracle (`tests/data/numbers.json`): the reference numbers in these tests come
    /// from it, not from here.
    ///
    /// Resolution is [`crate::selftest::oracle`]'s (issue #103): the CWD candidate, the
    /// manifest-dir candidate, the ancestors of the executable and finally the copy
    /// embedded at build time (issue #58). The local candidate walk this helper used to
    /// keep ended in a `panic!`, so a checkout or worktree without the file aborted the
    /// suite; now the only `Err` left is a *set* `OWB_NUMBERS_JSON` that cannot be read,
    /// which is a configuration error and is reported with its path.
    fn numbers() -> serde_json::Value {
        crate::selftest::oracle()
            .expect("selftest::oracle reads the embedded oracle when no file is reachable")
            .numbers
    }

    /// The same resolution proves the helper is a thin wrapper, not a second copy of the
    /// rules: the numbers must be exactly what `selftest::oracle` returns, embedded
    /// fallback included (issue #103).
    #[test]
    fn issue_103_numbers_resolve_through_selftest_oracle() {
        let oracle = crate::selftest::oracle()
            .expect("selftest::oracle never fails without an OWB_NUMBERS_JSON override");
        let numbers = numbers();
        assert_eq!(numbers, oracle.numbers);
        assert!(
            numbers.get("skew_1sample").is_some(),
            "the oracle carries the skew_1sample block these tests read"
        );
    }

    fn num(v: &serde_json::Value) -> f64 {
        v.as_f64().expect("numbers.json entry is a number")
    }

    /// A profile at `fs` with the raster shrunk: the beam is not part of the chain, and a
    /// 1024-point phosphor per case only costs memory.
    fn prof(fs: f64) -> ScopeProfile {
        let mut p = ScopeProfile::ideal_dc();
        p.fs = fs;
        p.res = 64;
        p
    }

    /// One frame of `kind` through the chain, flattened to interleaved f32 (the capture
    /// format). Returns the capture and the chain's rate (the time base of the samples).
    fn capture(kind: CalPattern, n: u32, p: &ScopeProfile) -> (Vec<f32>, f64) {
        let mut sim = crate::ScopeSim::new(p);
        let out = sim.chain.process(&pattern(kind, n, p.fs));
        (out.xy.iter().map(|&v| v as f32).collect(), out.fs)
    }

    /// `frames` consecutive frames of `kind` (the chain's state carries across frames, so a
    /// hold longer than one frame keeps its filter history).
    fn capture_frames(kind: CalPattern, n: u32, frames: u32, p: &ScopeProfile) -> (Vec<f32>, f64) {
        let mut sim = crate::ScopeSim::new(p);
        let mut buf: Vec<f32> = Vec::with_capacity(2 * n as usize * frames as usize);
        for k in 0..frames as u64 {
            let mut frame = pattern(kind, n, p.fs);
            frame.index = k;
            let out = sim.chain.process(&frame);
            buf.extend(out.xy.iter().map(|&v| v as f32));
        }
        (buf, sim.chain.fs_eff())
    }

    #[test]
    fn pattern_circle_1k_is_a_unit_circle() {
        let f = pattern(CalPattern::Circle1k, 800, FS48);
        assert_eq!(f.n, 800);
        assert_eq!(f.xy.len(), 1600);
        let mut worst: f64 = 0.0;
        for i in 0..f.n as usize {
            let x = f64::from(f.x(i));
            let y = f64::from(f.y(i));
            worst = worst.max((x * x + y * y - 1.0).abs());
        }
        assert!(worst < 1e-6, "max |x^2+y^2-1| = {worst:e}");
        // The frame is closed: the seam is a normal path step, not a jump.
        let step = ((f64::from(f.x(1)) - f64::from(f.x(0))).powi(2)
            + (f64::from(f.y(1)) - f64::from(f.y(0))).powi(2))
        .sqrt();
        assert!(
            f.seam_jump() <= 1.2 * step,
            "seam {} vs step {step}",
            f.seam_jump()
        );
    }

    #[test]
    fn every_pattern_is_finite_bounded_and_named() {
        let mut names: Vec<&'static str> = Vec::new();
        for kind in CalPattern::ALL {
            let name = pattern_name(kind);
            assert!(!name.is_empty());
            assert!(!names.contains(&name), "duplicate name {name}");
            names.push(name);

            let f = pattern(kind, 480, FS48);
            assert_eq!(f.n, 480);
            for (i, v) in f.xy.iter().enumerate() {
                assert!(v.is_finite(), "{name}: sample {i} is not finite");
                assert!(v.abs() <= 1.0, "{name}: sample {i} = {v} outside [-1, 1]");
            }
            // A zero-length frame is legal and empty (Frame::from_xy would panic otherwise).
            assert_eq!(pattern(kind, 0, FS48).xy.len(), 0);
            // So is a nonsense rate: the pattern must still be generated, not panicked on.
            assert_eq!(pattern(kind, 16, f64::NAN).xy.len(), 32);
        }
        assert_eq!(names.len(), CalPattern::ALL.len());
    }

    #[test]
    fn lissajous_and_circle_patterns_close_their_frames() {
        for kind in [
            CalPattern::Circle1k,
            CalPattern::Circle100,
            CalPattern::Circle5k,
            CalPattern::Circle10k,
            CalPattern::Lissajous12,
            CalPattern::Lissajous23,
            CalPattern::Lissajous34,
        ] {
            let f = pattern(kind, 480, FS48);
            let mut steps: Vec<f64> = (0..f.n as usize - 1)
                .map(|i| {
                    let dx = f64::from(f.x(i + 1)) - f64::from(f.x(i));
                    let dy = f64::from(f.y(i + 1)) - f64::from(f.y(i));
                    (dx * dx + dy * dy).sqrt()
                })
                .collect();
            steps.sort_by(|a, b| a.partial_cmp(b).unwrap());
            // A closed frame re-enters the seam at the same speed the loop moves at (a
            // Lissajous' steep channel can be faster than the frame's median step, so the
            // reference is the largest single step).
            let fastest = *steps.last().unwrap();
            assert!(
                f.seam_jump() <= 1.2 * fastest,
                "{}: seam {} vs fastest step {fastest}",
                pattern_name(kind),
                f.seam_jump()
            );
        }
    }

    #[test]
    fn pattern_cycle_count_is_the_nearest_integer() {
        // 1 kHz at 48 kHz, 480 samples: exactly ten cycles, so the frame closes on itself.
        let f = pattern(CalPattern::Circle1k, 480, FS48);
        let crossings = (0..f.n as usize - 1)
            .filter(|&i| {
                let a = f64::from(f.y(i));
                let b = f64::from(f.y(i + 1));
                (a <= 0.0 && b > 0.0) || (a >= 0.0 && b < 0.0)
            })
            .count();
        assert_eq!(crossings, 20, "10 cycles of sin = 20 crossings");
        // At the fast end the count is clamped, never aliased past m/2.
        let fast = pattern(CalPattern::Circle10k, 16, FS48);
        assert_eq!(fast.n, 16);
        assert!(fast.xy.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
    }

    #[test]
    fn ideal_round_trip_measures_a_circle() {
        let p = prof(FS48);
        for n in [480u32, 800] {
            let (cap, fs) = capture(CalPattern::Circle1k, n, &p);
            let m = measure(CalPattern::Circle1k, &cap, fs);
            assert!(
                (m.minor_major - 1.0).abs() <= 0.01,
                "n={n}: minor/major {} must be 1 on an ideal chain",
                m.minor_major
            );
            assert!(
                m.phase_deg.abs() <= 0.5,
                "n={n}: phase {} deg must be 0 on an ideal chain",
                m.phase_deg
            );
            assert!((m.axis_gain_ratio - 1.0).abs() <= 0.01, "n={n}: gain");

            let fit = fit_profile(&m, p.fs);
            assert!(fit.skew_samples.abs() <= 0.2, "n={n}: fitted skew");
            assert!((fit.gain_ratio - 1.0).abs() <= 0.01, "n={n}: fitted gain");
            assert_eq!(fit.coupling, Coupling::Dc);
            assert_eq!(fit.amp_lp_x_hz, 0.0, "n={n}: no filter, no corner");
        }
    }

    #[test]
    fn skew_round_trip_matches_numbers_json() {
        let oracle = numbers();
        let exp_ratio = num(&oracle["skew_1sample"]["48000"]["1000"]["minor_major"]);
        let exp_deg = num(&oracle["skew_1sample"]["48000"]["1000"]["deg"]);

        let mut p = prof(FS48);
        p.skew_samples = 1.0;
        let (cap, fs) = capture(CalPattern::Circle1k, 480, &p);
        let m = measure(CalPattern::Circle1k, &cap, fs);

        // The selftest's tolerances: ±0.02 on the axis ratio, ±0.5 deg on the phase.
        assert!(
            (m.minor_major - exp_ratio).abs() <= 0.02,
            "minor/major {} vs oracle {exp_ratio}",
            m.minor_major
        );
        assert!(
            (m.phase_deg - exp_deg).abs() <= 0.5,
            "phase {} vs oracle {exp_deg} deg",
            m.phase_deg
        );
        // One sample at 48 kHz is 7.5 deg at 1 kHz: the fit must hand the sample back.
        let fit = fit_profile(&m, p.fs);
        assert!(
            (fit.skew_samples - 1.0).abs() <= 0.2,
            "fitted skew {} vs 1 sample",
            fit.skew_samples
        );
        // A Y lag has one sign only: the metric is directed, not a magnitude.
        assert!(m.phase_deg > 0.0, "Y lags X, the phase must be positive");
        assert!(fit.skew_samples > 0.0);
    }

    #[test]
    fn gain_mismatch_round_trip() {
        let mut p = prof(FS48);
        p.gain_ratio = 1.05;
        let (cap, fs) = capture(CalPattern::Circle1k, 480, &p);
        let m = measure(CalPattern::Circle1k, &cap, fs);
        assert!(
            (m.axis_gain_ratio - 1.05).abs() <= 0.005,
            "axis gain {} vs 1.05",
            m.axis_gain_ratio
        );
        // A gain mismatch is an *axis-aligned* ellipse: no quadrature phase.
        assert!(m.phase_deg.abs() <= 0.5, "phase {}", m.phase_deg);
        assert!(m.minor_major < 1.0);
        let fit = fit_profile(&m, p.fs);
        assert!(
            (fit.gain_ratio - 1.05).abs() <= 0.02,
            "fitted gain {} vs 1.05",
            fit.gain_ratio
        );
    }

    #[test]
    fn ac_coupling_fades_the_static_hold() {
        let n = 800;
        let frames = 15; // 0.25 s at 48 kHz
        let level = 0.5;

        let dc = prof(FS48);
        let (cap, fs) = capture_frames(CalPattern::StaticH, n, frames, &dc);
        let m = measure(CalPattern::StaticH, &cap, fs);
        assert!(
            (m.dc_after_025s - level).abs() < 1e-6,
            "a DC path holds the level, got {}",
            m.dc_after_025s
        );
        assert!(m.droop.abs() < 1e-6, "a DC path does not sag: {}", m.droop);
        assert_eq!(fit_profile(&m, dc.fs).coupling, Coupling::Dc);

        // numbers.json `ac_coupling["15.9"]`: the sound card's corner.
        let corner = 15.9;
        let mut ac = prof(FS48);
        ac.coupling = Coupling::HighPass { corner_hz: corner };
        let (cap, fs) = capture_frames(CalPattern::StaticH, n, frames, &ac);
        let m = measure(CalPattern::StaticH, &cap, fs);
        assert!(
            m.dc_after_025s.abs() < 1e-6,
            "the level must be gone after 0.25 s, got {:e}",
            m.dc_after_025s
        );
        assert!(m.droop <= -0.99, "the hold must sag, got {}", m.droop);

        let fit = fit_profile(&m, ac.fs);
        match fit.coupling {
            Coupling::HighPass { corner_hz } => assert!(
                (corner_hz / corner - 1.0).abs() <= 0.2,
                "fitted corner {corner_hz} Hz vs {corner} Hz (numbers.json ac_coupling)"
            ),
            other => panic!("expected an AC-coupled fit, got {other:?}"),
        }

        // `droop` is defined over the protocol's 0.25 s hold, so a shorter capture of the
        // same corner extrapolates to the same number instead of reading a shallower sag.
        let (cap, fs) = capture_frames(CalPattern::StaticH, n, 6, &ac); // 0.1 s
        let m = measure(CalPattern::StaticH, &cap, fs);
        assert!(
            m.dc_after_025s.abs() < 1e-3,
            "0.1 s tail {:e}",
            m.dc_after_025s
        );
        match fit_profile(&m, ac.fs).coupling {
            Coupling::HighPass { corner_hz } => assert!(
                (corner_hz / corner - 1.0).abs() <= 0.2,
                "a 0.1 s capture must extrapolate to {corner} Hz, got {corner_hz}"
            ),
            other => panic!("expected an AC-coupled fit from 0.1 s, got {other:?}"),
        }
    }

    #[test]
    fn sixteen_bit_lsb_from_the_ramp() {
        let oracle = numbers();
        let lsb = num(&oracle["quant"]["16"]["lsb_frac"]); // 1.52587890625e-05

        let mut p = prof(FS48);
        p.quant_bits = Some(16);
        // 65536 samples across the full span: one LSB per sample at 16 bits.
        let (cap, fs) = capture(CalPattern::Sawtooth, 65_536, &p);
        let m = measure(CalPattern::Sawtooth, &cap, fs);
        assert!(
            (m.lsb_step / lsb - 1.0).abs() < 0.01,
            "lsb_step {} vs numbers.json {lsb}",
            m.lsb_step
        );
        assert_eq!(fit_profile(&m, p.fs).quant_bits, Some(16));

        // The staircase exposes its own tread (1 % of full scale), not the DAC's LSB.
        let (cap, fs) = capture(CalPattern::Stair100, 4_800, &p);
        let m = measure(CalPattern::Stair100, &cap, fs);
        assert!(
            (m.lsb_step - 0.01 / 2.0).abs() < 1e-3,
            "staircase tread {} vs 0.005",
            m.lsb_step
        );
    }

    #[test]
    fn square_overshoot_through_a_20k_lowpass() {
        let mut p = prof(FS96);
        p.amp_lp_x_hz = 20_000.0;
        p.amp_lp_y_hz = 20_000.0;
        let (cap, fs) = capture(CalPattern::Square, 4_800, &p);
        let m = measure(CalPattern::Square, &cap, fs);
        // `docs/calibration.md` §2: the digital 2nd-order step overshoots 7.1 % here.
        assert!(
            (0.03..=0.10).contains(&m.overshoot),
            "overshoot {} outside [0.03, 0.10]",
            m.overshoot
        );
        assert!(
            (m.overshoot - 0.071).abs() < 0.01,
            "overshoot {} vs selftest's 0.071",
            m.overshoot
        );

        let fit = fit_profile(&m, p.fs);
        assert!(
            (fit.amp_lp_x_hz / 20_000.0 - 1.0).abs() <= 0.10,
            "fitted corner {} Hz vs 20 kHz",
            fit.amp_lp_x_hz
        );
        assert_eq!(fit.amp_lp_x_hz, fit.amp_lp_y_hz);

        // A transparent chain shows no overshoot and fits no corner.
        let ideal = prof(FS96);
        let (cap, fs) = capture(CalPattern::Square, 4_800, &ideal);
        let m = measure(CalPattern::Square, &cap, fs);
        assert!(m.overshoot < 1e-9, "ideal step overshoot {}", m.overshoot);
        assert_eq!(fit_profile(&m, ideal.fs).amp_lp_x_hz, 0.0);
    }

    #[test]
    fn noise_round_trip_on_a_static_hold() {
        let mut p = prof(FS48);
        p.noise_rms = 2e-3;
        let (cap, fs) = capture_frames(CalPattern::StaticH, 800, 4, &p);
        let m = measure(CalPattern::StaticH, &cap, fs);
        assert!(
            (m.noise_rms / 2e-3 - 1.0).abs() <= 0.05,
            "measured noise {} vs 2e-3",
            m.noise_rms
        );
        assert!((m.dc_after_025s - 0.5).abs() < 1e-2);
        let fit = fit_profile(&m, p.fs);
        assert!((fit.noise_rms / 2e-3 - 1.0).abs() <= 0.05);
    }

    #[test]
    fn bad_captures_never_panic_and_never_go_nan() {
        let short: Vec<Vec<f32>> = vec![
            Vec::new(),
            vec![0.5],
            vec![0.5, 0.5, 0.5],
            vec![0.0; 8],
            vec![f32::NAN; 16],
            vec![f32::INFINITY, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ];
        for kind in CalPattern::ALL {
            for cap in &short {
                let m = measure(kind, cap, FS48);
                if cap.len() / 2 < MIN_SAMPLES || cap.iter().any(|v| !v.is_finite()) {
                    assert_eq!(m, CaptureMetrics::default(), "{kind:?} on {cap:?}");
                } else {
                    // A silent but finite capture is measurable, it just says nothing.
                    assert!(m.overshoot.is_finite() && m.lsb_step.is_finite());
                }
            }
            // Nonsense rates read as unmeasurable, not as a division by zero.
            assert_eq!(
                measure(kind, &vec![0.5f32; 64], f64::NAN),
                CaptureMetrics::default()
            );
            assert_eq!(
                measure(kind, &vec![0.5f32; 64], 0.0),
                CaptureMetrics::default()
            );
        }

        // A fully poisoned metric set must still produce a usable profile.
        let m = CaptureMetrics {
            axis_gain_ratio: f64::NAN,
            phase_deg: f64::INFINITY,
            minor_major: f64::NAN,
            droop: f64::NEG_INFINITY,
            lsb_step: 0.0,
            noise_rms: -1.0,
            overshoot: f64::NAN,
            dc_after_025s: f64::NAN,
        };
        let p = fit_profile(&m, f64::NAN);
        assert!(p.fs.is_finite() && p.fs > 0.0);
        assert!(p.skew_samples.is_finite() && p.skew_samples.abs() <= 64.0);
        assert!(p.gain_ratio.is_finite() && p.gain_ratio > 0.0);
        assert!(p.amp_lp_x_hz.is_finite() && p.amp_lp_x_hz >= 0.0);
        assert!(p.amp_lp_y_hz.is_finite() && p.amp_lp_y_hz >= 0.0);
        assert!(p.noise_rms.is_finite() && p.noise_rms >= 0.0);
        match p.coupling {
            Coupling::HighPass { corner_hz } => assert!(corner_hz.is_finite() && corner_hz > 0.0),
            Coupling::Dc => {}
        }
        assert!(p.quant_bits.is_some());

        // An absurd rate is clamped into a range the model can run at.
        let sane = fit_profile(&CaptureMetrics::default(), 1.0);
        assert!(sane.fs >= 8_000.0);
        assert!(sane.amp_lp_x_hz == 0.0);
    }
}
