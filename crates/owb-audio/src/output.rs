//! Output chain + crossfade.
use owb_core::frame::Frame;
use owb_dsp::filters::DcBlock;

/// Output conditioning applied to every frame before it leaves the device:
/// trim in dB, an optional DC blocker (corner in Hz), and a hard limiter.
///
/// Order per sample: `trim -> DC block -> hard limit`. Everything acts on the
/// interleaved `xy` signal only; `z` is the intensity/blanking channel (not an
/// audio signal) and is left untouched.
///
/// The configuration is a plain set of public fields, so the UI can move them
/// between callbacks. The DC blocker is rebuilt only when `dc_corner_hz`
/// changes (its state is per channel and survives every other parameter edit).
/// Defaults: `trim_db = 0.0`, `dc_corner_hz = None`, `limit = 1.0`.
pub struct OutputChain {
    /// Trim gain in dB (`0.0` = unity, `-6.0` = half amplitude).
    pub trim_db: f64,
    /// DC-blocker corner in Hz; `None` bypasses the blocker. 15.9 Hz is the
    /// recommended corner for an AC-coupled scope input.
    pub dc_corner_hz: Option<f64>,
    /// Hard limit on `|xy|`, linear full scale (`1.0` = full scale).
    pub limit: f64,
    /// Sample rate the DC blocker was designed at.
    fs: f64,
    /// One blocker per channel (x, y); `None` while bypassed.
    dc: Option<[DcBlock; 2]>,
    /// Bit pattern of `dc_corner_hz` the current blockers were built for, so a
    /// parameter edit is detectable without `f64` equality pitfalls.
    dc_built_for: Option<u64>,
}

impl OutputChain {
    /// Chain at `fs` with a flat (unity, bypassed) configuration.
    pub fn new(fs: f64) -> Self {
        Self {
            trim_db: 0.0,
            dc_corner_hz: None,
            limit: 1.0,
            fs,
            dc: None,
            dc_built_for: None,
        }
    }

    /// Apply trim, the optional DC block and the hard limiter in place.
    ///
    /// Total by construction: unusable parameters fall back to a sane value and
    /// a non-finite input sample is read as silence, so no NaN/Inf ever leaves
    /// the chain (that would poison a DAC).
    pub fn process(&mut self, frame: &mut Frame) {
        self.sync_dc();
        let gain = self.gain();
        let limit = self.limit_linear();
        // `limit` is finite and non-negative here, so the f32 clamp bounds are
        // ordered: `clamp` cannot panic.
        let limit32 = limit as f32;

        let mut dc = self.dc.as_mut();
        for (i, sample) in frame.xy.iter_mut().enumerate() {
            // Non-finite input would poison the blocker state: read it as 0.
            let x = if sample.is_finite() {
                f64::from(*sample)
            } else {
                0.0
            };
            let mut v = x * gain;
            if let Some(filters) = dc.as_deref_mut() {
                // x and y are separate signals; each keeps its own state.
                v = filters[i & 1].process(v);
            }
            if !v.is_finite() {
                v = 0.0;
            }
            *sample = (v as f32).clamp(-limit32, limit32);
        }
    }

    /// Linear trim gain; a non-finite or overflowing `trim_db` means unity
    /// rather than a muted or poisoned chain.
    fn gain(&self) -> f64 {
        if self.trim_db.is_finite() {
            let g = 10f64.powf(self.trim_db / 20.0);
            if g.is_finite() {
                return g;
            }
        }
        1.0
    }

    /// Non-negative finite limit; anything else (negative, NaN, infinite)
    /// falls back to full scale.
    fn limit_linear(&self) -> f64 {
        if self.limit.is_finite() && self.limit >= 0.0 {
            self.limit
        } else {
            1.0
        }
    }

