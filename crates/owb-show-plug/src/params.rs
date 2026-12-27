//! The show plugin's host parameter set — one field per
//! `owb_params::table::registry().host_params_show()` entry, in registry order.
//!
//! **Regenerate from the registry, do not hand-edit.** `tests.rs` pins this list to the
//! registry query so any drift between `owb-params` and this file is a test failure:
//! `host_params_equal_the_registry_query` compares the ids from `ShowParams::param_map()`
//! with `registry().host_params_show()`, and no foreign id (`Screen`, `look.*`, `inst.*`,
//! `morph.*`, …) may be installed.
//!
//! # Type mapping (`docs/live-design.md` §4, same rule as `owb-instrument/src/params.rs`)
//!
//! Every `show.*` registry spec has `step == 1.0`, so under the shared rule (`step >= 1.0`
//! ⇒ `IntParam`, otherwise `FloatParam`) all six are [`IntParam`]:
//!
//! - `show.scene` is the stepped selector over `SHOW_SCENES` (`0..=15`, default `0`);
//! - `show.next`, `show.prev`, `show.go`, `show.hold`, `show.resume` are momentary `0`/`1`
//! verbs (`0..=1`, default `0`; `1` while held).
//!
//! Every number (label, min, max, default, unit) is read from the registry at construction
//! time through [`spec`], so only the field name, the `param_map` id string and the
//! Int/Float choice are written out here. The ids keep the registry's dots verbatim.
//!
//! # State
//!
//! `ShowParams` carries the shared [`ShowHost`] for the loaded `.owb` show and keeps a
//! manual `unsafe impl Params`: the pin's `#[derive(Params)]` only persists `#[persist]`
//! fields and cannot reject malformed `.owb` text. `param_map` lists the six host
//! parameters in registry order (so the wrapper saves/restores their live values through
//! `PluginState.params`); `serialize_fields` / `deserialize_fields` carry the show state
//! (the exact `.owb` text under `"owb"`), a decimal snapshot of the six parameter values
//! under their registry ids, the tap settings as JSON under `"tap"` ([`TapState`]) and the
//! editor preview settings as JSON under `"preview"` ([`PreviewSettings`], ):
//! `{"raster":…,"fps":…,"fullscreen":…}` (added the persisted `fullscreen` toggle).
//!
//! A missing `"tap"` field loads the [`TapState::default`] and a missing `"preview"` field
//! loads the [`PreviewSettings::default`] (older states still load); an old `"preview"`
//! object without `"fullscreen"` also loads it as `false` (serde default). A
//! present-but-malformed one (not JSON, unknown field, failed validation) rejects the whole
//! state and leaves the previous state untouched — the tap, preview and parameter snapshot
//! are validated before `.owb` is loaded or either settings block is stored.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nih_plug::prelude::*;
use owb_params::ParamSpec;
use serde::{Deserialize, Serialize};

use crate::preview::PreviewSettings;
use crate::show::ShowHost;

/// Number of host parameters: every `show.*` registry entry (`class == Verb`).
pub const HOST_PARAM_COUNT: usize = 6;

/// The six host-parameter registry ids, in registry table order.
pub const SHOW_PARAM_IDS: [&str; HOST_PARAM_COUNT] = [
    "show.scene",
    "show.next",
    "show.prev",
    "show.go",
    "show.hold",
    "show.resume",
];

/// State-map key holding the loaded show's exact `.owb` text.
pub const STATE_OWB_KEY: &str = "owb";

/// State-map key holding the tap settings as JSON ([`TapState`]).
pub const STATE_TAP_KEY: &str = "tap";

/// State-map key holding the editor preview settings as JSON ([`PreviewSettings`], ).
pub const STATE_PREVIEW_KEY: &str = "preview";

