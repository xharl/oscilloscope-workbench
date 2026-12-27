//! Stereo-linked streaming sample-rate conversion (windowed sinc).
//!
//! [`StereoResampler`] converts an interleaved stereo stream from one sample
//! rate to another with **one kernel and one phase for both channels**: every
//! output pair is computed with the same coefficients at the same position, so
//! the L/R relation — the sample skew the scope geometry depends on — is
//! preserved. The converter never filters a channel on its own.
//!
//! The filter is a Blackman-windowed sinc evaluated on a 512-phase table and
//! linearly interpolated. Downsampling scales the cutoff with the rate ratio
//! (`dst / src` of the input Nyquist), so content above the destination
//! Nyquist is rejected instead of aliased, and the kernel widens with the
//! ratio so the anti-alias filter keeps its shape. Each phase row is
//! normalised to sum 1: a constant in gives the same constant out (exact DC
//! gain), which keeps the XY picture size unchanged by the conversion.
//!
//! Streaming: [`process`](StereoResampler::process) accepts any block size,
//! keeps the filter history across calls (frame boundaries are invisible in
//! the output) and emits only the output samples whose whole kernel is
//! available; [`flush`](StereoResampler::flush) emits the remaining tail
//! (zero lookahead) at the end of a stream. After `process(all input)` +
//! `flush()`, exactly [`out_len`](StereoResampler::out_len) pairs have been
//! emitted, and any block split gives bit-identical output.
//!
//! This is the producer-side converter behind the device sink's rate
//! fallback: it runs where the frames are written, never in an audio
//! callback.

use std::f64::consts::PI;

/// Phase rows of the coefficient table (the table also carries the frac = 1
/// row so a linear interpolation never runs off the end).
const PHASES: usize = 512;
/// Kernel half-width in input samples (upsampling / small ratios).
const BASE_HALF: usize = 16;
/// Kernel half-width per unit of downsampling ratio: a 2× decimation gets
/// `64` input samples per side (128 taps), enough for a Blackman stopband
/// that starts right above the destination Nyquist (30 kHz at 96k → 48k is
/// rejected by ~70 dB).
const DOWNSAMPLE_HALF: usize = 32;
/// Cap on the half-width a large downsampling ratio may ask for (bounds the
/// table: a 100x ratio is not a playback case).
const MAX_HALF: usize = 128;

/// `sin(pi x) / (pi x)`, 1 at 0.
fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        1.0
    } else {
        let a = PI * x;
        a.sin() / a
    }
}

/// Blackman window on `x` in [-1, 1]; 0 outside.
fn blackman(x: f64) -> f64 {
    if x.abs() > 1.0 {
        0.0
    } else {
        0.42 + 0.5 * (PI * x).cos() + 0.08 * (2.0 * PI * x).cos()
    }
}

/// Streaming stereo sample-rate converter (`src_rate` → `dst_rate`).
#[derive(Clone)]
pub struct StereoResampler {
    src_rate: u32,
    dst_rate: u32,
    /// Input samples per output sample (`src_rate / dst_rate`).
    step: f64,
    /// Kernel half-width in input samples; `taps = 2 * half`.
    half: usize,
    taps: usize,
    /// `(PHASES + 1) * taps` coefficients, each row normalised to sum 1.
    table: Vec<f64>,
    /// Interleaved stereo input history; `base` is the absolute input-sample
    /// index of `buf[0]`.
    buf: Vec<f32>,
    base: i64,
    /// Index of the next output pair.
    k: u64,
}

impl std::fmt::Debug for StereoResampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StereoResampler")
            .field("src_rate", &self.src_rate)
            .field("dst_rate", &self.dst_rate)
            .field("taps", &self.taps)
            .field("queued_pairs", &(self.buf.len() / 2))
            .field("next_out", &self.k)
            .finish()
    }
}

