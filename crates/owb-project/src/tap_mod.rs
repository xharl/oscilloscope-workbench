//! Tap modulators: audio-tap features as modulator sources for registry parameters
//! (`docs/live-design.md` §7, task ).
//!
//! An audio tap frame measures five `0..=1` features — broadband level, the low / mid /
//! high band energies and the spectral flux (`owb-react::tap::TapFrame`; 's bridge
//! feeds them explicitly, so this crate takes no dependency on `owb-react`). A
//! [`TapModulator`] names one registry parameter to drive from one of those features:
//!
//! ```text
//! t     = clamp(offset + amount * feature.clamp(0, 1), 0, 1)
//! value = spec.min + t * (spec.max - spec.min)
//! ```
//!
//! [`modulated_value`] is that pure mapping from a unit feature to the parameter's
//! **native** unit range (`owb_params::ParamSpec::min..=max`). The write itself goes to
//! the shared parameter store's [`owb_params::Layer::Track`] row — the animation track /
//! modulator slot of the precedence resolver (`Base < Track < Automation < Trigger <
//! Manual`), so a higher layer still wins and a released layer hands the id back.
//!
//! # The lock boundary
//!
//! Tap frames are the lock boundary: a modulated parameter changes only when a new frame
//! is latched (`ShowRuntime::latch_tap`), never mid-frame. There is no clock, no RNG and
//! no time in this module — the caller decides when a frame is latched (feeds it
//! from the WAV replay), and the same frame always latches
//! the same values.

use serde::{Deserialize, Serialize};

use owb_params::Registry;

/// One feature of a tap frame (`owb_react::tap::TapFrame`), as a modulator source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TapFeature {
    /// Broadband level.
    Level,
    /// Low-band energy.
    Low,
    /// Mid-band energy.
    Mid,
    /// High-band energy.
    High,
    /// Spectral flux (onset strength).
    Flux,
}

/// One registry parameter driven by a tap feature, latched once per tap frame.
///
/// The lock boundary is the tap frame: the parameter takes a new value only when
/// `ShowRuntime::latch_tap` is called for the next frame, never between latches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TapModulator {
    /// The registry parameter id to drive (`warp.amount`, `xform.sx`, …).
    pub target: String,
    /// Which tap feature drives it.
    pub feature: TapFeature,
    /// Scale applied to the `0..=1` feature before the offset; `1.0` maps the full range.
    #[serde(default = "default_amount")]
    pub amount: f64,
    /// Shift applied after the scaled feature, in unit `0..=1` space; `0.0` is the bottom.
    #[serde(default)]
    pub offset: f64,
}

/// `amount`'s serde default: full range (`1.0`).
fn default_amount() -> f64 {
    1.0
}

impl TapModulator {
    /// The unit `0..=1` feature reading this modulator names from a tap frame's five
    /// features. A non-finite reading becomes `0.0` and anything outside `0..=1` clamps,
    /// the same sanitiser [`ShowRuntime::latch_tap`](crate::ShowRuntime::latch_tap) and
    /// the live runs use.
    pub fn feature_of(&self, level: f64, low: f64, mid: f64, high: f64, flux: f64) -> f64 {
        sanitise_tap_feature(match self.feature {
            TapFeature::Level => level,
            TapFeature::Low => low,
            TapFeature::Mid => mid,
            TapFeature::High => high,
            TapFeature::Flux => flux,
        })
    }
}