    /// Build / rebuild the per-channel blockers when the corner changes.
    /// Rebuilding drops the old state, which is the honest thing to do: the
    /// filters are different filters.
    fn sync_dc(&mut self) {
        let want = self.dc_corner_hz.map(f64::to_bits);
        if want == self.dc_built_for {
            return;
        }
        self.dc_built_for = want;
        self.dc = self.dc_corner_hz.map(|corner| {
            // `DcBlock::new` is total: a nonsense corner degrades to r = 0
            // (a first difference, still exactly zero DC gain).
            [DcBlock::new(self.fs, corner), DcBlock::new(self.fs, corner)]
        });
    }
}

/// Linear crossfade between two equal-length frames: out = (1-t)*a + t*b, t clamped
/// to [0,1]. Result length = the shorter of the two (documented).
///
/// `t` outside `[0, 1]` is clamped (`NaN` reads as 0, i.e. "still on `a`"), so
/// the endpoints are exact: `t = 0` returns `a`'s samples bit for bit and
/// `t = 1` returns `b`'s.
///
/// Metadata: `index` comes from `a` (the slot being played), `generation` from
/// `b` (the generation this blend is moving to), `z` is blended only when both
/// inputs carry one — a missing `z` on either side means the result has none.
pub fn crossfade(a: &Frame, b: &Frame, t: f64) -> Frame {
    let t = if t.is_nan() { 0.0 } else { t.clamp(0.0, 1.0) };
    let n = a.n.min(b.n);

    // Frames are `2 * n` interleaved samples by contract; a malformed one is
    // cut to the shortest available payload instead of panicking on an index.
    let samples = (2 * n as usize).min(a.xy.len()).min(b.xy.len());
    let pairs = samples / 2;
    let mut out = Frame::new(a.index, pairs as u32);
    out.generation = b.generation;
    for i in 0..2 * pairs {
        out.xy[i] = blend(a.xy[i], b.xy[i], t);
    }

    if let (Some(za), Some(zb)) = (a.z.as_ref(), b.z.as_ref()) {
        let len = out.n as usize;
        if za.len() >= len && zb.len() >= len {
            out.z = Some((0..len).map(|i| blend(za[i], zb[i], t)).collect());
        }
    }
    out
}

