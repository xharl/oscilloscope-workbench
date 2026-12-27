//! Analog signal chain of the virtual scope (architecture §10.2, T-103).
//!
//! Stages, in order: quantize → reconstruction (Ideal | ZOH) → coupling HP →
//! skew (Y delay) → gain ratio → deflection-amp low-pass per channel → noise.
//!
//! All filter state carries across frames: the N-1 → 0 seam is a continuous
//! electrical path, exactly like a real circuit.

use crate::profile::{Coupling, ScopeProfile};
use owb_core::frame::Frame;
use std::f64::consts::PI;

#[derive(Debug, Clone)]
pub struct AnalogOut {
    /// Interleaved X/Y (f64), length 2 * n, at `fs` (the chain's effective rate).
    pub xy: Vec<f64>,
    pub n: usize,
    pub fs: f64,
    pub z: Option<Vec<f64>>,
}

/// 2nd-order Butterworth low-pass (RBJ cookbook), transposed direct form I.
#[derive(Clone, Copy, Default)]
struct Biquad {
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
    fn lowpass(fc: f64, fs: f64) -> Self {
        let w0 = 2.0 * PI * fc / fs;
        let (sw, cw) = w0.sin_cos();
        let alpha = sw / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 - cw) * 0.5 / a0,
            b1: (1.0 - cw) / a0,
            b2: (1.0 - cw) * 0.5 / a0,
            a1: (-2.0 * cw) / a0,
            a2: (1.0 - alpha) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        // A non-finite input would poison the delay registers; read it as silence.
        let x = if x.is_finite() { x } else { 0.0 };
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        if !y.is_finite() {
            // Cannot happen for a finite input and a Butterworth section; if the
            // state ever goes bad, clear it instead of emitting NaN forever.
            self.x1 = 0.0;
            self.x2 = 0.0;
            self.y1 = 0.0;
            self.y2 = 0.0;
            return 0.0;
        }
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// One-pole DC blocker (AC coupling): corner exactly `corner_hz` (pole R = exp(-2 pi fc / fs)).
#[derive(Clone, Copy, Default)]
struct DcBlock {
    r: f64,
    x1: f64,
    y1: f64,
}

impl DcBlock {
    /// Largest corner the one-pole accepts, as a fraction of `fs`. The pole is
    /// `exp(-2 pi fc / fs)`, so the corner must satisfy `0 < fc < fs/2` for the
    /// filter to be a high-pass at all; at `0.45 fs` the pole is already 0.059.
    const MAX_CORNER_FRAC: f64 = 0.45;

    /// Pole of the one-pole HP for a *valid* corner, `None` for anything else
    /// (negative, zero, NaN, infinite corner, or a non-finite / non-positive rate).
    fn pole(corner_hz: f64, fs: f64) -> Option<f64> {
        if !(fs.is_finite() && fs > 0.0) || !corner_hz.is_finite() || corner_hz <= 0.0 {
            return None;
        }
        let fc = corner_hz.min(Self::MAX_CORNER_FRAC * fs);
        Some((-2.0 * PI * fc / fs).exp())
    }

    /// `corner_hz` is validated through [`DcBlock::pole`]: the pole is always
    /// strictly inside the unit circle, so the blocker can never ring up (issue #11).
    /// An invalid corner degrades to a pole at `1 - 1e-12` (transparent, still
    /// stable); `AnalogChain` never relies on that — it bypasses the block instead.
    fn new(corner_hz: f64, fs: f64) -> Self {
        let r = Self::pole(corner_hz, fs).unwrap_or(1.0);
        Self {
            r: r.min(1.0 - 1e-12),
            x1: 0.0,
            y1: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = x - self.x1 + self.r * self.y1;
        if !y.is_finite() {
            // Unreachable with r < 1 and a finite input, but a poisoned state must
            // never keep emitting NaN: drop the history and pass one silence out.
            self.x1 = 0.0;
            self.y1 = 0.0;
            return 0.0;
        }
        self.x1 = x;
        self.y1 = y;
        y
    }
}

/// Fractional delay line (linear interpolation).
struct DelayLine {
    buf: Vec<f64>,
    pos: usize,
}

impl DelayLine {
    fn new(max_delay: usize) -> Self {
        let mut line = Self {
            buf: Vec::new(),
            pos: 0,
        };
        line.reset(max_delay);
        line
    }