impl StereoResampler {
    /// Build a converter `src_rate` → `dst_rate`.
    ///
    /// `None` when the rates are equal (there is nothing to convert — the
    /// caller bypasses the converter for a bit-exact path) or either rate is
    /// zero.
    pub fn new(src_rate: u32, dst_rate: u32) -> Option<Self> {
        if src_rate == 0 || dst_rate == 0 || src_rate == dst_rate {
            return None;
        }
        let step = f64::from(src_rate) / f64::from(dst_rate);
        let half = if dst_rate < src_rate {
            DOWNSAMPLE_HALF
                .saturating_mul(step.ceil() as usize)
                .min(MAX_HALF)
        } else {
            BASE_HALF
        };
        let taps = 2 * half;
        let cutoff = if dst_rate < src_rate {
            f64::from(dst_rate) / f64::from(src_rate)
        } else {
            1.0
        };
        let mut table = vec![0.0f64; (PHASES + 1) * taps];
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let mut sum = 0.0;
            for (j, cell) in table[p * taps..(p + 1) * taps].iter_mut().enumerate() {
                // Distance from the output position to tap j, in input
                // samples: tap j reads input index n0 - half + 1 + j where
                // the output position is n0 + frac.
                let d = frac + half as f64 - 1.0 - j as f64;
                let v = cutoff * sinc(cutoff * d) * blackman(d / half as f64);
                *cell = v;
                sum += v;
            }
            // Exact DC gain: a constant survives the conversion unchanged.
            if sum != 0.0 {
                for cell in &mut table[p * taps..(p + 1) * taps] {
                    *cell /= sum;
                }
            }
        }
        Some(Self {
            src_rate,
            dst_rate,
            step,
            half,
            taps,
            table,
            buf: Vec::new(),
            base: 0,
            k: 0,
        })
    }

    /// Input sample rate.
    pub fn src_rate(&self) -> u32 {
        self.src_rate
    }

    /// Output sample rate.
    pub fn dst_rate(&self) -> u32 {
        self.dst_rate
    }

    /// Kernel taps per output sample (`2 * half`).
    pub fn taps(&self) -> usize {
        self.taps
    }

    /// Kernel half-width in input samples.
    pub fn half(&self) -> usize {
        self.half
    }

    /// Output sample pairs a stream of `in_pairs` input pairs produces once
    /// both `process` and `flush` have run: `ceil(in_pairs * dst / src)`.
    pub fn out_len(&self, in_pairs: u64) -> u64 {
        let n = u128::from(in_pairs) * u128::from(self.dst_rate);
        let s = u128::from(self.src_rate);
        ((n + s - 1) / s) as u64
    }

    /// Upper bound on the pairs one `process` call of `in_pairs` inputs may
    /// emit (the sink sizes its ring reservation from this).
    pub fn max_out_len(&self, in_pairs: usize) -> usize {
        ((in_pairs as f64 + 2.0 * self.half as f64) / self.step).ceil() as usize + 2
    }

    /// Convert a block of interleaved stereo input (`[L, R, L, R, …]`),
    /// appending the interleaved output pairs that are fully determined.
    ///
    /// An odd trailing sample is ignored (input must be pairs). The history
    /// and the output phase carry across calls.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let even = input.len() & !1;
        self.buf.extend_from_slice(&input[..even]);
        let avail = (self.buf.len() / 2) as i64;
        loop {
            let pos = self.k as f64 * self.step;
            let n0 = pos.floor();
            // Last input index the kernel reads: n0 + half.
            if n0 as i64 + self.half as i64 >= self.base + avail {
                break;
            }
            self.emit(n0 as i64, pos - n0, out);
            self.k += 1;
        }
        // Drop input no later output can reach: everything before
        // floor(next position) - half.
        let next_pos = self.k as f64 * self.step;
        let keep_from = next_pos.floor() as i64 - self.half as i64;
        let drop = (keep_from - self.base).clamp(0, avail);
        if drop > 0 {
            self.buf.drain(..2 * drop as usize);
            self.base += drop;
        }
    }

    /// Emit the remaining output tail at the end of a stream: every output
    /// whose position is still inside the input, with the lookahead beyond
    /// it read as silence.
    ///
    /// Call after the last `process`. The history is dropped afterwards: a
    /// later `process` on the same converter continues from a zeroed past
    /// (a new stream, not a continuation of the old one).
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        let total = self.base + (self.buf.len() / 2) as i64;
        loop {
            let pos = self.k as f64 * self.step;
            let n0 = pos.floor();
            if n0 as i64 >= total {
                break;
            }
            self.emit(n0 as i64, pos - n0, out);
            self.k += 1;
        }
        self.buf.clear();
        self.base = total;
    }

    /// Compute one output pair at input position `n0 + frac` (absolute input
    /// indices), reading history relative to `base`. Out-of-range taps read
    /// as zero (before the stream start, or the flush tail).
    #[inline]
    fn emit(&self, n0: i64, frac: f64, out: &mut Vec<f32>) {
        let idx = frac * PHASES as f64;
        let i0 = (idx.floor() as usize).min(PHASES - 1);
        let t = idx - i0 as f64;
        let row0 = &self.table[i0 * self.taps..(i0 + 1) * self.taps];
        let row1 = &self.table[(i0 + 1) * self.taps..(i0 + 2) * self.taps];
        let start = n0 - self.half as i64 + 1;
        let avail = (self.buf.len() / 2) as i64;
        let (mut l, mut r) = (0.0f64, 0.0f64);
        for j in 0..self.taps {
            let local = start + j as i64 - self.base;
            if local < 0 || local >= avail {
                continue;
            }
            let i = 2 * local as usize;
            // One coefficient for both channels: the stereo link.
            let c = row0[j] + (row1[j] - row0[j]) * t;
            l += c * f64::from(self.buf[i]);
            r += c * f64::from(self.buf[i + 1]);
        }
        out.push(l as f32);
        out.push(r as f32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic sine pair at `rate` Hz: `pairs` stereo sample pairs.
    fn sine_pair(rate: u32, freq: f64, pairs: usize, phase: f64) -> Vec<f32> {
        let mut v = Vec::with_capacity(2 * pairs);
        for n in 0..pairs {
            let th = 2.0 * PI * freq * n as f64 / rate as f64 + phase;
            v.push(th.sin() as f32);
            v.push(th.cos() as f32);
        }
        v
    }

    fn run(src: u32, dst: u32, input: &[f32], block: usize) -> Vec<f32> {
        let mut rs = StereoResampler::new(src, dst).expect("rates differ");
        let mut out = Vec::new();
        // The stream is interleaved stereo: blocks must stay on pair
        // boundaries, so round an odd request down to an even size.
        let block = (block.max(2)) & !1;
        for chunk in input.chunks(block) {
            rs.process(chunk, &mut out);
        }
        rs.flush(&mut out);
        out
    }

    /// RMS of one channel (0 = left, 1 = right) over the settled part.
    fn rms(v: &[f32], ch: usize, skip: usize) -> f64 {
        let s: f64 = v
            .chunks(2)
            .skip(skip)
            .map(|p| f64::from(p[ch]).powi(2))
            .sum();
        let n = v.chunks(2).count().saturating_sub(skip) as f64;
        (s / n).sqrt()
    }

    #[test]
    fn equal_rates_bypass() {
        assert!(StereoResampler::new(48_000, 48_000).is_none());
        assert!(StereoResampler::new(0, 48_000).is_none());
        assert!(StereoResampler::new(48_000, 0).is_none());
    }

    #[test]
    fn out_len_matches_the_emitted_pairs() {
        // Exact ratios and fractional ones; every block split gives the same
        // count: ceil(in * dst / src).
        for (src, dst) in [
            (96_000u32, 48_000u32),
            (48_000, 44_100),
            (44_100, 48_000),
            (48_000, 96_000),
            (8_000, 48_000),
            (96_000, 44_100),
        ] {
            let pairs = 1600usize;
            let input = sine_pair(src, 440.0, pairs, 0.0);
            let rs = StereoResampler::new(src, dst).unwrap();
            let want = rs.out_len(pairs as u64);
            let out = run(src, dst, &input, 256);
            assert_eq!(
                (out.len() / 2) as u64,
                want,
                "{src}->{dst}: out_len {want} but emitted {}",
                out.len() / 2
            );
            let mut single = StereoResampler::new(src, dst).unwrap();
            let mut all = Vec::new();
            single.process(&input, &mut all);
            single.flush(&mut all);
            assert_eq!(out, all, "{src}->{dst}: block split must not change output");
        }
    }

    #[test]
    fn downsample_96k_to_48k_keeps_a_1khz_tone() {
        let src = 96_000u32;
        let pairs = 9_600usize; // 0.1 s
        let input = sine_pair(src, 1_000.0, pairs, 0.0);
        let out = run(src, 48_000, &input, 1024);
        // Amplitude: 1/sqrt(2) RMS (L = sin).
        let r_out = rms(&out, 0, 32);
        let r_in = rms(&input, 0, 0);
        assert!(
            (r_out - r_in).abs() < 0.01 * r_in,
            "1 kHz RMS changed: in {r_in:.4} out {r_out:.4}"
        );
        // Frequency: count zero crossings of the settled left channel over
        // the 0.1 s: 1 kHz -> ~200 crossings.
        let left: Vec<f32> = out.chunks(2).skip(64).map(|p| p[0]).collect();
        let mut zc = 0usize;
        for w in left.windows(2) {
            if (w[0] <= 0.0) != (w[1] <= 0.0) {
                zc += 1;
            }
        }
        let dur = left.len() as f64 / 48_000.0;
        let freq = zc as f64 / 2.0 / dur;
        assert!(
            (freq - 1_000.0).abs() < 30.0,
            "zero-crossing frequency {freq:.1} Hz, want ~1000"
        );
    }

    #[test]
    fn upsample_44k1_to_48k_keeps_a_1khz_tone() {
        let input = sine_pair(44_100, 1_000.0, 4_410 * 2, 0.0);
        let out = run(44_100, 48_000, &input, 511);
        let r_in = rms(&input, 0, 0);
        let r_out = rms(&out, 0, 64);
        assert!(
            (r_out - r_in).abs() < 0.02 * r_in,
            "RMS in {r_in:.4} out {r_out:.4}"
        );
    }

    #[test]
    fn constant_input_survives_with_exact_gain() {
        // DC is the XY picture size: the converter must not change it.
        for (src, dst) in [(96_000u32, 48_000u32), (48_000, 44_100), (44_100, 48_000)] {
            let src_samples = src as usize / 10;
            let mut input = Vec::with_capacity(2 * src_samples);
            for _ in 0..src_samples {
                input.push(0.4);
                input.push(-0.25);
            }
            let out = run(src, dst, &input, 300);
            // Skip the startup ramp and the flush tail: the settled middle
            // must be the same constant.
            let settled = &out[128..out.len() - 128];
            for p in settled.chunks(2) {
                assert!(
                    (p[0] - 0.4).abs() < 1.0e-4 && (p[1] + 0.25).abs() < 1.0e-4,
                    "{src}->{dst}: DC became {:?}",
                    p
                );
            }
        }
    }

    #[test]
    fn audio_above_the_destination_nyquist_is_rejected_not_aliased() {
        // 30 kHz at 96 kHz is above the 24 kHz Nyquist of a 48 kHz stream: it
        // must come out attenuated, not folded to 18 kHz.
        let input = sine_pair(96_000, 30_000.0, 9_600, 0.0);
        let out = run(96_000, 48_000, &input, 777);
        let r_in = rms(&input, 0, 0);
        let r_out = rms(&out, 0, 64);
        let db = 20.0 * (r_out / r_in).max(1.0e-12).log10();
        assert!(db < -40.0, "30 kHz alias rejection only {db:.1} dB");
    }

    #[test]
    fn stereo_link_is_exact() {
        // Same signal on both channels -> bit-identical output; opposite
        // phases -> exact sign; quadrature stays quadrature.
        let pairs = 4_800usize;
        let mut same = Vec::with_capacity(2 * pairs);
        let mut inv = Vec::with_capacity(2 * pairs);
        for n in 0..pairs {
            let th = 2.0 * PI * 700.0 * n as f64 / 96_000.0;
            let x = (0.5 * th.sin()) as f32;
            same.push(x);
            same.push(x);
            inv.push(x);
            inv.push(-x);
        }
        let out_same = run(96_000, 48_000, &same, 640);
        for p in out_same.chunks(2) {
            assert_eq!(p[0].to_bits(), p[1].to_bits(), "identical inputs diverged");
        }
        let out_inv = run(96_000, 48_000, &inv, 640);
        for p in out_inv.chunks(2) {
            assert_eq!(p[0].to_bits(), (-p[1]).to_bits(), "sign symmetry broken");
        }

        // Quadrature: correlation of L and R stays ~0.
        let quad = sine_pair(96_000, 700.0, pairs, 0.0);
        let out = run(96_000, 48_000, &quad, 1000);
        let mut dot = 0.0f64;
        let mut nl = 0.0f64;
        let mut nr = 0.0f64;
        for p in out.chunks(2).skip(64) {
            dot += f64::from(p[0]) * f64::from(p[1]);
            nl += f64::from(p[0]).powi(2);
            nr += f64::from(p[1]).powi(2);
        }
        let corr = dot / (nl.sqrt() * nr.sqrt());
        assert!(corr.abs() < 1.0e-2, "L/R correlation drifted to {corr:.4}");
    }

    #[test]
    fn stereo_skew_survives_the_conversion() {
        // R is L delayed by one input sample (the #1 geometric error). After
        // 2x downsampling that delay is exactly half an output sample, and the
        // phase difference between the channels is unchanged.
        let src = 96_000u32;
        let freq = 2_000.0;
        let pairs = 9_600usize;
        let mut input = Vec::with_capacity(2 * pairs);
        for n in 0..pairs {
            let l = (2.0 * PI * freq * n as f64 / src as f64).sin() as f32;
            let r = (2.0 * PI * freq * (n as f64 - 1.0) / src as f64).sin() as f32;
            input.push(l);
            input.push(r);
        }
        let out = run(src, 48_000, &input, 800);
        // Estimate the phase of each channel by quadrature demodulation at
        // 2 kHz over the settled output.
        let (mut cl, mut sl, mut cr, mut sr) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        for (i, p) in out.chunks(2).enumerate().skip(100) {
            let th = 2.0 * PI * freq * i as f64 / 48_000.0;
            cl += f64::from(p[0]) * th.cos();
            sl += f64::from(p[0]) * th.sin();
            cr += f64::from(p[1]) * th.cos();
            sr += f64::from(p[1]) * th.sin();
        }
        let pl = cl.atan2(sl);
        let pr = cr.atan2(sr);
        let mut dphi = pr - pl;
        while dphi > PI {
            dphi -= 2.0 * PI;
        }
        while dphi < -PI {
            dphi += 2.0 * PI;
        }
        // Expected: -2*pi*freq/96000 = -0.131 rad (the one-sample delay).
        let want = -2.0 * PI * freq / 96_000.0;
        assert!(
            (dphi - want).abs() < 0.01,
            "L/R phase difference {dphi:.4} rad, want {want:.4}"
        );
    }

    #[test]
    fn flush_then_process_continues_from_a_zeroed_past() {
        let mut rs = StereoResampler::new(96_000, 48_000).unwrap();
        let mut out = Vec::new();
        let block = sine_pair(96_000, 500.0, 1_600, 0.0);
        rs.process(&block, &mut out);
        rs.flush(&mut out);
        let first = out.len();
        assert_eq!((first / 2) as u64, rs.out_len(1_600));
        // A second stream continues without panicking and grows the output.
        rs.process(&block, &mut out);
        rs.flush(&mut out);
        assert_eq!((out.len() / 2) as u64, 2 * rs.out_len(1_600));
    }

    #[test]
    fn odd_trailing_sample_is_ignored() {
        let input = sine_pair(96_000, 500.0, 400, 0.0);
        let mut odd = input.clone();
        odd.push(0.9);
        let mut a = StereoResampler::new(96_000, 48_000).unwrap();
        let mut b = StereoResampler::new(96_000, 48_000).unwrap();
        let (mut oa, mut ob) = (Vec::new(), Vec::new());
        a.process(&odd, &mut oa);
        b.process(&input, &mut ob);
        a.flush(&mut oa);
        b.flush(&mut ob);
        assert_eq!(oa, ob, "an odd trailing sample must not change output");
    }

    #[test]
    fn max_out_len_bounds_every_block() {
        for (src, dst) in [(96_000u32, 48_000u32), (48_000, 44_100), (44_100, 48_000)] {
            let rs = StereoResampler::new(src, dst).unwrap();
            for &n in &[1usize, 7, 64, 1600, 4000] {
                let input = sine_pair(src, 440.0, n, 0.0);
                let mut r = StereoResampler::new(src, dst).unwrap();
                let mut out = Vec::new();
                r.process(&input, &mut out);
                assert!(
                    out.len() / 2 <= rs.max_out_len(n),
                    "{src}->{dst}: {n} in emitted {} pairs, bound {}",
                    out.len() / 2,
                    rs.max_out_len(n)
                );
            }
        }
    }
}
