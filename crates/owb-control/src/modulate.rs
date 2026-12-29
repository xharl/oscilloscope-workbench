//! Modulators: keyframes, LFO, triggered envelope.
//!
//! All modulators are pure functions of the caller-supplied position `t`. The unit
//! of `t` is chosen by the caller — seconds for audio-style use, beats for musical
//! use — and is never interpreted here; no wall clock, no RNG.

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Ease {
    Linear,
    Smooth,
    Hold,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Keyframe {
    pub t: f64,
    pub value: f64,
    pub ease: Ease,
}

/// Piecewise interpolation over sorted keyframes (t in seconds or beats — the caller
/// chooses the unit). Outside the range the first/last value is held.
///
/// Ease is a property of a segment and may be set on whichever of its two keyframes
/// is convenient (`Ease::Hold` wins over `Ease::Smooth`, which wins over
/// `Ease::Linear`): `Linear` lerps, `Smooth` applies smoothstep `3u² - 2u³`, and
/// `Hold` keeps the segment's start value until the next keyframe — a `Hold` placed
/// on the terminating keyframe holds the value coming in, which is how the task
/// brief's `[(0,0,Linear),(1,1,Linear),(2,0,Hold)]` example reads (at(1.5) == 1.0).
///
/// Points are sorted (stably) by `t` on construction. A keyframe whose `t` is not
/// finite cannot bound a segment, so it is dropped. Points that share a time are a
/// step: the last supplied point at that instant wins and the earlier ones are
/// dropped too, so `at(time)` and `at(time + eps)` agree instead of jumping.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Keyframes {
    /// Sorted by `t`; times are finite and unique.
    points: Vec<Keyframe>,
}

/// Hermite smoothstep on `[0, 1]`; identity endpoints and zero end slope.
#[inline]
fn smoothstep(u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    u * u * (3.0 - 2.0 * u)
}

impl Keyframes {
    pub fn new(mut points: Vec<Keyframe>) -> Self {
        // A non-finite time can never be compared with a query time, which would
        // leave `at`'s segment search without a predecessor; drop those points.
        points.retain(|k| k.t.is_finite());
        // `sort_by` is stable, so duplicate times keep the caller's order.
        points.sort_by(|a, b| a.t.total_cmp(&b.t));
        // Collapse equal times onto the last supplied point (last-wins), so the
        // curve cannot step between a duplicated instant and the instant after it.
        let mut collapsed: Vec<Keyframe> = Vec::with_capacity(points.len());
        for point in points {
            match collapsed.last_mut() {
                Some(previous) if previous.t == point.t => *previous = point,
                _ => collapsed.push(point),
            }
        }
        Self { points: collapsed }
    }

    /// The keyframe points in evaluation order (sorted by `t`, equal times collapsed).
    ///
    /// Read access for document serialisation: a `.osc` / `.owb` motion track persists
    /// the same points the value query runs on, so a saved track redraws the same curve.
    pub fn points(&self) -> &[Keyframe] {
        &self.points
    }

