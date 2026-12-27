//! Shape × music mixer — the per-channel sum of the shape pair and the stereo music
//! pair, plus the smoothed gains a live automation lane needs.
//!
//! OWB's output pair is the oscilloscope deflection: channel 0 is X, channel 1 is Y
//! (`Frame.xy` interleaved). The mixer adds a music signal into that same pair, sample
//! for sample:
//!
//! ```text
//! X[i] = shape_x[i] * shape[0] + music_l[i] * music[0]
//! Y[i] = shape_y[i] * shape[1] + music_r[i] * music[1]
//! ```
//!
//! One gain per channel of each source: `shape` = `[X, Y]`, `music` = `[left -> X,
//! right -> Y]`. There is no channel swap — music left always lands on X and right on
//! Y, the same convention the WAV writes.
//!
//! Everything here is sample-indexed and allocation-free: the offline renderer calls
//! [`mix_into`] once per frame with the matching slice of the music bed, and the live
//! paths call the same function per block — the parity between the two is an equality
//! of the mixed samples. Non-finite samples and gains read as 0 (the repo's DSP rule:
//! never let a NaN poison the stream).

/// Gains of the mixer, one per channel of each source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MixGains {
    /// Gain on the shape deflection channels: `[X, Y]`.
    pub shape: [f32; 2],
    /// Gain on the music channels: `[left -> X, right -> Y]`.
    pub music: [f32; 2],
}

impl MixGains {
    /// The shape alone at unity: the mixer switched off.
    pub const SHAPE_ONLY: Self = Self {
        shape: [1.0, 1.0],
        music: [0.0, 0.0],
    };
    /// Both sources at unity: `shape + music`.
    pub const SUM: Self = Self {
        shape: [1.0, 1.0],
        music: [1.0, 1.0],
    };

    /// Explicit per-channel gains.
    pub const fn new(shape: [f32; 2], music: [f32; 2]) -> Self {
        Self { shape, music }
    }

    /// The gains with every non-finite entry read as 0.
    pub fn sanitised(self) -> Self {
        Self {
            shape: [finite(self.shape[0]), finite(self.shape[1])],
            music: [finite(self.music[0]), finite(self.music[1])],
        }
    }
}

impl Default for MixGains {
    fn default() -> Self {
        Self::SHAPE_ONLY
    }
}

#[inline]
fn finite(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

/// Mix `music` into the shape `xy` in place, per channel.
///
/// `xy` is interleaved X/Y (an even length); `music` is interleaved L/R. When `music`
/// is shorter than `xy` the rest plays the shape alone (a music bed that ended, a frame
/// past the end of the file) and the shape gain still applies to every sample. An odd
/// trailing sample of either slice is ignored. Non-finite input reads as 0.
pub fn mix_into(xy: &mut [f32], music: &[f32], gains: MixGains) {
    let gains = gains.sanitised();
    let pairs = xy.len() / 2;
    let mpairs = music.len() / 2;
    for i in 0..pairs {
        let sx = finite(xy[2 * i]);
        let sy = finite(xy[2 * i + 1]);
        let (ml, mr) = if i < mpairs {
            (finite(music[2 * i]), finite(music[2 * i + 1]))
        } else {
            (0.0, 0.0)
        };
        xy[2 * i] = sx * gains.shape[0] + ml * gains.music[0];
        xy[2 * i + 1] = sy * gains.shape[1] + mr * gains.music[1];
    }
}

/// Per-sample linear gain ramp — what a live mixer uses so a stepped gain (a DAW
/// parameter, a CC jump, a target set once per frame) never clicks.
///
/// [`RampedGains::set`] starts a linear ramp to the new target over `ramp_samples`
/// samples; [`RampedGains::next`] returns the gains for one sample (the value after
/// the step). `ramp_samples == 0` makes every change instantaneous — the offline
/// parity case, where the gains are constant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RampedGains {
    current: MixGains,
    target: MixGains,
    step: [f32; 4],
    left: u32,
    total: u32,
}

impl RampedGains {
    /// Gains starting (and settled) at `gains`; ramps last `ramp_samples` samples.
    pub fn new(gains: MixGains, ramp_samples: u32) -> Self {
        let g = gains.sanitised();
        Self {
            current: g,
            target: g,
            step: [0.0; 4],
            left: 0,
            total: ramp_samples,
        }
    }

