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
//!
//! The Rack mixer's fader stage sits on top of the same arithmetic: [`FaderLaw`],
//! [`fader`], [`db_to_gain`] and [`rack_gains`] turn the registry values (channel gains
//! in dB, crossfade position and law, channel-B presence, mute) into a [`MixGains`]
//! for [`mix_into`].

use std::fmt;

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

/// The crossfade law: linear, equal-power (cos/sin) or smoothstep, selected by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FaderLaw {
    /// `a = 1 − x`, `b = x` — constant gain: correlated material stays flat.
    Linear,
    /// `a = cos(x·π/2)`, `b = sin(x·π/2)` — constant power: the mixer-desk law.
    EqualPower,
    /// `s = x²(3 − 2x)`, `a = 1 − s`, `b = s` — smoothstep (the default): zero slope
    /// at both ends, so there is no slope jump at an end stop.
    #[default]
    Smooth,
}

impl FaderLaw {
    /// Canonical name, as the `mix.law` registry values spell it.
    pub const fn name(self) -> &'static str {
        match self {
            FaderLaw::Linear => "linear",
            FaderLaw::EqualPower => "equal_power",
            FaderLaw::Smooth => "smooth",
        }
    }

    /// Parse a canonical law name; `None` for anything else.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "linear" => Some(FaderLaw::Linear),
            "equal_power" => Some(FaderLaw::EqualPower),
            "smooth" => Some(FaderLaw::Smooth),
            _ => None,
        }
    }
}