    /// Value of the curve at `t`.
    ///
    /// Non-finite times are not comparable with the keyframes: `+-inf` clamp to the
    /// held end values like any other out-of-range time, and `NaN` holds the first
    /// value. Never panics, whatever the keyframes hold.
    pub fn at(&self, t: f64) -> f64 {
        let (Some(first), Some(last)) = (self.points.first(), self.points.last()) else {
            return 0.0;
        };
        if t.is_nan() || self.points.len() == 1 || t <= first.t {
            return first.value;
        }
        if t >= last.t {
            return last.value;
        }
        // First index whose time is strictly greater than `t`; `t > first.t` keeps at
        // least one point behind it, `max(1)` keeps the subtraction from underflowing
        // and `get` keeps a malformed map from indexing past the end.
        let i = self.points.partition_point(|k| k.t <= t).max(1);
        let Some(b) = self.points.get(i) else {
            return last.value;
        };
        let a = &self.points[i - 1];
        let span = b.t - a.t;
        if !(span > 0.0) {
            // A degenerate span: fall back to the segment start.
            return a.value;
        }
        let u = (t - a.t) / span;
        // Hold dominates (it is a step), then Smooth; a segment is eased if either
        // endpoint asks for it, so an ease on the terminating keyframe also applies.
        let ease = if a.ease == Ease::Hold || b.ease == Ease::Hold {
            Ease::Hold
        } else if a.ease == Ease::Smooth || b.ease == Ease::Smooth {
            Ease::Smooth
        } else {
            Ease::Linear
        };
        let w = match ease {
            Ease::Hold => return a.value,
            Ease::Linear => u,
            Ease::Smooth => smoothstep(u),
        };
        a.value + (b.value - a.value) * w
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LfoShape {
    Sine,
    Triangle,
    Square,
    Saw,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lfo {
    pub shape: LfoShape,
    pub rate_hz: f64,
    pub depth: f64,
    pub offset: f64,
    pub phase: f64,
}

impl Lfo {
    /// Value = offset + depth * shape(2*pi*(rate_hz*t + phase)); range -1..1 * depth.
    ///
    /// `phase` is in cycles (1.0 = one full period) and `t` in seconds, so `rate_hz`
    /// is cycles per unit of `t`. Shapes are phase-aligned: Sine and Triangle start
    /// at 0 and rise, Square starts high, Saw starts at -1 and rises. A non-finite
    /// `t` is evaluated as `t = 0` (at the phase), and a non-finite cycle count
    /// yields the DC offset — never NaN.
    pub fn at(&self, t_seconds: f64) -> f64 {
        let t = if t_seconds.is_finite() {
            t_seconds
        } else {
            0.0
        };
        let p = self.rate_hz * t + self.phase;
        if !p.is_finite() {
            return self.offset;
        }
        let f = p - p.floor(); // in [0, 1), exact for finite p
        let shape = match self.shape {
            LfoShape::Sine => (std::f64::consts::TAU * f).sin(),
            LfoShape::Triangle => {
                if f < 0.25 {
                    4.0 * f
                } else if f < 0.75 {
                    2.0 - 4.0 * f
                } else {
                    4.0 * f - 4.0
                }
            }
            LfoShape::Square => {
                if f < 0.5 {
                    1.0
                } else {
                    -1.0
                }
            }
            LfoShape::Saw => 2.0 * f - 1.0,
        };
        self.offset + self.depth * shape
    }
}

/// Linear-attack / exponential-decay envelope, triggered by `trigger(t0)`.
///
/// `t0` is the trigger time in the same unit the caller uses for `at`. Guards
/// (documented, never NaN): a non-positive or non-finite `attack_s` makes the
/// attack instantaneous, and a non-positive or non-finite `decay_s` makes the
/// envelope drop to 0 immediately after the attack.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Envelope {
    pub attack_s: f64,
    pub decay_s: f64,
    pub amount: f64,
    pub t0: Option<f64>,
}

impl Envelope {
    pub fn new(attack_s: f64, decay_s: f64, amount: f64) -> Self {
        Self {
            attack_s,
            decay_s,
            amount,
            t0: None,
        }
    }

    pub fn trigger(&mut self, t_seconds: f64) {
        self.t0 = Some(t_seconds);
    }

    /// 0 before the trigger; linear ramp 0..amount over attack_s; then exponential
    /// decay with time constant decay_s.
    pub fn at(&self, t_seconds: f64) -> f64 {
        let Some(t0) = self.t0 else {
            return 0.0;
        };
        let x = t_seconds - t0;
        if !(x > 0.0) {
            return 0.0; // before the trigger, or non-finite time
        }
        // `+inf` is as unusable as `NaN`/0: dividing by it would make the ramp
        // collapse to 0 forever, so both mean "instantaneous attack" (see above).
        let attack = if self.attack_s.is_finite() && self.attack_s > 0.0 {
            self.attack_s
        } else {
            0.0
        };
        if x < attack {
            return self.amount * (x / attack);
        }
        // Likewise a non-finite decay must drop to 0, not hold `amount` forever.
        if !(self.decay_s.is_finite() && self.decay_s > 0.0) {
            return 0.0;
        }
        self.amount * (-(x - attack) / self.decay_s).exp()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f64 = 1e-12;

    fn kf(t: f64, value: f64, ease: Ease) -> Keyframe {
        Keyframe { t, value, ease }
    }

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() <= EPS, "expected {b}, got {a}");
    }

    #[test]
    fn modulate_keyframes_linear_hold_and_clamp() {
        let ks = Keyframes::new(vec![
            kf(0.0, 0.0, Ease::Linear),
            kf(1.0, 1.0, Ease::Linear),
            kf(2.0, 0.0, Ease::Hold),
        ]);
        close(ks.at(0.5), 0.5);
        close(ks.at(1.5), 1.0); // Hold keeps the t=1 value
        close(ks.at(-1.0), 0.0);
        close(ks.at(9.0), 0.0);
        // Boundaries and exact keyframe hits.
        close(ks.at(0.0), 0.0);
        close(ks.at(1.0), 1.0);
        close(ks.at(2.0), 0.0);
        close(ks.at(0.25), 0.25);
    }

    #[test]
    fn modulate_keyframes_smoothstep() {
        let ks = Keyframes::new(vec![kf(0.0, 0.0, Ease::Smooth), kf(1.0, 1.0, Ease::Linear)]);
        close(ks.at(0.5), 0.5);
        close(ks.at(0.25), 0.15625);
        close(ks.at(0.75), 0.84375);
        // Smoothstep is monotone on the rise.
        assert!(ks.at(0.01) < ks.at(0.02));
        // The ease also applies when it sits on the terminating keyframe.
        let end = Keyframes::new(vec![kf(0.0, 0.0, Ease::Linear), kf(1.0, 1.0, Ease::Smooth)]);
        close(end.at(0.25), 0.15625);
        close(end.at(0.5), 0.5);
    }

    #[test]
    fn modulate_keyframes_sorts_stably() {
        let ks = Keyframes::new(vec![
            kf(2.0, 0.0, Ease::Hold),
            kf(0.0, 0.0, Ease::Linear),
            kf(1.0, 1.0, Ease::Linear),
        ]);
        close(ks.at(0.5), 0.5);
        close(ks.at(1.5), 1.0);
        // Equal times: the last supplied point wins at that instant.
        let dup = Keyframes::new(vec![
            kf(0.0, 0.0, Ease::Linear),
            kf(1.0, 1.0, Ease::Linear),
            kf(1.0, 3.0, Ease::Linear),
            kf(2.0, 1.0, Ease::Linear),
        ]);
        close(dup.at(1.0), 3.0);
        close(dup.at(1.5), 2.0);
    }

    #[test]
    fn modulate_keyframes_degenerate() {
        assert_eq!(Keyframes::default().at(3.0), 0.0);
        assert_eq!(Keyframes::new(Vec::new()).at(0.0), 0.0);
        let single = Keyframes::new(vec![kf(1.0, 0.75, Ease::Smooth)]);
        close(single.at(-5.0), 0.75);
        close(single.at(1.0), 0.75);
        close(single.at(5.0), 0.75);
    }

    fn lfo(shape: LfoShape) -> Lfo {
        Lfo {
            shape,
            rate_hz: 1.0,
            depth: 1.0,
            offset: 0.0,
            phase: 0.0,
        }
    }

    #[test]
    fn modulate_lfo_sine_quarter_points() {
        let s = lfo(LfoShape::Sine);
        close(s.at(0.0), 0.0);
        close(s.at(0.25), 1.0);
        close(s.at(0.5), 0.0);
        close(s.at(0.75), -1.0);
        close(s.at(1.0), 0.0); // one full period
    }

    #[test]
    fn modulate_lfo_shapes() {
        let tri = lfo(LfoShape::Triangle);
        close(tri.at(0.0), 0.0);
        close(tri.at(0.25), 1.0);
        close(tri.at(0.5), 0.0);
        close(tri.at(0.75), -1.0);
        close(tri.at(0.125), 0.5);

        let sq = lfo(LfoShape::Square);
        close(sq.at(0.0), 1.0);
        close(sq.at(0.25), 1.0);
        close(sq.at(0.5), -1.0);
        close(sq.at(0.75), -1.0);

        let saw = lfo(LfoShape::Saw);
        close(saw.at(0.0), -1.0);
        close(saw.at(0.5), 0.0);
        close(saw.at(0.999), 0.998);
        close(saw.at(1.0), -1.0); // wraps
    }

    #[test]
    fn modulate_lfo_depth_offset_phase_rate() {
        let l = Lfo {
            shape: LfoShape::Sine,
            rate_hz: 2.0,
            depth: 0.5,
            offset: 10.0,
            phase: 0.25,
        };
        // phase 0.25 cycles = quarter period ahead: t=0 is the sine peak.
        close(l.at(0.0), 10.5);
        close(l.at(0.125), 10.0); // half a period later at rate 2: sin(pi) = 0
                                  // rate 0 is DC at the phase position, even for a non-finite `t`.
        let dc = Lfo {
            shape: LfoShape::Sine,
            rate_hz: 0.0,
            depth: 1.0,
            offset: 0.0,
            phase: 0.25,
        };
        close(dc.at(123.0), 1.0);
        close(dc.at(f64::NAN), 1.0);
        // Non-finite rate yields the DC offset, never NaN.
        let bad = Lfo {
            shape: LfoShape::Sine,
            rate_hz: f64::INFINITY,
            depth: 1.0,
            offset: 3.0,
            phase: 0.0,
        };
        assert_eq!(bad.at(1.0), 3.0);
    }

    #[test]
    fn modulate_envelope_attack_decay() {
        let mut e = Envelope::new(0.1, 0.2, 1.0);
        close(e.at(0.0), 0.0); // before trigger
        close(e.at(-1.0), 0.0);
        e.trigger(0.0);
        close(e.at(0.0), 0.0); // at the trigger instant
        close(e.at(0.05), 0.5);
        close(e.at(0.1), 1.0);
        close(e.at(0.3), (-1.0f64).exp());
        assert!(e.at(10.0) < 1e-6);
        assert!(e.at(10.0) >= 0.0);
        // Late queries stay finite and non-negative.
        assert!(e.at(1e6).is_finite());
    }

    #[test]
    fn modulate_envelope_degenerate_guards() {
        // Zero / negative attack: instantaneous step to `amount`, no NaN.
        let mut e = Envelope::new(0.0, 0.2, 2.0);
        e.trigger(1.0);
        close(e.at(1.0), 0.0);
        let x = 1.0001f64 - 1.0;
        close(e.at(1.0001), 2.0 * (-x / 0.2).exp());
        assert!(e.at(1.0001).is_finite());

        // Zero / negative decay: drop to 0 right after the attack, no NaN.
        let mut z = Envelope::new(0.1, 0.0, 1.0);
        z.trigger(0.0);
        close(z.at(0.05), 0.5);
        assert_eq!(z.at(0.1), 0.0);
        assert!(z.at(5.0).is_finite());

        let mut n = Envelope::new(-0.1, -0.2, 1.0);
        n.trigger(0.0);
        assert_eq!(n.at(0.0), 0.0);
        assert_eq!(n.at(0.5), 0.0);

        // Non-finite parameters never produce NaN.
        let mut f = Envelope::new(f64::NAN, f64::NAN, 1.0);
        f.trigger(0.0);
        assert!(f.at(0.5).is_finite() && f.at(0.5) >= 0.0);

        // Re-triggering moves t0 and the envelope restarts.
        let mut r = Envelope::new(0.1, 0.2, 1.0);
        r.trigger(0.0);
        r.trigger(2.0);
        close(r.at(2.05), 0.5);
        close(r.at(2.1), 1.0);
    }

    #[test]
    fn issue_17_keyframes_non_finite_time_never_panics() {
        let ks = Keyframes::new(vec![kf(0.0, 4.0, Ease::Linear), kf(1.0, 5.0, Ease::Linear)]);
        // A NaN query cannot be ordered against any keyframe: hold the first value
        // (the same fallback the non-finite-span guard intends) instead of
        // underflowing the segment index.
        let v = ks.at(f64::NAN);
        assert!(v.is_finite(), "at(NaN) = {v}");
        assert_eq!(v, 4.0, "documented fallback is the first keyframe value");

        // Keyframe times that are not finite cannot bound a segment either; they
        // are dropped on construction rather than breaking the segment search.
        let nan_times = Keyframes::new(vec![
            kf(f64::NAN, 1.0, Ease::Linear),
            kf(f64::NAN, 2.0, Ease::Linear),
        ]);
        let v = nan_times.at(0.0);
        assert!(v.is_finite(), "at(0.0) with NaN keyframe times = {v}");
        assert_eq!(v, 0.0, "no usable keyframe means the empty-curve value");

        // A NaN point mixed with finite ones is ignored; the shape survives.
        let mixed = Keyframes::new(vec![
            kf(0.0, 0.0, Ease::Linear),
            kf(f64::NAN, 9.0, Ease::Linear),
            kf(1.0, 1.0, Ease::Linear),
        ]);
        close(mixed.at(0.5), 0.5);
        assert!(mixed.at(f64::NAN).is_finite());

        // +-inf still clamp to the ends, they are not NaN.
        assert_eq!(ks.at(f64::INFINITY), 5.0);
        assert_eq!(ks.at(f64::NEG_INFINITY), 4.0);
    }

    #[test]
    fn issue_22_keyframes_duplicate_first_time_does_not_jump() {
        // Duplicate times are a step in the curve; the last supplied point at that
        // instant wins everywhere, including at the very first time.
        let ks = Keyframes::new(vec![
            kf(0.0, 1.0, Ease::Linear),
            kf(0.0, 2.0, Ease::Linear),
            kf(1.0, 3.0, Ease::Linear),
        ]);
        assert_eq!(ks.at(0.0), 2.0, "at(0.0) must agree with at(0.0+eps)");
        let after = ks.at(1e-9);
        assert!(
            (after - 2.0).abs() <= 1e-6,
            "at(1e-9) = {after}, expected ~2.0"
        );
        close(ks.at(0.5), 2.5);
        close(ks.at(1.0), 3.0);
        // Held before the first keyframe: no step at the origin either.
        assert_eq!(ks.at(-1.0), 2.0);

        // The same last-wins rule applies to duplicates in the middle and at the end:
        // the segment leading into t=1 ends at the surviving point's value (3.0).
        let mid = Keyframes::new(vec![
            kf(0.0, 0.0, Ease::Linear),
            kf(1.0, 1.0, Ease::Linear),
            kf(1.0, 3.0, Ease::Linear),
            kf(2.0, 1.0, Ease::Linear),
        ]);
        close(mid.at(1.0), 3.0);
        close(mid.at(1.5), 2.0);
        close(mid.at(0.5), 1.5);
        close(mid.at(0.0), 0.0);
    }

    #[test]
    fn issue_21_envelope_non_finite_attack_and_decay_follow_docs() {
        // Documented contract: a non-finite attack is instantaneous, so +inf must
        // behave exactly like NaN (the attack contributes nothing).
        let mut inf_attack = Envelope::new(f64::INFINITY, 0.2, 1.0);
        let mut nan_attack = Envelope::new(f64::NAN, 0.2, 1.0);
        inf_attack.trigger(0.0);
        nan_attack.trigger(0.0);
        close(inf_attack.at(0.05), nan_attack.at(0.05));
        close(inf_attack.at(0.05), (-0.25f64).exp());
        assert!(
            inf_attack.at(0.05) > 0.0,
            "the envelope must actually sound"
        );

        // A non-finite decay drops to 0 immediately after the attack.
        let mut inf_decay = Envelope::new(0.1, f64::INFINITY, 1.0);
        inf_decay.trigger(0.0);
        close(inf_decay.at(0.05), 0.5); // still ramping
        assert_eq!(inf_decay.at(0.1), 0.0, "decay=+inf must drop to 0");
        assert_eq!(inf_decay.at(5.0), 0.0);
        let mut neg_inf_decay = Envelope::new(0.1, f64::NEG_INFINITY, 1.0);
        neg_inf_decay.trigger(0.0);
        assert_eq!(neg_inf_decay.at(1.0), 0.0);
        // Every combination stays finite and non-negative.
        for &(a, d) in &[
            (f64::INFINITY, f64::INFINITY),
            (f64::INFINITY, f64::NAN),
            (f64::NEG_INFINITY, 0.2),
            (f64::NAN, f64::INFINITY),
        ] {
            let mut e = Envelope::new(a, d, 1.0);
            e.trigger(0.0);
            for &t in &[0.0, 1e-9, 0.05, 0.1, 1.0, 1e9] {
                let v = e.at(t);
                assert!(v.is_finite() && v >= 0.0, "a={a} d={d} t={t} -> {v}");
            }
        }
    }
}