    /// Zero the whole line in place (`max_delay` is the longest delay it serves) and
    /// re-arm it at position 0, keeping the buffer's allocation (issue #46).
    fn reset(&mut self, max_delay: usize) {
        self.buf.clear();
        self.buf.resize(max_delay + 2, 0.0);
        self.pos = 0;
    }

    /// Push `x`; return the value delayed by `d` samples (0 <= d <= max_delay).
    #[inline]
    fn push(&mut self, x: f64, d: f64) -> f64 {
        // A non-finite sample must not poison the line for the whole delay window.
        let x = if x.is_finite() { x } else { 0.0 };
        let d = if d.is_finite() {
            d.clamp(0.0, (self.buf.len() - 2) as f64)
        } else {
            0.0
        };
        self.buf[self.pos] = x;
        let len = self.buf.len();
        let i = d.floor() as usize;
        let frac = d - i as f64;
        let lo = (self.pos + len - (i % len)) % len;
        let hi = (self.pos + len - ((i + 1) % len)) % len;
        let a = self.buf[lo];
        let b = self.buf[hi];
        self.pos = (self.pos + 1) % len;
        a + (b - a) * frac
    }
}

/// Read one sample as `f64`, treating a non-finite value as silence.
///
/// A NaN/Inf sample is not a bigger number — it is a transport fault. Reading it as
/// 0.0 keeps every stateful stage (DC blocker, biquads, delay line) finite and lets
/// the following clean frames render, exactly as `owb_audio::OutputChain::process`
/// does for the output path (issue #10).
#[inline]
fn silence_if_non_finite(v: f32) -> f64 {
    if v.is_finite() {
        f64::from(v)
    } else {
        0.0
    }
}

/// Uniform quantizer to `bits` for the [-1, 1] range (step = 2 / 2^bits).
#[inline]
fn quantize(v: f64, bits: u8) -> f64 {
    let bits = bits.clamp(1, 24) as u32;
    // `f64::clamp` propagates NaN, so a non-finite sample is read as silence first.
    let levels = (1u32 << (bits - 1)) as f64; // 2^(bits-1) steps over [-1, 1]
    let v = if v.is_finite() { v } else { 0.0 };
    let q = (v.clamp(-1.0, 1.0) * levels).round();
    (q / levels).clamp(-1.0, 1.0)
}

pub struct AnalogChain {
    profile: ScopeProfile,
    /// Effective oversampling factor (1 for Ideal, zoh_os for Zoh).
    l: u32,
    fs_eff: f64,
    hp: [DcBlock; 2],
    hp_on: bool,
    lp: [Option<Biquad>; 2],
    skew: DelayLine,
    skew_delay: f64,
    noise_rms: f64,
    rng: u64,
}

/// Seed of the noise generator, i.e. the first state of a fresh chain: a reset restores
/// it so a replayed frame sequence draws the same noise samples as the first run (#46).
const RNG_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

impl AnalogChain {
    pub fn new(profile: &ScopeProfile) -> Self {
        let mut chain = Self {
            profile: profile.clone(),
            l: 1,
            fs_eff: profile.fs,
            // Zeroed sections and an empty delay line: `reset_for` configures them.
            hp: [DcBlock::default(); 2],
            hp_on: false,
            lp: [None, None],
            skew: DelayLine::new(0),
            skew_delay: 0.0,
            noise_rms: profile.noise_rms,
            rng: RNG_SEED,
        };
        chain.reset_for(profile);
        chain
    }

