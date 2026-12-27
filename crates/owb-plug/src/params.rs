//! The plugin's parameters. Three controls drive the instrument live; none of them needs a
//! rebuild of the precomputed banks (that is the point of the [`crate::renderer`] design),
//! so changing them is a plain atomic read at the top of `process`.

use std::sync::Arc;

use nih_plug::prelude::*;

use crate::renderer::{Controls, FrameRate, MAX_SKEW};

/// Everything the host can automate.
#[derive(Params)]
pub struct OwbParams {
    /// 0 = 30 fps, 1 = 60 fps. Discrete, so the renderer keeps both banks and just picks.
    #[id = "frame_rate"]
    pub frame_rate: IntParam,
    /// Output gain for the XY signal, `0..=1`.
    #[id = "exposure"]
    pub exposure: FloatParam,
    /// How far the demo morph swings over the transport cycle, `0..=1`.
    #[id = "morph"]
    pub morph_amount: FloatParam,
    /// Delay of Y relative to X in samples — the audio-rate slice of
    /// `ScopeProfile::skew_samples`.
    #[id = "skew"]
    pub skew: IntParam,
}

impl Default for OwbParams {
    fn default() -> Self {
        Self {
            frame_rate: IntParam::new("Frame Rate", 1, IntRange::Linear { min: 0, max: 1 })
                .with_value_to_string(Arc::new(|value| {
                    if value == 0 {
                        "30 fps".to_string()
                    } else {
                        "60 fps".to_string()
                    }
                })),
            exposure: FloatParam::new("Exposure", 0.8, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(formatters::v2s_f32_percentage(0))
                .with_string_to_value(formatters::s2v_f32_percentage()),
            morph_amount: FloatParam::new(
                "Morph Amount",
                1.0,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(formatters::v2s_f32_percentage(0))
            .with_string_to_value(formatters::s2v_f32_percentage()),
            skew: IntParam::new(
                "Skew",
                0,
                IntRange::Linear {
                    min: 0,
                    max: MAX_SKEW as i32,
                },
            )
            .with_unit(" smp"),
        }
    }
}

impl OwbParams {
    /// Snapshot the values `process` needs. Every getter is an atomic load, so this is
    /// called once per block and costs nothing.
    pub fn controls(&self) -> Controls {
        Controls {
            frame_rate: FrameRate::from_param(self.frame_rate.value()),
            exposure: self.exposure.value() as f64,
            morph: self.morph_amount.value() as f64,
            skew: self.skew.value().clamp(0, MAX_SKEW as i32) as usize,
        }
    }
}