impl fmt::Display for FaderLaw {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Fader pair `(a, b)` for `x ∈ [0, 1]` under `law`.
///
/// All three laws give exactly `(1, 0)` at `x = 0` and `(0, 1)` at `x = 1`, so the
/// default fader position (`xfade = 0`) is the identity for every law. `x` is clamped
/// into `[0, 1]`; a non-finite `x` reads as `0` (the identity end).
pub fn fader(law: FaderLaw, x: f32) -> (f32, f32) {
    let x = if x.is_finite() {
        x.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if x <= 0.0 {
        return (1.0, 0.0);
    }
    if x >= 1.0 {
        return (0.0, 1.0);
    }
    match law {
        FaderLaw::Linear => (1.0 - x, x),
        FaderLaw::EqualPower => {
            let angle = x * std::f32::consts::FRAC_PI_2;
            (angle.cos(), angle.sin())
        }
        FaderLaw::Smooth => {
            let s = x * x * (3.0 - 2.0 * x);
            (1.0 - s, s)
        }
    }
}

/// dB → linear gain: `db <= -60.0` (or non-finite) is `0.0` — the off detent — else
/// `10^(db / 20)` (`0 dB` = 1.0, `−6.02 dB` = 0.5, `+6.02 dB` = 2.0, `+12 dB` ≈ 3.981).
pub fn db_to_gain(db: f32) -> f32 {
    if !db.is_finite() || db <= -60.0 {
        0.0
    } else {
        10.0_f32.powf(db / 20.0)
    }
}

/// The mixer gains for `(db_a, db_b, x, law, has_b, mute)`.
///
/// `shape` is `[g(db_a)·a, g(db_a)·a]` on both deflection channels and `music` is
/// `[g(db_b)·b, g(db_b)·b]` (channel B's left lands on X and its right on Y through
/// [`mix_into`]). With `has_b == false` channel B is absent, so the fader has nothing
/// to cross to: the crossfade pair is ignored on both sides (`a = 1`, `b = 0`) and the
/// result is `[g(db_a), g(db_a)]` / `[0, 0]` whatever the fader says; `mute == true`
/// makes all four gains `0` (silence everywhere).
pub fn rack_gains(
    db_a: f32,
    db_b: f32,
    x: f32,
    law: FaderLaw,
    has_b: bool,
    mute: bool,
) -> MixGains {
    if mute {
        return MixGains::new([0.0, 0.0], [0.0, 0.0]);
    }
    let (a, b) = fader(law, x);
    let shape = db_to_gain(db_a) * if has_b { a } else { 1.0 };
    let music = if has_b { db_to_gain(db_b) * b } else { 0.0 };
    MixGains::new([shape, shape], [music, music]).sanitised()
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

    const LAWS: [FaderLaw; 3] = [FaderLaw::Linear, FaderLaw::EqualPower, FaderLaw::Smooth];

    #[test]
    fn fader_matches_the_spec_table() {
        // (x, law, a, b) from the mixer design table.
        let rows: &[(f32, FaderLaw, f32, f32)] = &[
            (0.0, FaderLaw::Linear, 1.0, 0.0),
            (0.25, FaderLaw::Linear, 0.75, 0.25),
            (0.5, FaderLaw::Linear, 0.5, 0.5),
            (0.75, FaderLaw::Linear, 0.25, 0.75),
            (1.0, FaderLaw::Linear, 0.0, 1.0),
            (0.0, FaderLaw::EqualPower, 1.0, 0.0),
            (0.25, FaderLaw::EqualPower, 0.924, 0.383),
            (0.5, FaderLaw::EqualPower, 0.707, 0.707),
            (0.75, FaderLaw::EqualPower, 0.383, 0.924),
            (1.0, FaderLaw::EqualPower, 0.0, 1.0),
            (0.0, FaderLaw::Smooth, 1.0, 0.0),
            (0.25, FaderLaw::Smooth, 0.844, 0.156),
            (0.5, FaderLaw::Smooth, 0.5, 0.5),
            (0.75, FaderLaw::Smooth, 0.156, 0.844),
            (1.0, FaderLaw::Smooth, 0.0, 1.0),
        ];
        for &(x, law, want_a, want_b) in rows {
            let (a, b) = fader(law, x);
            assert!(
                (a - want_a).abs() < 1e-3 && (b - want_b).abs() < 1e-3,
                "{law:?} at x={x}: got ({a}, {b}), want ({want_a}, {want_b})"
            );
        }
    }

    #[test]
    fn fader_endpoints_are_exact_for_every_law() {
        for law in LAWS {
            assert_eq!(fader(law, 0.0), (1.0, 0.0), "{law:?} at 0");
            assert_eq!(fader(law, 1.0), (0.0, 1.0), "{law:?} at 1");
        }
    }

    #[test]
    fn fader_clamps_out_of_range_and_non_finite_x() {
        for law in LAWS {
            assert_eq!(fader(law, -0.5), (1.0, 0.0), "{law:?}");
            assert_eq!(fader(law, 1.5), (0.0, 1.0), "{law:?}");
            assert_eq!(fader(law, f32::NAN), (1.0, 0.0), "{law:?}");
            assert_eq!(fader(law, f32::INFINITY), (1.0, 0.0), "{law:?}");
            assert_eq!(fader(law, f32::NEG_INFINITY), (1.0, 0.0), "{law:?}");
        }
    }

    #[test]
    fn fader_law_names_round_trip() {
        assert_eq!(FaderLaw::default(), FaderLaw::Smooth);
        for law in LAWS {
            assert_eq!(FaderLaw::parse(law.name()), Some(law));
            assert_eq!(law.to_string(), law.name());
        }
        assert_eq!(FaderLaw::parse("linear "), None);
        assert_eq!(FaderLaw::parse("Smooth"), None);
        assert_eq!(FaderLaw::parse("cubic"), None);
    }

    #[test]
    fn db_to_gain_matches_the_spec() {
        assert_eq!(db_to_gain(-60.0), 0.0, "-60 dB is the off detent");
        assert_eq!(db_to_gain(-60.5), 0.0, "below -60 is off");
        assert_eq!(db_to_gain(-80.0), 0.0);
        assert_eq!(db_to_gain(f32::NAN), 0.0, "NaN reads as off");
        assert_eq!(db_to_gain(f32::INFINITY), 0.0, "non-finite reads as off");
        assert_eq!(db_to_gain(f32::NEG_INFINITY), 0.0);

        assert!((db_to_gain(0.0) - 1.0).abs() < 1e-6, "0 dB = unity");
        assert!((db_to_gain(-6.0206) - 0.5).abs() < 1e-4, "-6.02 dB = 0.5");
        assert!((db_to_gain(6.0206) - 2.0).abs() < 1e-4, "+6.02 dB = 2.0");
        assert!((db_to_gain(12.0) - 3.981).abs() < 1e-3, "+12 dB ≈ 3.981");
    }

    #[test]
    fn rack_gains_identity_at_default_for_every_law() {
        for law in LAWS {
            let g = rack_gains(0.0, 0.0, 0.0, law, false, false);
            assert_eq!(g, MixGains::SHAPE_ONLY, "{law:?} with B absent");
            let g = rack_gains(0.0, 12.0, 0.0, law, true, false);
            assert_eq!(
                g,
                MixGains::SHAPE_ONLY,
                "{law:?}: fader at 0 keeps B out even with B present"
            );
        }
    }

    #[test]
    fn rack_gains_absent_b_forces_music_zero() {
        // With channel B absent the fader has nothing to cross to: the shape gain is
        // the channel-A gain alone (a = 1), for every law and every fader position.
        for law in LAWS {
            for x in [0.0, 0.25, 0.5, 0.75, 1.0] {
                let g = rack_gains(0.0, 12.0, x, law, false, false);
                assert_eq!(g.music, [0.0, 0.0], "{law:?} at x={x}");
                assert!(
                    (g.shape[0] - 1.0).abs() < 1e-6,
                    "{law:?} at x={x}: fader ignored with B absent: {g:?}"
                );
                assert_eq!(g.shape[1], g.shape[0], "both deflection channels");
                let g = rack_gains(-6.0206, 12.0, x, law, false, false);
                assert!(
                    (g.shape[0] - 0.5).abs() < 1e-4,
                    "{law:?} at x={x}: A gain alone: {g:?}"
                );
            }
        }
    }

    #[test]
    fn rack_gains_applies_db_gains_and_the_law() {
        // Unity A, +6.02 dB (×2) B, fader at the midpoint: the law sets both sides.
        let g = rack_gains(0.0, 6.0206, 0.5, FaderLaw::Smooth, true, false);
        assert!((g.shape[0] - 0.5).abs() < 1e-5);
        assert!((g.shape[1] - 0.5).abs() < 1e-5);
        assert!((g.music[0] - 1.0).abs() < 1e-4);
        assert!((g.music[1] - 1.0).abs() < 1e-4);

        let g = rack_gains(0.0, 0.0, 0.5, FaderLaw::EqualPower, true, false);
        let half_power = std::f32::consts::FRAC_1_SQRT_2;
        assert!((g.shape[0] - half_power).abs() < 1e-6);
        assert!((g.shape[1] - half_power).abs() < 1e-6);
        assert!((g.music[0] - half_power).abs() < 1e-6);
        assert!((g.music[1] - half_power).abs() < 1e-6);

        // -6.02 dB is ×0.5 on A; the off detent silences each channel in turn.
        let g = rack_gains(-6.0206, 0.0, 0.0, FaderLaw::Linear, true, false);
        assert!((g.shape[0] - 0.5).abs() < 1e-4);
        assert!((g.shape[1] - 0.5).abs() < 1e-4);
        assert_eq!(g.music, [0.0, 0.0], "fader at 0: B is out");

        let g = rack_gains(-60.0, 0.0, 0.0, FaderLaw::Smooth, true, false);
        assert_eq!(g.shape, [0.0, 0.0], "A off detent");
        let g = rack_gains(0.0, -60.0, 1.0, FaderLaw::Smooth, true, false);
        assert_eq!(g.music, [0.0, 0.0], "B off detent");
        assert_eq!(g.shape, [0.0, 0.0], "fader at 1: A is out");
    }

    #[test]
    fn rack_gains_feed_mix_into_with_music_left_on_x() {
        let g = rack_gains(0.0, 0.0, 0.5, FaderLaw::Linear, true, false);
        assert_eq!(g, MixGains::new([0.5, 0.5], [0.5, 0.5]));
        let mut xy = vec![1.0, 1.0];
        mix_into(&mut xy, &[0.25, -0.75], g);
        // X = shape_x·0.5 + left·0.5; Y = shape_y·0.5 + right·0.5.
        assert!((xy[0] - 0.625).abs() < 1e-6, "B left lands on X: {xy:?}");
        assert!((xy[1] - 0.125).abs() < 1e-6, "B right lands on Y: {xy:?}");
    }

    #[test]
    fn rack_gains_mute_zeroes_all_four_gains() {
        let silent = MixGains::new([0.0, 0.0], [0.0, 0.0]);
        for law in LAWS {
            for has_b in [false, true] {
                let g = rack_gains(6.0, 12.0, 0.5, law, has_b, true);
                assert_eq!(g, silent, "{law:?} has_b={has_b}");
            }
        }
        // A muted mix is exact silence even with both sources present.
        let mut xy = vec![0.5, -0.5];
        let g = rack_gains(0.0, 0.0, 0.5, FaderLaw::Smooth, true, true);
        mix_into(&mut xy, &[0.25, 0.25], g);
        assert_eq!(xy, vec![0.0, 0.0]);
    }

    #[test]
    fn law_switch_is_a_new_ramp_target() {
        let linear = rack_gains(0.0, 0.0, 0.5, FaderLaw::Linear, true, false);
        let mut ramp = RampedGains::new(linear, 4);
        let equal_power = rack_gains(0.0, 0.0, 0.5, FaderLaw::EqualPower, true, false);
        ramp.set(equal_power);
        assert!(!ramp.is_settled(), "a law change ramps like a gain change");
        let mut last = ramp.current();
        while !ramp.is_settled() {
            last = ramp.next();
        }
        assert_eq!(last, equal_power, "lands exactly on the new law's gains");
    }
}