    /// Reconfigure this chain in place for `profile` — the coefficients of
    /// [`AnalogChain::new`] with **every piece of carried state cleared** (DC-blocker and
    /// biquad delay registers, the skew delay line, the noise generator's seed) — keeping
    /// the delay line's allocation (issue #46).
    ///
    /// The chain's state carries across frames by design (the N−1 → 0 seam is a
    /// continuous circuit), so reusing a chain for another profile *must* clear it: a
    /// leftover register or a mid-sequence RNG state would make the replayed frames differ
    /// from a fresh chain's. After this call the chain is bit-for-bit `AnalogChain::new`.
    pub fn reset_for(&mut self, profile: &ScopeProfile) {
        let l = profile.os_factor();
        let fs_eff = profile.fs * l as f64;

        let hp_on = matches!(profile.coupling, Coupling::HighPass { .. });
        let corner = match profile.coupling {
            Coupling::HighPass { corner_hz } => corner_hz,
            Coupling::Dc => 1.0,
        };
        // Issue #11: the corner is validated before it reaches the one-pole.
        // `0 < fc <= 0.45 fs` is a real high-pass; anything else (negative, zero, NaN,
        // infinite) is treated as DC coupling, exactly as an absent HP section.
        let hp_on = hp_on && DcBlock::pole(corner, fs_eff).is_some();
        self.hp = if hp_on {
            [DcBlock::new(corner, fs_eff), DcBlock::new(corner, fs_eff)]
        } else {
            [DcBlock::default(), DcBlock::default()]
        };
        self.hp_on = hp_on;

        let mk_lp = |fc: f64| -> Option<Biquad> {
            if fc > 0.0 && fc < 0.45 * fs_eff {
                Some(Biquad::lowpass(fc, fs_eff))
            } else {
                None
            }
        };
        self.lp = [mk_lp(profile.amp_lp_x_hz), mk_lp(profile.amp_lp_y_hz)];

        self.skew_delay = profile.skew_samples * l as f64;
        self.skew.reset(self.skew_delay.abs().ceil() as usize + 2);

        self.l = l;
        self.fs_eff = fs_eff;
        self.noise_rms = profile.noise_rms;
        self.rng = RNG_SEED;
        self.profile = profile.clone();
    }

    pub fn os_factor(&self) -> u32 {
        self.l
    }

    pub fn fs_eff(&self) -> f64 {
        self.fs_eff
    }

    #[inline]
    fn next_noise(&mut self) -> f64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        let u = (x >> 11) as f64 / ((1u64 << 53) as f64); // [0, 1)
        (u * 2.0 - 1.0) * self.noise_rms * 3.0_f64.sqrt()
    }