/// Default frame rate of the tap (mirrors `owb_react::tap::DEFAULT_FRAME_RATE`).
pub const DEFAULT_TAP_FRAME_RATE: f64 = 60.0;
/// Default band edges `[0, low, mid, high_top]` in Hz (mirrors `owb-react`).
pub const DEFAULT_TAP_BAND_EDGES_HZ: [f64; 4] = [0.0, 300.0, 1_500.0, 20_000.0];
/// Default onset ratio of the tap (mirrors `owb-react`).
pub const DEFAULT_TAP_ONSET_RATIO: f64 = 1.8;
/// Default lower tempo bound in bpm (mirrors `owb-react`).
pub const DEFAULT_TAP_TEMPO_MIN_BPM: f64 = 60.0;
/// Default upper tempo bound in bpm (mirrors `owb-react`).
pub const DEFAULT_TAP_TEMPO_MAX_BPM: f64 = 180.0;
/// Default onset/tempo history window in frames (mirrors `owb-react`).
pub const DEFAULT_TAP_WINDOW_FRAMES: usize = 64;

/// The tap settings that ride plugin state under the `"tap"` field.
///
/// Mirrors the `owb-react` `TapSettings` fields that are user configuration; `sample_rate` is
/// source-derived and is not stored. Declared field order is the golden JSON order.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TapState {
    /// Frames per second (default 60.0, must be finite and `> 0`).
    pub frame_rate: f64,
    /// Band edges `[0, low, mid, high_top]` in Hz (default `[0, 300, 1500, 20000]`),
    /// strictly increasing.
    pub band_edges_hz: [f64; 4],
    /// Flux must exceed `onset_ratio ×` the running mean (default 1.8, must be `> 0`).
    pub onset_ratio: f64,
    /// Lower tempo bound in bpm (default 60.0, must be `> 0`).
    pub tempo_min_bpm: f64,
    /// Upper tempo bound in bpm (default 180.0, must be `>= tempo_min_bpm`).
    pub tempo_max_bpm: f64,
    /// Onset/tempo history length in frames (default 64, must be `>= 1`).
    pub window_frames: usize,
}

impl Default for TapState {
    fn default() -> Self {
        Self {
            frame_rate: DEFAULT_TAP_FRAME_RATE,
            band_edges_hz: DEFAULT_TAP_BAND_EDGES_HZ,
            onset_ratio: DEFAULT_TAP_ONSET_RATIO,
            tempo_min_bpm: DEFAULT_TAP_TEMPO_MIN_BPM,
            tempo_max_bpm: DEFAULT_TAP_TEMPO_MAX_BPM,
            window_frames: DEFAULT_TAP_WINDOW_FRAMES,
        }
    }
}

impl TapState {
    /// Validate the tap settings. Out-of-range values are an `Err`, never a panic.
    pub fn validate(&self) -> Result<(), String> {
        if !self.frame_rate.is_finite() {
            return Err(format!(
                "tap: frame_rate must be finite, got {}",
                self.frame_rate
            ));
        }
        if self.frame_rate <= 0.0 {
            return Err(format!(
                "tap: frame_rate must be > 0, got {}",
                self.frame_rate
            ));
        }
        for edge in self.band_edges_hz {
            if !edge.is_finite() {
                return Err(format!("tap: band_edges_hz must be finite, got {edge}"));
            }
        }
        for pair in self.band_edges_hz.windows(2) {
            if !(pair[0] < pair[1]) {
                return Err(format!(
                    "tap: band_edges_hz must be strictly increasing, got {:?}",
                    self.band_edges_hz
                ));
            }
        }
        if !self.onset_ratio.is_finite() {
            return Err(format!(
                "tap: onset_ratio must be finite, got {}",
                self.onset_ratio
            ));
        }
        if self.onset_ratio <= 0.0 {
            return Err(format!(
                "tap: onset_ratio must be > 0, got {}",
                self.onset_ratio
            ));
        }
        if !self.tempo_min_bpm.is_finite() {
            return Err(format!(
                "tap: tempo_min_bpm must be finite, got {}",
                self.tempo_min_bpm
            ));
        }
        if self.tempo_min_bpm <= 0.0 {
            return Err(format!(
                "tap: tempo_min_bpm must be > 0, got {}",
                self.tempo_min_bpm
            ));
        }
        if !self.tempo_max_bpm.is_finite() {
            return Err(format!(
                "tap: tempo_max_bpm must be finite, got {}",
                self.tempo_max_bpm
            ));
        }
        if self.tempo_max_bpm < self.tempo_min_bpm {
            return Err(format!(
                "tap: tempo_max_bpm ({}) must be >= tempo_min_bpm ({})",
                self.tempo_max_bpm, self.tempo_min_bpm
            ));
        }
        if self.window_frames < 1 {
            return Err(format!(
                "tap: window_frames must be >= 1, got {}",
                self.window_frames
            ));
        }
        Ok(())
    }
}