/// `(1 - t) * a + t * b` in f64, stored back as f32. Exact at `t = 0` / `t = 1`
/// because the f32 -> f64 -> f32 round trip is lossless.
fn blend(a: f32, b: f32, t: f64) -> f32 {
    (((1.0 - t) * f64::from(a)) + (t * f64::from(b))) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 48_000.0;

    /// Frame with `n` samples of a constant `amp` on both channels.
    fn constant_frame(index: u64, n: u32, amp: f32) -> Frame {
        Frame::from_xy(index, n, vec![amp; 2 * n as usize])
    }

    #[test]
    fn output_defaults_are_unity() {
        let mut chain = OutputChain::new(FS);
        assert_eq!(chain.trim_db, 0.0);
        assert_eq!(chain.dc_corner_hz, None);
        assert_eq!(chain.limit, 1.0);

        let mut f = Frame::from_xy(0, 3, vec![0.25, -0.25, 0.5, -0.5, 0.99, -0.99]);
        let before = f.clone();
        chain.process(&mut f);
        assert_eq!(f, before, "flat chain must be bit-transparent");
    }

    #[test]
    fn output_trim_minus_six_db_halves_amplitude() {
        let mut chain = OutputChain::new(FS);
        chain.trim_db = -6.0;
        // Keep the limiter out of the way: the point here is the trim alone.
        chain.limit = 4.0;

        let mut f = Frame::from_xy(0, 2, vec![1.0, -0.5, 0.25, -1.0]);
        let before = f.xy.clone();
        chain.process(&mut f);

        let gain = 10f64.powf(-6.0 / 20.0);
        assert!((gain - 0.501_187).abs() < 1.0e-6, "sanity: gain is {gain}");
        for (got, want) in f.xy.iter().zip(before.iter()) {
            let want = (f64::from(*want) * gain) as f32;
            assert!((*got - want).abs() < 1.0e-6, "{got} != {want}");
        }
        // -6 dB is a factor 2 in amplitude: "halves" (exactly 10^(-6/20) =
        // 0.50119, i.e. half to within 0.12 %).
        let ratio = f.xy[0] / before[0];
        assert!((ratio - 0.5).abs() < 2.0e-3, "ratio {ratio} is not ~0.5");

        // ... and +6 dB is a factor 2 the other way (0.25 -> 0.4988).
        let up = 10f64.powf(6.0 / 20.0);
        chain.trim_db = 6.0;
        let mut f = Frame::from_xy(0, 1, vec![0.25, -0.25]);
        chain.process(&mut f);
        assert!(
            (f64::from(f.xy[0]) - 0.25 * up).abs() < 1.0e-6,
            "got {}",
            f.xy[0]
        );
        assert!(
            (f64::from(f.xy[1]) + 0.25 * up).abs() < 1.0e-6,
            "got {}",
            f.xy[1]
        );
        assert!(
            (f64::from(f.xy[0]) / 0.25 - 2.0).abs() < 5.0e-3,
            "got {}",
            f.xy[0]
        );
    }

    #[test]
    fn output_dc_block_removes_offset_over_one_second() {
        let mut chain = OutputChain::new(FS);
        chain.dc_corner_hz = Some(15.9);

        // One second of constant 0.5 offset, in 48-sample frames.
        let n = 48u32;
        let frames = (FS as u32 / n) as u64; // 1000 frames = 1 s
        let mut first = None;
        let mut last = 0.0f32;
        for k in 0..frames {
            let mut f = constant_frame(k, n, 0.5);
            chain.process(&mut f);
            assert!(f.xy.iter().all(|v| v.is_finite()), "frame {k} went NaN");
            first.get_or_insert(f.xy[0]);
            last = f.xy[0];
        }

        assert!(
            (first.expect("at least one frame") - 0.5).abs() < 1.0e-6,
            "the blocker starts transparent"
        );
        assert!(last.abs() < 1.0e-6, "DC offset still {last} after 1 s");
    }

    #[test]
    fn output_dc_block_can_be_switched_off_and_back_on() {
        let mut chain = OutputChain::new(FS);
        chain.dc_corner_hz = Some(15.9);
        let mut f = constant_frame(0, 1, 0.5);
        chain.process(&mut f);
        assert!((f.xy[0] - 0.5).abs() < 1.0e-6);

        // Bypassed again: the offset is back untouched.
        chain.dc_corner_hz = None;
        let mut f = constant_frame(1, 1, 0.5);
        chain.process(&mut f);
        assert_eq!(f.xy, vec![0.5, 0.5]);

        // A new corner rebuilds the blockers and still blocks DC.
        chain.dc_corner_hz = Some(20.0);
        let mut last = 0.0f32;
        for k in 0..1_000u64 {
            let mut f = constant_frame(k, 48, 0.5);
            chain.process(&mut f);
            last = f.xy[0];
        }
        assert!(last.abs() < 1.0e-3, "rebuilt blocker left {last}");
    }

    #[test]
    fn output_limit_clamps_two_to_one() {
        let mut chain = OutputChain::new(FS);

        let mut f = Frame::from_xy(0, 2, vec![2.0, -2.0, 1.0, -0.5]);
        chain.process(&mut f);
        assert_eq!(f.xy, vec![1.0, -1.0, 1.0, -0.5], "2.0 must clamp to 1.0");

        chain.limit = 0.25;
        let mut f = Frame::from_xy(0, 1, vec![2.0, -2.0]);
        chain.process(&mut f);
        assert_eq!(f.xy, vec![0.25, -0.25]);

        chain.limit = 0.0; // full mute
        let mut f = Frame::from_xy(0, 1, vec![0.5, -0.5]);
        chain.process(&mut f);
        assert_eq!(f.xy, vec![0.0, -0.0]);
    }

    #[test]
    fn output_chain_is_stable_over_1000_frames() {
        let mut chain = OutputChain::new(FS);
        chain.trim_db = -3.0;
        chain.dc_corner_hz = Some(15.9);
        chain.limit = 1.0;

        let n = 16u32;
        for k in 0..1_000u64 {
            let mut xy = Vec::with_capacity(2 * n as usize);
            for i in 0..n {
                let ph = (k as f64 * n as f64 + i as f64) * 0.07;
                xy.push((0.6 * ph.sin()) as f32);
                xy.push((0.6 * (ph * 1.3).cos()) as f32);
            }
            let mut f = Frame::from_xy(k, n, xy);
            chain.process(&mut f);
            for v in &f.xy {
                assert!(v.is_finite(), "frame {k} produced {v}");
                assert!(v.abs() <= 1.0, "frame {k} broke the limit with {v}");
            }
        }
    }

    #[test]
    fn output_nonfinite_input_and_parameters_stay_finite() {
        let mut chain = OutputChain::new(FS);
        chain.trim_db = f64::NAN;
        chain.dc_corner_hz = Some(f64::NAN);
        chain.limit = f64::NAN;

        let mut f = Frame::from_xy(0, 2, vec![f32::NAN, f32::INFINITY, 0.5, -0.5]);
        chain.process(&mut f);
        assert!(f.xy.iter().all(|v| v.is_finite()), "xy = {:?}", f.xy);
        // NaNs read as silence; sane samples still pass (NaN corner -> r = 0,
        // i.e. a first difference, which is transparent on a clean signal).
        assert_eq!(f.xy[0], 0.0);
        assert_eq!(f.xy[1], 0.0);
        assert_eq!(f.xy[2], 0.5);
        assert_eq!(f.xy[3], -0.5);
    }

    #[test]
    fn output_crossfade_endpoints_and_clamping() {
        let a = Frame::from_xy(5, 3, vec![-1.0, 0.0, 0.5, 1.0, 0.0, -1.0]);
        let b = Frame::from_xy(9, 3, vec![1.0, 0.0, 0.25, -1.0, 0.5, 1.0]);

        let at0 = crossfade(&a, &b, 0.0);
        assert_eq!(at0.xy, a.xy, "t=0 is exactly a");
        assert_eq!(at0.index, a.index);
        assert_eq!(at0.n, a.n);

        let at1 = crossfade(&a, &b, 1.0);
        assert_eq!(at1.xy, b.xy, "t=1 is exactly b");
        assert_eq!(at1.index, a.index, "index still comes from a");

        let mid = crossfade(&a, &b, 0.5);
        for (i, v) in mid.xy.iter().enumerate() {
            let want = 0.5 * (f64::from(a.xy[i]) + f64::from(b.xy[i]));
            assert!((f64::from(*v) - want).abs() < 1.0e-6, "sample {i} = {v}");
        }

        // Out-of-range t is clamped, not extrapolated.
        assert_eq!(crossfade(&a, &b, -2.0).xy, a.xy);
        assert_eq!(crossfade(&a, &b, 7.5).xy, b.xy);
        assert_eq!(crossfade(&a, &b, f64::NAN).xy, a.xy);
    }

    #[test]
    fn output_crossfade_uses_shorter_length_and_blends_z() {
        let mut a = Frame::new(1, 4);
        a.z = Some(vec![0.0, 0.2, 0.4, 0.6]);
        let mut b = Frame::new(2, 2);
        b.xy = vec![1.0; 4];
        b.z = Some(vec![1.0, 1.0]);

        let out = crossfade(&a, &b, 0.5);
        assert_eq!(out.n, 2, "length is min(a.n, b.n)");
        assert_eq!(out.xy, vec![0.5, 0.5, 0.5, 0.5]);
        assert_eq!(out.index, 1, "index from a");
        assert_eq!(out.generation, b.generation, "generation from b");
        let z = out.z.expect("both inputs carry z");
        assert_eq!(z.len(), out.n as usize);
        assert!((z[0] - 0.5).abs() < 1.0e-6, "z[0] = {}", z[0]);
        assert!((z[1] - 0.6).abs() < 1.0e-6, "z[1] = {}", z[1]);

        // z only on one side: the result has none.
        let mut only_a = Frame::new(3, 2);
        only_a.z = Some(vec![1.0, 1.0]);
        let out = crossfade(&only_a, &Frame::new(4, 2), 0.5);
        assert!(out.z.is_none(), "z cannot be blended from one side");
    }
}