/// Sanitise one tap feature into `0..=1`: a non-finite reading is `0.0`, everything else
/// is clamped.
pub fn sanitise_tap_feature(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Native-unit value written for one modulator, inside `spec_min..=spec_max`:
/// `t = clamp(offset + amount * feature.clamped_0_1, 0, 1)`,
/// `value = min + t * (max - min)`.
///
/// Total on any input: a non-finite `feature_value`, `offset` or `amount` is sanitised
/// to `0.0` before the formula, so no NaN can reach a parameter.
pub fn modulated_value(
    spec_min: f64,
    spec_max: f64,
    offset: f64,
    amount: f64,
    feature_value: f64,
) -> f64 {
    let feature = if feature_value.is_finite() {
        feature_value.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let offset = if offset.is_finite() { offset } else { 0.0 };
    let amount = if amount.is_finite() { amount } else { 0.0 };
    let t = (offset + amount * feature).clamp(0.0, 1.0);
    spec_min + t * (spec_max - spec_min)
}

/// Check a modulator list before installing it: every `target` must be non-blank and a
/// registry id, and every `amount`/`offset` must be finite. An empty list is valid.
///
/// # Errors
///
/// `Err` names the modulator's index and the offending target/field.
pub fn validate_tap_modulators(
    registry: &Registry,
    modulators: &[TapModulator],
) -> Result<(), String> {
    for (index, modulator) in modulators.iter().enumerate() {
        let target = modulator.target.as_str();
        if target.trim().is_empty() {
            return Err(format!("tap modulator {index}: target must not be blank"));
        }
        if registry.get(target).is_none() {
            return Err(format!(
                "tap modulator {index}: unknown parameter id {target:?}"
            ));
        }
        if !modulator.amount.is_finite() {
            return Err(format!(
                "tap modulator {index} ({target}): amount must be finite, got {}",
                modulator.amount
            ));
        }
        if !modulator.offset.is_finite() {
            return Err(format!(
                "tap modulator {index} ({target}): offset must be finite, got {}",
                modulator.offset
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modulated_value_maps_unit_feature_to_native_range() {
        // `warp.amount`'s range is -4..=4: feature 0 -> min, 1 -> max, 0.5 -> midpoint.
        assert_eq!(modulated_value(-4.0, 4.0, 0.0, 1.0, 0.0), -4.0);
        assert_eq!(modulated_value(-4.0, 4.0, 0.0, 1.0, 1.0), 4.0);
        assert_eq!(modulated_value(-4.0, 4.0, 0.0, 1.0, 0.5), 0.0);
        assert_eq!(modulated_value(-4.0, 4.0, 0.0, 1.0, 0.25), -2.0);

        // The feature is clamped to 0..=1 before scaling.
        assert_eq!(modulated_value(-4.0, 4.0, 0.0, 1.0, 2.0), 4.0);
        assert_eq!(modulated_value(-4.0, 4.0, 0.0, 1.0, -3.0), -4.0);

        // Offset shifts, amount scales; `t` itself clamps to 0..=1.
        assert_eq!(modulated_value(0.0, 10.0, 0.25, 0.5, 0.5), 5.0);
        assert_eq!(modulated_value(0.0, 10.0, 0.5, 2.0, 1.0), 10.0);
        assert_eq!(modulated_value(0.0, 10.0, -0.5, 0.25, 0.5), 0.0);
        assert_eq!(modulated_value(0.0, 10.0, 1.0, 1.0, 1.0), 10.0);
        // A negative amount climbs down from the offset.
        assert_eq!(modulated_value(0.0, 10.0, 1.0, -1.0, 0.25), 7.5);

        // Non-finite features sanitise to 0.0 (never NaN out of the pure function).
        assert_eq!(modulated_value(-4.0, 4.0, 0.0, 1.0, f64::NAN), -4.0);
        assert_eq!(modulated_value(-4.0, 4.0, 0.0, 1.0, f64::INFINITY), -4.0);
        assert_eq!(
            modulated_value(-4.0, 4.0, 0.0, 1.0, f64::NEG_INFINITY),
            -4.0
        );
    }

    #[test]
    fn tap_modulator_list_round_trips_through_serde() {
        let modulators = vec![
            TapModulator {
                target: "warp.amount".into(),
                feature: TapFeature::Low,
                amount: 0.5,
                offset: 0.25,
            },
            TapModulator {
                target: "xform.sx".into(),
                feature: TapFeature::Flux,
                amount: 1.0,
                offset: 0.0,
            },
        ];
        let text = serde_json::to_string(&modulators).expect("the list serialises");
        assert!(text.contains(r#""feature":"low""#), "{text}");
        assert!(text.contains(r#""feature":"flux""#), "{text}");
        let back: Vec<TapModulator> = serde_json::from_str(&text).expect("the list parses back");
        assert_eq!(back, modulators);

        // Omitted `amount`/`offset` take their defaults (1.0 / 0.0).
        let defaulted: TapModulator =
            serde_json::from_str(r#"{"target":"warp.amount","feature":"high"}"#)
                .expect("defaults parse");
        assert_eq!(
            defaulted,
            TapModulator {
                target: "warp.amount".into(),
                feature: TapFeature::High,
                amount: 1.0,
                offset: 0.0,
            }
        );

        // Every feature name is its lower-case spelling.
        for (feature, name) in [
            (TapFeature::Level, "level"),
            (TapFeature::Low, "low"),
            (TapFeature::Mid, "mid"),
            (TapFeature::High, "high"),
            (TapFeature::Flux, "flux"),
        ] {
            let json = format!(r#"{{"target":"warp.amount","feature":"{name}"}}"#);
            let parsed: TapModulator = serde_json::from_str(&json).expect("feature parses");
            assert_eq!(parsed.feature, feature, "{name}");
        }

        // `deny_unknown_fields` rejects a stray field.
        let stray = serde_json::from_str::<TapModulator>(
            r#"{"target":"warp.amount","feature":"high","x":1}"#,
        );
        assert!(stray.is_err());
    }
}