    /// Ramp length in samples (`0` = every change is a step).
    pub fn ramp_samples(&self) -> u32 {
        self.total
    }

    /// The gains in force right now (what the last [`RampedGains::next`] returned).
    pub fn current(&self) -> MixGains {
        self.current
    }

    /// The gains being ramped to.
    pub fn target(&self) -> MixGains {
        self.target
    }

    /// `true` when no ramp is running (the current gains equal the target).
    pub fn is_settled(&self) -> bool {
        self.left == 0
    }

    /// Aim at `target`: a linear ramp from the current value over `ramp_samples`
    /// samples, or an immediate step when the ramp length is 0 (or the target is the
    /// current value). A ramp already running is abandoned from where it got to.
    pub fn set(&mut self, target: MixGains) {
        let t = target.sanitised();
        self.target = t;
        if self.total == 0 || t == self.current {
            self.current = t;
            self.left = 0;
            self.step = [0.0; 4];
            return;
        }
        let n = self.total as f32;
        self.step = [
            (t.shape[0] - self.current.shape[0]) / n,
            (t.shape[1] - self.current.shape[1]) / n,
            (t.music[0] - self.current.music[0]) / n,
            (t.music[1] - self.current.music[1]) / n,
        ];
        self.left = self.total;
    }

    /// Advance one sample and return the gains to use for it.
    pub fn next(&mut self) -> MixGains {
        if self.left > 0 {
            self.left -= 1;
            if self.left == 0 {
                self.current = self.target;
            } else {
                self.current.shape[0] += self.step[0];
                self.current.shape[1] += self.step[1];
                self.current.music[0] += self.step[2];
                self.current.music[1] += self.step[3];
            }
        }
        self.current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_into_sums_each_channel_with_its_own_gain() {
        // 3 pairs of shape and music.
        let mut xy = vec![0.1, 0.2, -0.3, 0.4, 0.5, -0.6];
        let music = vec![0.3, 0.4, 0.1, -0.2, -0.5, 0.6];
        let gains = MixGains::new([1.0, 0.5], [0.25, 2.0]);
        mix_into(&mut xy, &music, gains);
        let want = [
            0.1 * 1.0 + 0.3 * 0.25, // X: shape_x*gs0 + music_l*gm0
            0.2 * 0.5 + 0.4 * 2.0,  // Y: shape_y*gs1 + music_r*gm1
            -0.3 * 1.0 + 0.1 * 0.25,
            0.4 * 0.5 + -0.2 * 2.0,
            0.5 * 1.0 + -0.5 * 0.25,
            -0.6 * 0.5 + 0.6 * 2.0,
        ];
        for (i, (got, want)) in xy.iter().zip(want).enumerate() {
            assert!(
                (got - want).abs() < 1.0e-6,
                "sample {i}: got {got}, want {want}"
            );
        }
    }

    #[test]
    fn shape_only_is_the_identity_and_scales_per_channel() {
        let mut xy = vec![0.25, -0.5];
        mix_into(&mut xy, &[0.9, 0.9], MixGains::SHAPE_ONLY);
        assert_eq!(xy, vec![0.25, -0.5], "music gain 0 leaves the shape alone");

        let mut xy = vec![0.25, -0.5];
        mix_into(&mut xy, &[], MixGains::new([0.5, 2.0], [1.0, 1.0]));
        assert_eq!(xy, vec![0.125, -1.0], "shape gain is per channel");
    }

    #[test]
    fn short_music_plays_the_shape_alone_but_still_gains_it() {
        let mut xy = vec![0.2, 0.4, 0.6, 0.8];
        // One music pair only: the second pair has no music.
        mix_into(&mut xy, &[0.1, 0.1], MixGains::new([0.5, 0.5], [1.0, 1.0]));
        assert!((xy[0] - (0.2 * 0.5 + 0.1)).abs() < 1e-6);
        assert!((xy[1] - (0.4 * 0.5 + 0.1)).abs() < 1e-6);
        assert!((xy[2] - 0.3).abs() < 1e-6, "shape alone, still scaled");
        assert!((xy[3] - 0.4).abs() < 1e-6);
        // Empty music with SHAPE_ONLY gains is a no-op.
        let mut xy = vec![0.2, 0.4];
        mix_into(&mut xy, &[], MixGains::SHAPE_ONLY);
        assert_eq!(xy, vec![0.2, 0.4]);
    }

    #[test]
    fn non_finite_samples_and_gains_read_as_zero() {
        let mut xy = vec![f32::NAN, 0.5, f32::INFINITY, -0.25];
        let music = vec![0.5, 0.5, 0.5, f32::NAN];
        mix_into(&mut xy, &music, MixGains::SUM);
        assert_eq!(xy[0], 0.5, "NaN shape + music");
        assert_eq!(xy[1], 1.0);
        assert_eq!(xy[2], 0.5, "Inf shape reads as 0");
        assert_eq!(xy[3], -0.25, "NaN music reads as 0");

        let mut xy = vec![0.5, 0.5];
        mix_into(
            &mut xy,
            &[0.5, 0.5],
            MixGains::new([f32::NAN, 1.0], [1.0, 0.0]),
        );
        assert_eq!(xy, vec![0.5, 0.5], "a NaN gain sanitises to 0");
        assert_eq!(
            MixGains::new([f32::INFINITY, 1.0], [f32::NAN, 0.0]).sanitised(),
            MixGains::new([0.0, 1.0], [0.0, 0.0])
        );
    }

    #[test]
    fn odd_trailing_sample_is_ignored() {
        let mut xy = vec![0.25, -0.25, 9.0];
        mix_into(&mut xy, &[0.0, 0.0], MixGains::SUM);
        assert_eq!(xy, vec![0.25, -0.25, 9.0], "the odd tail is untouched");
    }

    #[test]
    fn ramp_reaches_the_target_and_settles() {
        let mut ramp = RampedGains::new(MixGains::SHAPE_ONLY, 4);
        assert!(ramp.is_settled());
        assert_eq!(ramp.current(), MixGains::SHAPE_ONLY);

        ramp.set(MixGains::SUM);
        assert!(!ramp.is_settled());
        let mut last = ramp.current();
        let mut seen = Vec::new();
        while !ramp.is_settled() {
            last = ramp.next();
            seen.push(last);
        }
        assert_eq!(seen.len(), 4, "ramp length is 4 samples: {seen:?}");
        assert_eq!(last, MixGains::SUM, "lands exactly on the target");
        for (i, g) in seen.iter().enumerate() {
            let want = (i + 1) as f32 / 4.0;
            assert!(
                (g.music[0] - want).abs() < 1e-6,
                "music gain at step {i}: {g:?}"
            );
            assert!((g.music[1] - want).abs() < 1e-6);
            assert_eq!(g.shape, [1.0, 1.0], "shape gain unchanged during the ramp");
        }
        // After settling, next() keeps returning the target.
        assert_eq!(ramp.next(), MixGains::SUM);
        assert!(ramp.is_settled());
    }

    #[test]
    fn zero_length_ramp_steps_and_retarget_mid_ramp_is_continuous() {
        let mut ramp = RampedGains::new(MixGains::SHAPE_ONLY, 0);
        ramp.set(MixGains::new([0.5, 0.5], [1.0, 1.0]));
        assert!(ramp.is_settled(), "ramp length 0 is an instant step");
        assert_eq!(ramp.current(), MixGains::new([0.5, 0.5], [1.0, 1.0]));

        // Mid-ramp retarget starts from the current value: no jump.
        let mut ramp = RampedGains::new(MixGains::SHAPE_ONLY, 8);
        ramp.set(MixGains::SUM);
        let two = ramp.next();
        ramp.next();
        let mid = ramp.current();
        assert!(
            mid.music[0] > 0.0 && mid.music[0] < 1.0,
            "mid-ramp: {mid:?}"
        );
        ramp.set(MixGains::SHAPE_ONLY);
        let next = ramp.next();
        assert!(next.music[0] >= 0.0, "continues from {mid:?}, got {next:?}");
        assert!(next.music[0] <= mid.music[0] + 1e-6, "ramping down");
        assert!(two.music[0] <= next.music[0] + 1e-6);
        for _ in 0..16 {
            ramp.next();
        }
        assert_eq!(ramp.current(), MixGains::SHAPE_ONLY);
        assert!(ramp.is_settled());
    }
}