/// The registry spec for a host parameter id.
///
/// The registry is a compile-time constant and `tests.rs` pins every id in this file to
/// `registry().host_params_show()`, so a miss is a build-time bug, never user input.
fn spec(id: &str) -> ParamSpec {
    let registry = owb_params::table::registry();
    *registry
        .get(id)
        .expect("every host parameter id is in the parameter registry")
}

/// A stepped / integer host parameter built from its registry spec (`step >= 1.0`).
fn int_param(id: &str) -> IntParam {
    let spec = spec(id);
    let param = IntParam::new(
        spec.label,
        spec.default as i32,
        IntRange::Linear {
            min: spec.min as i32,
            max: spec.max as i32,
        },
    );
    if spec.unit.is_empty() {
        param
    } else {
        param.with_unit(spec.unit)
    }
}

/// Host parameters of the show plugin: exactly `registry().host_params_show()`, in order.
///
/// The `show` field is the plugin's shared [`ShowHost`]: the host state hook
/// (`Params::serialize_fields` / `deserialize_fields` in this nih-plug pin) persists the
/// loaded `.owb` text through it, and [`crate::OwbShowPlug`] holds the same `Arc` for
/// `process`.
pub struct ShowParams {
    /// `show.scene` — "Scene", stepped Int over `SHOW_SCENES`, 0…15, default 0.
    pub show_scene: IntParam,
    /// `show.next` — "Next", momentary Int, 0…1, default 0.
    pub show_next: IntParam,
    /// `show.prev` — "Prev", momentary Int, 0…1, default 0.
    pub show_prev: IntParam,
    /// `show.go` — "Go", momentary Int, 0…1, default 0.
    pub show_go: IntParam,
    /// `show.hold` — "Hold", momentary Int, 0…1, default 0.
    pub show_hold: IntParam,
    /// `show.resume` — "Resume", momentary Int, 0…1, default 0.
    pub show_resume: IntParam,
    /// The loaded show, shared with [`crate::OwbShowPlug`] and the host state hook.
    show: Arc<Mutex<ShowHost>>,
    /// The tap settings persisted under `"tap"`; behind a mutex because the state hook
    /// (`Params::deserialize_fields`) takes `&self`.
    tap: Mutex<TapState>,
    /// The editor preview settings persisted under `"preview"`; behind a mutex for the same
    /// reason (state options, never host parameters — D14).
    preview: Mutex<PreviewSettings>,
}

impl Default for ShowParams {
    fn default() -> Self {
        Self {
            show_scene: int_param("show.scene"),
            show_next: int_param("show.next"),
            show_prev: int_param("show.prev"),
            show_go: int_param("show.go"),
            show_hold: int_param("show.hold"),
            show_resume: int_param("show.resume"),
            show: Arc::new(Mutex::new(ShowHost::new())),
            tap: Mutex::new(TapState::default()),
            preview: Mutex::new(PreviewSettings::default()),
        }
    }
}

impl ShowParams {
    /// Handle to the shared show host.
    pub fn show(&self) -> Arc<Mutex<ShowHost>> {
        self.show.clone()
    }

