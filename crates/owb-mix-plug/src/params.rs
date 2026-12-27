//! Host parameters and persisted state of the mix plugin.
//!
//! Four gain parameters — one per channel of each mixer source — on the shared
//! [`owb_dsp::mix::MixGains`] layout: `mix.shape_x`, `mix.shape_y` (the shape pair, X then
//! Y) and `mix.music_l`, `mix.music_r` (the music input, left → X, right → Y). The audio
//! thread reads them per block and ramps to them per sample ([`owb_dsp::mix::RampedGains`]),
//! so a host automation step never clicks.
//!
//! State (`Params::serialize_fields` / `deserialize_fields`, `PluginState::fields`) is
//! the `.owb` text under the same `"owb"` key the show plugin uses. The gain values ride
//! `PluginState::params` through [`Params::param_map`]. A malformed document rejects the
//! load and leaves the previous one in place.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nih_plug::prelude::*;
use owb_dsp::mix::MixGains;

use crate::doc::DocState;
use crate::shared::Shared;

/// The four host-parameter ids, in `param_map` order.
pub const MIX_PARAM_IDS: [&str; 4] = ["mix.shape_x", "mix.shape_y", "mix.music_l", "mix.music_r"];

/// State-map key holding the loaded `.owb` text.
pub const STATE_OWB_KEY: &str = "owb";

/// Absolute limit of every gain (`±8`, the same bound the CLI's `--mix-*` flags take).
pub const MAX_GAIN: f32 = 8.0;

fn gain_param(name: &'static str, default: f64) -> FloatParam {
    FloatParam::new(
        name,
        default as f32,
        FloatRange::Linear {
            min: -MAX_GAIN,
            max: MAX_GAIN,
        },
    )
    .with_unit(" gain")
    .with_value_to_string(formatters::v2s_f32_rounded(2))
}

/// The mix plugin's host parameters + the document shared with the producer thread.
pub struct MixParams {
    /// `mix.shape_x` — gain on the shape's X deflection.
    pub shape_x: FloatParam,
    /// `mix.shape_y` — gain on the shape's Y deflection.
    pub shape_y: FloatParam,
    /// `mix.music_l` — gain on the music input's left channel (→ X).
    pub music_l: FloatParam,
    /// `mix.music_r` — gain on the music input's right channel (→ Y).
    pub music_r: FloatParam,
    /// The loaded document, shared with the plugin and the producer thread.
    pub doc: Arc<Mutex<DocState>>,
    /// Atomics the audio thread reads: `n` / fallback tempo are published when a document
    /// loads, from any thread.
    pub shared: Arc<Shared>,
}

impl MixParams {
    pub fn new(doc: Arc<Mutex<DocState>>, shared: Arc<Shared>) -> Self {
        Self {
            shape_x: gain_param("Shape X", 1.0),
            shape_y: gain_param("Shape Y", 1.0),
            music_l: gain_param("Music L", 1.0),
            music_r: gain_param("Music R", 1.0),
            doc,
            shared,
        }
    }

    /// The four gains as the mixer's [`MixGains`].
    pub fn gains(&self) -> MixGains {
        MixGains::new(
            [self.shape_x.value(), self.shape_y.value()],
            [self.music_l.value(), self.music_r.value()],
        )
    }

    /// Publish the loaded document's layout to the atomics the audio side reads.
    pub fn publish_layout(&self) {
        let guard = self
            .doc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.layout() {
            Some((n, bpm)) => {
                self.shared.set_n(n);
                self.shared
                    .set_transport(self.shared.playing(), bpm, self.shared.beat());
            }
            None => self.shared.set_n(0),
        }
    }

    /// Load `.owb` text: compiled and published, or an error that leaves the previous
    /// document in place.
    pub fn load_owb(&self, text: &str) -> Result<(), String> {
        let mut guard = self
            .doc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.load(text)?;
        drop(guard);
        self.publish_layout();
        Ok(())
    }

    /// Persisted state: the `.owb` text under [`STATE_OWB_KEY`], when a document is loaded.
    pub fn serialize_state(&self) -> BTreeMap<String, String> {
        let mut fields = BTreeMap::new();
        let guard = self
            .doc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(text) = &guard.text {
            fields.insert(STATE_OWB_KEY.to_string(), text.clone());
        }
        fields
    }

    /// Restore persisted state: load the `.owb` text (if present). A malformed document
    /// is refused and the previous one stays loaded.
    pub fn deserialize_state(&self, serialized: &BTreeMap<String, String>) -> Result<(), String> {
        if let Some(text) = serialized.get(STATE_OWB_KEY) {
            self.load_owb(text)?;
        }
        Ok(())
    }
}

// The pin exposes plugin state through `Params::serialize_fields` / `deserialize_fields`
// (stored in `PluginState::fields`); the derive only generates them for `#[persist]`
// fields and cannot reject a malformed document, so the impl is written out (the same
// shape the show plugin and the instrument use). `param_map` mirrors what the derive
// would generate for the four `mix.*` fields, so the wrapper saves and restores their
// live values in `PluginState::params`.
unsafe impl Params for MixParams {
    fn param_map(&self) -> Vec<(String, ParamPtr, String)> {
        vec![
            (
                MIX_PARAM_IDS[0].to_string(),
                self.shape_x.as_ptr(),
                String::new(),
            ),
            (
                MIX_PARAM_IDS[1].to_string(),
                self.shape_y.as_ptr(),
                String::new(),
            ),
            (
                MIX_PARAM_IDS[2].to_string(),
                self.music_l.as_ptr(),
                String::new(),
            ),
            (
                MIX_PARAM_IDS[3].to_string(),
                self.music_r.as_ptr(),
                String::new(),
            ),
        ]
    }

    fn serialize_fields(&self) -> BTreeMap<String, String> {
        self.serialize_state()
    }

    fn deserialize_fields(&self, serialized: &BTreeMap<String, String>) {
        // The trait method returns `()`, so a rejection cannot surface to the wrapper;
        // `deserialize_state` is the fallible form and leaves the previous document.
        let _ = self.deserialize_state(serialized);
    }
}