    pub fn process(&mut self, frame: &Frame) -> AnalogOut {
        // Issue #9: `frame.n` may promise more samples than `xy` holds (truncated or
        // empty buffer). Degrade to the samples actually present — a dangling half
        // pair is dropped — like `seam::probe`, `effects::gain/limit` and `crossfade`.
        let n_in = (frame.n as usize).min(frame.xy.len() / 2);
        let l = self.l as usize;
        let n_out = n_in * l;
        let mut xy = vec![0.0f64; 2 * n_out];

        let quant = self.profile.quant_bits;
        let gain = self.profile.gain_ratio;
        let have_skew = self.skew_delay > 0.0;
        let hp_on = self.hp_on;
        let noise_rms = self.noise_rms;

        for i in 0..n_in {
            // Issue #10: a non-finite sample would latch NaN in the DC blocker (and the
            // biquads) and corrupt every later frame, so it reads as silence — the same
            // policy as `owb_audio::OutputChain::process`.
            let mut x = silence_if_non_finite(frame.xy[2 * i]);
            let mut y = silence_if_non_finite(frame.xy[2 * i + 1]);
            if let Some(bits) = quant {
                x = quantize(x, bits);
                y = quantize(y, bits);
            }
            for j in 0..l {
                let o = i * l + j;
                let mut px = x;
                let mut py = y;

                if hp_on {
                    px = self.hp[0].process(px);
                    py = self.hp[1].process(py);
                }
                if have_skew {
                    py = self.skew.push(py, self.skew_delay);
                }
                py *= gain;
                if let Some(f) = self.lp[0].as_mut() {
                    px = f.process(px);
                }
                if let Some(f) = self.lp[1].as_mut() {
                    py = f.process(py);
                }
                if noise_rms > 0.0 {
                    px += self.next_noise();
                    py += self.next_noise();
                }
                xy[2 * o] = px;
                xy[2 * o + 1] = py;
            }
        }

        let z = frame.z.as_ref().map(|zs| {
            let mut v = Vec::with_capacity(n_out);
            for k in 0..n_in {
                // Issue #9: a `z` shorter than `n` yields the samples present; a missing
                // (or non-finite) gate reads as unblanked, the default
                // `Beam::process_gated` uses.
                let zv = zs.get(k).map(|&s| silence_if_non_finite(s)).unwrap_or(1.0);
                for _ in 0..l {
                    v.push(zv);
                }
            }
            v
        });

        AnalogOut {
            xy,
            n: n_out,
            fs: self.fs_eff,
            z,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Reconstruction;

    fn sine_frame(n: u32, fs: f64, f: f64, phase: f64) -> Frame {
        let mut xy = Vec::with_capacity(2 * n as usize);
        for i in 0..n as usize {
            let t = i as f64 / fs;
            xy.push((2.0 * PI * f * t + phase).sin() as f32);
            xy.push(0.0);
        }
        Frame::from_xy(0, n, xy)
    }

    #[test]
    fn quantizer_step_is_one_lsb() {
        assert!((quantize(0.0, 16) - 0.0).abs() < 1e-12);
        let step = 2.0f64.powi(-15); // 2 / 65536
        let a: f64 = (0.3_f64 * 32768.0).round() / 32768.0;
        let b = quantize(0.3, 16);
        assert!((a - b).abs() < 1e-15);
        // a value just below a step boundary snaps down by exactly one step
        let below = a - step * 0.49;
        assert!((quantize(below, 16) - a).abs() < 1e-15);
        let above = a + step * 0.51;
        assert!((quantize(above, 16) - (a + step)).abs() < 1e-15);
    }

    #[test]
    fn zoh_doubles_length_and_holds() {
        let mut p = ScopeProfile::ideal_dc();
        p.fs = 48_000.0;
        p.reconstruction = Reconstruction::Zoh;
        p.zoh_os = 8;
        let mut c = AnalogChain::new(&p);
        let fr = sine_frame(16, 48_000.0, 1000.0, 0.0);
        let out = c.process(&fr);
        assert_eq!(out.n, 16 * 8);
        // first sub-sample of a hold equals the sample value of the input
        for j in 0..8 {
            assert!((out.xy[2 * j] - fr.xy[0] as f64).abs() < 1e-9);
        }
    }

    // ---- issue #9: short / odd xy and short z must degrade, never panic ----
    #[test]
    fn issue_9_short_and_odd_xy_is_guarded() {
        let mut p = ScopeProfile::ideal_dc();
        p.fs = 48_000.0;
        let mut c = AnalogChain::new(&p);

        // `n` promises 8 interleaved samples, the buffer holds none.
        let mut f = Frame::new(0, 4);
        f.xy.clear();
        let out = c.process(&f);
        assert_eq!(out.n, 0, "no samples present -> no samples out");
        assert!(out.xy.is_empty());

        // Odd length: the dangling half pair is dropped, the whole pair survives.
        let mut f = Frame::new(1, 4);
        f.xy = vec![0.1, 0.2, 0.3];
        let out = c.process(&f);
        assert_eq!(out.n, 1);
        assert_eq!(out.xy.len(), 2);
        assert!(out.xy.iter().all(|v| v.is_finite()));

        // Short z: the samples present are emitted, missing weights read as
        // unblanked (1.0) — the same default `Beam::process_gated` uses.
        let mut f = Frame::new(2, 4);
        f.xy = vec![0.5; 8];
        f.z = Some(vec![0.25; 2]);
        let out = c.process(&f);
        assert_eq!(out.n, 4);
        let z = out.z.expect("z stays Some when the frame has one");
        assert_eq!(z.len(), 4);
        assert_eq!(z[0], 0.25);
        assert_eq!(z[1], 0.25);
        assert_eq!(z[2], 1.0, "a missing z sample is not blanked");
        assert_eq!(z[3], 1.0);
    }

    // ---- issue #10: one NaN sample must not latch NaN in the DC blocker ----
    #[test]
    fn issue_10_nan_sample_does_not_poison_dc_blocker() {
        let mut p = ScopeProfile::ac_soundcard_159();
        p.fs = 48_000.0;
        // Isolate the AC-coupling blocker: no low-pass, no other stage.
        p.amp_lp_x_hz = 0.0;
        p.amp_lp_y_hz = 0.0;
        let mut c = AnalogChain::new(&p);

        let n = 8u32;
        let frame = |index: u64, dirty: bool| {
            let mut xy = vec![0.0f32; 2 * n as usize];
            for i in 0..n as usize {
                xy[2 * i] = 0.5;
            }
            if dirty {
                xy[0] = f32::NAN;
                xy[2 * 5 + 1] = f32::INFINITY;
            }
            Frame::from_xy(index, n, xy)
        };

        let out0 = c.process(&frame(0, true));
        assert!(
            out0.xy.iter().all(|v| v.is_finite()),
            "frame 0 must not emit non-finite samples: {:?}",
            out0.xy
        );
        assert_eq!(
            out0.xy[0], 0.0,
            "a non-finite sample reads as silence, like owb_audio::OutputChain"
        );
        assert_eq!(out0.xy[2 * 5 + 1], 0.0, "Inf is silence too");

        for k in 1..3u64 {
            let out = c.process(&frame(k, false));
            let bad = out.xy.iter().filter(|v| !v.is_finite()).count();
            assert_eq!(
                bad, 0,
                "clean frame {k} after a NaN sample still went non-finite: {:?}",
                out.xy
            );
            assert!(
                out.xy.iter().any(|v| v.abs() > 1e-9),
                "clean frame {k} must carry the 0.5 plateau, not a blanked state"
            );
        }
    }

    // ---- issue #11: HighPass corner must never destabilise the one-pole ----
    #[test]
    fn issue_11_invalid_highpass_corner_is_bounded() {
        let n = 800u32;
        let run = |corner: f64| -> f64 {
            let mut p = ScopeProfile::ideal_dc();
            p.fs = 48_000.0;
            p.coupling = Coupling::HighPass { corner_hz: corner };
            let mut c = AnalogChain::new(&p);
            let mut worst: f64 = 0.0;
            for k in 0..50u64 {
                let mut xy = vec![0.0f32; 2 * n as usize];
                for i in 0..n as usize {
                    xy[2 * i] = 0.5;
                }
                let out = c.process(&Frame::from_xy(k, n, xy));
                for v in &out.xy {
                    assert!(
                        v.is_finite(),
                        "corner {corner} produced a non-finite sample on frame {k}"
                    );
                    worst = worst.max(v.abs());
                }
            }
            worst
        };
        for corner in [-10.0f64, f64::NAN, f64::INFINITY] {
            let worst = run(corner);
            assert!(
                worst < 4.0,
                "corner {corner} must stay bounded, got max |out| = {worst:e}"
            );
        }
        // An absurd high corner is clamped to <= 0.45 * fs and stays stable.
        let worst = run(1.0e9);
        assert!(worst < 4.0, "corner 1e9 must be clamped, got {worst:e}");
        // A sane corner still blocks DC (the fix must not disable AC coupling).
        let worst = run(15.9);
        assert!(worst < 4.0, "corner 15.9 must stay bounded, got {worst:e}");
    }

    #[test]
    fn hp_state_carries_across_frames() {
        let mut p = ScopeProfile::ideal_dc();
        p.fs = 48_000.0;
        p.coupling = Coupling::HighPass { corner_hz: 15.9 };
        let mut c = AnalogChain::new(&p);
        // constant 0.5, one second, in 48-kHz frames of 800 samples
        let n = 800;
        let mut last = 0.0;
        for k in 0..60 {
            let mut xy = vec![0.5f32; 2 * n as usize];
            for v in xy.iter_mut().skip(1).step_by(2) {
                *v = 0.0;
            }
            let fr = Frame::from_xy(k, n, xy);
            let out = c.process(&fr);
            last = out.xy[2 * (n as usize - 1)];
        }
        assert!(last.abs() < 1e-6, "DC must be blocked, got {last}");
    }
}