    /// The current tap settings.
    pub fn tap_state(&self) -> TapState {
        *self
            .tap
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Replace the tap settings after validating them. `Err` leaves the previous settings
    /// untouched.
    pub fn set_tap_state(&mut self, state: TapState) -> Result<(), String> {
        state.validate()?;
        let mut guard = self
            .tap
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = state;
        Ok(())
    }

    /// The current editor preview settings (state option, never a host parameter — D14).
    pub fn preview_settings(&self) -> PreviewSettings {
        *self
            .preview
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Replace the preview settings after validating them. `Err` leaves the previous
    /// settings untouched.
    pub fn set_preview_settings(&mut self, settings: PreviewSettings) -> Result<(), String> {
        settings.validate()?;
        let mut guard = self
            .preview
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = settings;
        Ok(())
    }

    /// The current `show.scene` step index (0-based, clamped to `0..=15` by the param).
    ///
    /// /forward this to the show scene verb; no show semantics live here.
    pub fn scene_selector(&self) -> i32 {
        self.show_scene.value()
    }

    /// `true` while the momentary verb `id` is held (`1`), `false` while released (`0`).
    ///
    /// Recognised ids are the five momentary verbs (`show.next`, `show.prev`, `show.go`,
    /// `show.hold`, `show.resume`); any other id (including `show.scene`) is `false`.
    /// The press/release → `ShowRuntime` wiring is ; nothing is forwarded here.
    pub fn momentary(&self, id: &str) -> bool {
        let value = match id {
            "show.next" => self.show_next.value(),
            "show.prev" => self.show_prev.value(),
            "show.go" => self.show_go.value(),
            "show.hold" => self.show_hold.value(),
            "show.resume" => self.show_resume.value(),
            _ => return false,
        };
        value > 0
    }

    /// Insert a decimal snapshot of the six host parameter values under their registry ids.
    fn serialize_param_values(&self, fields: &mut BTreeMap<String, String>) {
        for (id, value) in [
            ("show.scene", self.show_scene.value()),
            ("show.next", self.show_next.value()),
            ("show.prev", self.show_prev.value()),
            ("show.go", self.show_go.value()),
            ("show.hold", self.show_hold.value()),
            ("show.resume", self.show_resume.value()),
        ] {
            fields.insert(id.to_string(), value.to_string());
        }
    }

    /// Validate the persisted parameter snapshot (present entries only).
    ///
    /// Every id written by [`ShowParams::serialize_state`] is a decimal `i32`; a malformed
    /// entry rejects the state before the show is touched. Missing ids are accepted (older
    /// states carried only `"owb"`), and the values themselves are restored into the live
    /// parameters by the wrapper from `PluginState.params` through `param_map()` (this pin
    /// exposes no public parameter setter).
    fn parse_param_values(
        serialized: &BTreeMap<String, String>,
    ) -> Result<[i32; HOST_PARAM_COUNT], String> {
        let mut values = [0i32; HOST_PARAM_COUNT];
        for (slot, id) in SHOW_PARAM_IDS.iter().enumerate() {
            if let Some(raw) = serialized.get(*id) {
                values[slot] = raw.trim().parse::<i32>().map_err(|_| {
                    format!("state: parameter {id:?} has a non-integer value {raw:?}")
                })?;
            }
        }
        Ok(values)
    }

    /// Parse the persisted tap settings: missing `"tap"` loads [`TapState::default`], a
    /// present-but-malformed value (bad JSON, unknown field, failed validation) is an `Err`.
    fn parse_tap_state(serialized: &BTreeMap<String, String>) -> Result<TapState, String> {
        let Some(raw) = serialized.get(STATE_TAP_KEY) else {
            return Ok(TapState::default());
        };
        let state: TapState = serde_json::from_str(raw)
            .map_err(|err| format!("state: malformed {STATE_TAP_KEY:?} field: {err}"))?;
        state
            .validate()
            .map_err(|err| format!("state: invalid {STATE_TAP_KEY:?} field: {err}"))?;
        Ok(state)
    }

    /// Parse the persisted preview settings: missing `"preview"` loads
    /// [`PreviewSettings::default`], a present-but-malformed value (bad JSON, unknown field,
    /// failed validation) is an `Err`.
    fn parse_preview_settings(
        serialized: &BTreeMap<String, String>,
    ) -> Result<PreviewSettings, String> {
        let Some(raw) = serialized.get(STATE_PREVIEW_KEY) else {
            return Ok(PreviewSettings::default());
        };
        let settings: PreviewSettings = serde_json::from_str(raw)
            .map_err(|err| format!("state: malformed {STATE_PREVIEW_KEY:?} field: {err}"))?;
        settings
            .validate()
            .map_err(|err| format!("state: invalid {STATE_PREVIEW_KEY:?} field: {err}"))?;
        Ok(settings)
    }

    /// Serialise the persisted state: the `.owb` text under `"owb"` (empty when no show is
    /// loaded), the six parameter values under their registry ids, the tap settings as JSON
    /// under `"tap"`, and the preview settings as JSON under `"preview"`. Shape required by
    /// this pin's [`Params::serialize_fields`].
    pub fn serialize_state(&self) -> BTreeMap<String, String> {
        let mut fields = BTreeMap::new();
        let host = self
            .show
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(text) = host.owb_json() {
            fields.insert(STATE_OWB_KEY.to_string(), text.to_string());
        }
        drop(host);
        self.serialize_param_values(&mut fields);
        let tap = self.tap_state();
        if let Ok(text) = serde_json::to_string(&tap) {
            fields.insert(STATE_TAP_KEY.to_string(), text);
        }
        let preview = self.preview_settings();
        if let Ok(text) = serde_json::to_string(&preview) {
            fields.insert(STATE_PREVIEW_KEY.to_string(), text);
        }
        fields
    }

    /// Restore persisted state: the tap and preview settings and the `.owb` text (if
    /// present) into the show host, after validating the parameter snapshot and both
    /// settings blocks. `Err` is returned for malformed `.owb` text, a malformed parameter
    /// value or a malformed/invalid `"tap"` or `"preview"` field, and the previous show and
    /// settings are left untouched; a map without `"owb"` leaves the show alone, while a map
    /// without `"tap"` / `"preview"` resets that block to its default.
    pub fn deserialize_state(&self, serialized: &BTreeMap<String, String>) -> Result<(), String> {
        // Validate every fallible field before mutating anything, so a rejected state never
        // half-applies the parameter snapshot, the settings blocks or the show.
        let _ = Self::parse_param_values(serialized)?;
        let tap = Self::parse_tap_state(serialized)?;
        let preview = Self::parse_preview_settings(serialized)?;
        if let Some(text) = serialized.get(STATE_OWB_KEY) {
            let mut host = self
                .show
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            host.load_owb(text)?;
        }
        {
            let mut guard = self
                .tap
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = tap;
        }
        {
            let mut guard = self
                .preview
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = preview;
        }
        Ok(())
    }
}

// The pin exposes plugin state through `Params::serialize_fields` / `deserialize_fields`
// (stored in `PluginState::fields`); the `#[derive(Params)]` macro only generates those
// for `#[persist]` fields and cannot reject malformed values, so the impl is written out
// here. `param_map` mirrors what the derive would generate for the six `#[id = …]` fields
// in registry order, so the wrapper saves/restores their live values in
// `PluginState.params` as well.
unsafe impl Params for ShowParams {
    fn param_map(&self) -> Vec<(String, ParamPtr, String)> {
        vec![
            (
                SHOW_PARAM_IDS[0].to_string(),
                self.show_scene.as_ptr(),
                String::new(),
            ),
            (
                SHOW_PARAM_IDS[1].to_string(),
                self.show_next.as_ptr(),
                String::new(),
            ),
            (
                SHOW_PARAM_IDS[2].to_string(),
                self.show_prev.as_ptr(),
                String::new(),
            ),
            (
                SHOW_PARAM_IDS[3].to_string(),
                self.show_go.as_ptr(),
                String::new(),
            ),
            (
                SHOW_PARAM_IDS[4].to_string(),
                self.show_hold.as_ptr(),
                String::new(),
            ),
            (
                SHOW_PARAM_IDS[5].to_string(),
                self.show_resume.as_ptr(),
                String::new(),
            ),
        ]
    }

    fn serialize_fields(&self) -> BTreeMap<String, String> {
        self.serialize_state()
    }

    fn deserialize_fields(&self, serialized: &BTreeMap<String, String>) {
        // The trait method returns `()`, so a rejection cannot surface to the wrapper;
        // `deserialize_state` is the fallible form and leaves the previous show intact.
        let _ = self.deserialize_state(serialized);
    }
}
