//! Instrument state (D4): the embedded project document, options and presets (`s4-05`).
//!
//! The instrument's persisted state is a plain, host-free document:
//!
//! ```text
//! InstrumentState {
//! format: 1,
//! project_json: Some("…the exact .owb document text…") | None,
//! options: StateOptions { frame_locked, preset, cc_bindings, transport, preview },
//! }
//! ```
//!
//! The embedded document is stored as **text**, not a re-serialised [`Project`], so a
//! `.owb` round-trips byte-for-byte through [`InstrumentState::to_bytes`] /
//! [`InstrumentState::from_bytes`] (JSON escaping is the transport's only transformation).
//!
//! # Validation
//!
//! [`InstrumentState::from_bytes`] is the validating decode: it rejects bytes that are
//! not JSON, an unknown or missing `format` (only [`STATE_FORMAT`] = 1 is accepted),
//! unknown fields (`#[serde(deny_unknown_fields)]` at both levels) and a document that
//! fails [`owb_project::parse_project`] / [`Project::validate`]. It never panics on
//! arbitrary input; every failure is an `Err(String)`.
//!
//! # Presets = saved states
//!
//! There is no separate preset format or table. **A preset is a saved
//! [`InstrumentState::to_bytes`] payload** whose `options.preset` carries the preset's
//! name ([`InstrumentState::with_preset`] sets it). Saving a preset is:
//!
//! ```text
//! let bytes = instrument.instrument_state().with_preset("my-preset").to_bytes()?;
//! ```
//!
//! and loading it is [`InstrumentState::from_bytes`] followed by applying the state to
//! the instrument. The payload is self-contained and relocatable (D4: embed, not a file
//! path reference), so a preset file is just those bytes.
//!
//! # Options and params
//!
//! [`StateOptions::frame_locked`] mirrors the `inst.pitch_mode` host parameter at save
//! time (`1` = `"frame_locked"`, `0` = `"free"`). Host parameter values themselves travel
//! in nih-plug's own `PluginState.params` map through `Params::param_map()`, not in this
//! payload; the mirror exists so a reader of the saved bytes (a preset browser) can see
//! the pitch mode without opening the host state.
//!
//! [`StateOptions::cc_bindings`] carries the plugin's CC-learn map (`s4-06`): each
//! [`CcBinding`] binds one MIDI CC number (`0..=127`) to one of the 41 registry host
//! parameter ids. Validation ([`InstrumentState::from_bytes`] / [`InstrumentState::validate`])
//! rejects `cc > 127`, an unknown `param_id`, and duplicate `cc` or duplicate `param_id`
//! entries; the field is `#[serde(default)]` so older payloads without it still decode.
//!
//! [`StateOptions::transport`] is the transport option (`s4-09`): [`TransportMode::FreeRun`]
//! (default, free-running instrument) or [`TransportMode::FollowHost`] (frame-locked mode
//! freezes the loop phase while the host transport is stopped). It is serialised lowercase
//! (`"freerun"` / `"followhost"`) and is `#[serde(default)]` = [`TransportMode::FreeRun`] so
//! older payloads without the field still decode; an unknown variant is rejected by the
//! decode. It is a state option, not a host parameter (the 41-param set is unchanged).
//!
//! [`StateOptions::preview`] carries the editor preview settings (`s7-01`):
//! [`PreviewSettings`] (`raster` 32..=1024 px, `fps` 1..=240) is a state option, never a
//! host parameter (D14 / §4.1: screen-class settings stay off the host-param set). It is
//! `#[serde(default)]` = [`PreviewSettings::default`] (256 px, 30 fps) so older payloads
//! still decode, and [`InstrumentState::validate`] rejects out-of-range / non-finite
//! values; unknown fields inside `preview` are rejected by the serde decode.
//!
//! # Realtime
//!
//! Everything here is host-thread code: [`InstrumentDocument`] is shared with the plugin
//! behind an `Arc<Mutex<…>>` and is never touched from `process`. Loading/copying state
//! allocates and locks; `process` remains lock-free and allocation-free.

use crate::preview::PreviewSettings;
use owb_project::{parse_project, Project};
use serde::{Deserialize, Serialize};

/// Format tag of the persisted instrument state payload (`format` field).
pub const STATE_FORMAT: u32 = 1;

/// Key under which the serialised [`InstrumentState`] travels in the host state's
/// `fields` map (`Params::serialize_fields` / `deserialize_fields`).
pub const STATE_FIELD: &str = "instrument";

/// One CC-learn entry: MIDI CC number → registry host parameter id (`s4-06`).
///
/// `cc` is a 7-bit MIDI controller number (`0..=127`); `param_id` is one of the 41
/// `owb_params::table::registry().host_params_instrument()` ids. Validation is explicit
/// ([`CcBinding::validate`]) so a malformed state payload is rejected by
/// [`InstrumentState::from_bytes`] instead of silently indexing outside the parameter
/// table. A binding is unique both by `cc` and by `param_id` inside a state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CcBinding {
    /// MIDI CC number, `0..=127`.
    pub cc: u8,
    /// Registry host parameter id (one of the 41 instrument host parameters).
    pub param_id: String,
}

impl CcBinding {
    /// Validate this single binding: `cc <= 127` and `param_id` names one of the 41
    /// registry host parameters.
    pub fn validate(&self) -> Result<(), String> {
        if self.cc > 127 {
            return Err(format!(
                "instrument state: cc binding: cc {} is out of range (must be <= 127)",
                self.cc
            ));
        }
        let registry = owb_params::table::registry();
        if !registry
            .host_params_instrument()
            .any(|spec| spec.id == self.param_id.as_str())
        {
            return Err(format!(
                "instrument state: cc binding: param_id \"{}\" is not a host parameter",
                self.param_id
            ));
        }
        Ok(())
    }
}

/// Validate a whole CC-learning table: every entry valid, no duplicate `cc`, no duplicate
/// `param_id`.
pub fn validate_cc_bindings(bindings: &[CcBinding]) -> Result<(), String> {
    for binding in bindings {
        binding.validate()?;
    }
    for (index, binding) in bindings.iter().enumerate() {
        for earlier in &bindings[..index] {
            if earlier.cc == binding.cc {
                return Err(format!(
                    "instrument state: cc binding: duplicate cc {}",
                    binding.cc
                ));
            }
            if earlier.param_id == binding.param_id {
                return Err(format!(
                    "instrument state: cc binding: duplicate param_id \"{}\"",
                    binding.param_id
                ));
            }
        }
    }
    Ok(())
}

/// How the voice's loop phase follows the host transport (`s4-09`).
///
/// - [`TransportMode::FreeRun`] (default): the free-running instrument — the phase advances
/// on every rendered sample while the note gate is open, independent of the host transport.
/// - [`TransportMode::FollowHost`]: in frame-locked pitch mode (`sync_to_display`, i.e.
/// `inst.pitch_mode` = `"frame_locked"`) the voice is frozen while the host transport is
/// not playing (`!context.transport().playing`): it keeps emitting from its current loop
/// position without advancing the phase, and resumes when the transport plays. In
/// free-rate pitch mode it behaves like [`TransportMode::FreeRun`].
///
/// Serialised lowercase (`"freerun"` / `"followhost"`) in the state options; it is a state
/// option, not a host parameter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportMode {
    /// Free-running instrument (default): phase advances regardless of the host transport.
    #[default]
    FreeRun,
    /// Follow the host transport: freeze the loop phase while the host transport is stopped
    /// (frame-locked pitch mode only).
    FollowHost,
}

/// Options persisted beside the embedded document.
///
/// `frame_locked` mirrors the `inst.pitch_mode` host parameter (`true` = frame-locked
/// "sync to display", `false` = free rate) at save time; `preset` names the preset when
/// the state was saved as one; `cc_bindings` is the plugin's CC-learn table (`s4-06`);
/// `transport` is the free-running vs follow-host option (`s4-09`); `preview` is the
/// editor preview settings (`s7-01`: raster edge + preview fps, never a host parameter).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateOptions {
    /// Mirrored `inst.pitch_mode`: `true` = frame-locked, `false` = free rate (D1 default).
    #[serde(default)]
    pub frame_locked: bool,
    /// Preset name when this state is a saved preset (`None` for a plain session state).
    #[serde(default)]
    pub preset: Option<String>,
    /// CC-learn bindings (CC number → host parameter id). Missing field = empty table.
    #[serde(default)]
    pub cc_bindings: Vec<CcBinding>,
    /// Transport option (`s4-09`): free-running (default) vs follow host transport.
    /// Missing field = [`TransportMode::FreeRun`] so older payloads still decode.
    #[serde(default)]
    pub transport: TransportMode,
    /// Editor preview settings (`s7-01`): raster edge + preview fps. Missing field =
    /// [`PreviewSettings::default`] (256 px, 30 fps); malformed settings reject the state.
    /// A state option, never a host parameter (D14).
    #[serde(default)]
    pub preview: PreviewSettings,
}

/// The persisted instrument state: format tag, embedded `.owb` document text and options.
///
/// A preset is a saved [`to_bytes`][Self::to_bytes] payload (see the module docs).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstrumentState {
    /// Payload format tag; only [`STATE_FORMAT`] (1) is valid.
    pub format: u32,
    /// The embedded `.owb` project document as exact text (`None` = no document loaded).
    #[serde(default)]
    pub project_json: Option<String>,
    /// Mirrored options / preset name.
    #[serde(default)]
    pub options: StateOptions,
}

impl Default for InstrumentState {
    fn default() -> Self {
        Self {
            format: STATE_FORMAT,
            project_json: None,
            options: StateOptions::default(),
        }
    }
}

impl InstrumentState {
    /// A state with no document and default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// The same state, marked as the preset called `name`.
    pub fn with_preset(mut self, name: impl Into<String>) -> Self {
        self.options.preset = Some(name.into());
        self
    }

    /// Validate the format tag and, when a document is embedded, parse and validate it.
    ///
    /// The document must pass [`parse_project`] and [`Project::validate`]; both errors are
    /// returned as `Err(String)`.
    pub fn validate(&self) -> Result<(), String> {
        self.checked_project().map(|_| ())
    }

    /// Validate and return the parsed project, if a document is embedded.
    ///
    /// Private: [`validate`][Self::validate] and [`InstrumentDocument::apply_state`] share
    /// this one check so the document is parsed once per decode.
    fn checked_project(&self) -> Result<Option<Project>, String> {
        if self.format != STATE_FORMAT {
            return Err(format!(
                "instrument state: format {} is not {STATE_FORMAT}",
                self.format
            ));
        }
        validate_cc_bindings(&self.options.cc_bindings)?;
        self.options.preview.validate()?;
        let Some(text) = &self.project_json else {
            return Ok(None);
        };
        let project = parse_project(text)?;
        project.validate()?;
        Ok(Some(project))
    }

    /// Serialise the state as JSON bytes (the embedded document stays text, so a `.owb`
    /// round-trips byte-for-byte).
    ///
    /// Serialising does not validate; [`from_bytes`][Self::from_bytes] is the validating
    /// decode. Never panics.
    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(self).map_err(|err| format!("instrument state: cannot serialise: {err}"))
    }

    /// Decode and validate a state payload.
    ///
    /// Rejects non-JSON bytes, a missing/unknown `format`, unknown fields and a document
    /// that fails [`parse_project`] + [`Project::validate`]; never panics on arbitrary
    /// input.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let state: Self = serde_json::from_slice(bytes)
            .map_err(|err| format!("instrument state: cannot parse JSON: {err}"))?;
        state.validate()?;
        Ok(state)
    }
}

/// The document currently loaded into the instrument: exact `.owb` text, its parsed
/// [`Project`] and the preset name (if the state was a saved preset).
///
/// Pure logic, no host types and no `nih_plug` calls; the plugin and its params share it
/// behind an `Arc<Mutex<…>>` (`s4-05`). Every mutating method builds its result before
/// replacing anything, so a rejected load leaves the previous document untouched.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InstrumentDocument {
    /// Exact `.owb` text of the loaded document (the source for state save).
    project_json: Option<String>,
    /// The parsed, validated document (absent until one loads successfully).
    project: Option<Project>,
    /// Preset name from the last applied state, or `None` for a plain document.
    preset: Option<String>,
    /// CC-learn bindings (`s4-06`), independent of the document lifecycle: loading or
    /// clearing the `.owb` document does not wipe the MIDI map.
    cc_bindings: Vec<CcBinding>,
    /// Persisted transport option (`s4-09`), independent of the document lifecycle.
    transport: TransportMode,
    /// Persisted editor preview settings (`s7-01`), independent of the document lifecycle.
    preview: PreviewSettings,
}

impl InstrumentDocument {
    /// An empty document: nothing loaded, no preset.
    pub fn new() -> Self {
        Self::default()
    }

    /// `true` once a document has loaded.
    pub fn is_loaded(&self) -> bool {
        self.project.is_some()
    }

    /// The exact `.owb` text last loaded successfully, if any.
    pub fn project_json(&self) -> Option<&str> {
        self.project_json.as_deref()
    }

    /// The parsed document last loaded successfully, if any.
    pub fn project(&self) -> Option<&Project> {
        self.project.as_ref()
    }

    /// The preset name carried by the last applied state, if any.
    pub fn preset(&self) -> Option<&str> {
        self.preset.as_deref()
    }

    /// Options for the current document (the preset name, CC bindings, transport mode and
    /// preview settings; `frame_locked` is filled from the live host params at save time).
    pub fn options(&self) -> StateOptions {
        StateOptions {
            frame_locked: false,
            preset: self.preset.clone(),
            cc_bindings: self.cc_bindings.clone(),
            transport: self.transport,
            preview: self.preview,
        }
    }

    /// The persisted editor preview settings (`s7-01`).
    pub fn preview_settings(&self) -> PreviewSettings {
        self.preview
    }

    /// Set the persisted editor preview settings (`s7-01`). Validates first: `Err` leaves
    /// the previous settings untouched. Host-thread editor option.
    pub fn set_preview_settings(&mut self, settings: PreviewSettings) -> Result<(), String> {
        settings.validate()?;
        self.preview = settings;
        Ok(())
    }

    /// The persisted transport option (`s4-09`).
    pub fn transport_mode(&self) -> TransportMode {
        self.transport
    }

    /// Set the persisted transport option (`s4-09`). Host-thread option toggle; the plugin
    /// mirrors it into the lock-free atomic `process` reads.
    pub fn set_transport_mode(&mut self, mode: TransportMode) {
        self.transport = mode;
    }

    /// The CC-learn bindings currently stored (`s4-06`), in insertion order.
    pub fn cc_bindings(&self) -> &[CcBinding] {
        &self.cc_bindings
    }

    /// Bind `cc` to the host parameter `param_id`, replacing any older binding for that
    /// CC or for that parameter id (`s4-06`). Validates the binding first; `Err` leaves the
    /// table untouched.
    pub fn bind_cc(&mut self, cc: u8, param_id: &str) -> Result<(), String> {
        let binding = CcBinding {
            cc,
            param_id: param_id.to_string(),
        };
        binding.validate()?;
        self.cc_bindings
            .retain(|existing| existing.cc != binding.cc && existing.param_id != binding.param_id);
        self.cc_bindings.push(binding);
        Ok(())
    }

    /// Replace the whole CC-learning table from an already validated state payload.
    pub fn set_cc_bindings(&mut self, bindings: Vec<CcBinding>) -> Result<(), String> {
        validate_cc_bindings(&bindings)?;
        self.cc_bindings = bindings;
        Ok(())
    }

    /// Mark the current state as the preset called `name` (or clear it with `None`).
    pub fn set_preset(&mut self, name: Option<&str>) {
        self.preset = name.map(str::to_string);
    }

    /// Load `.owb` text: parse and validate it, then replace the document (and clear any
    /// preset name). `Err` leaves the previous document untouched.
    pub fn load_project_json(&mut self, text: &str) -> Result<(), String> {
        let project = parse_project(text)?;
        project.validate()?;
        self.project_json = Some(text.to_string());
        self.project = Some(project);
        self.preset = None;
        Ok(())
    }

    /// Remove the document and preset name (the CC-learning table, transport option and
    /// preview settings are plugin options, not document lifecycle, and are kept).
    pub fn clear(&mut self) {
        self.project_json = None;
        self.project = None;
        self.preset = None;
    }

    /// Apply a decoded [`InstrumentState`]: validate it, build the parsed document into
    /// locals, then replace the document, preset name, CC-learning table, transport option
    /// and preview settings. `Err` leaves the previous document/options untouched.
    ///
    /// Host parameter values are not written here: nih-plug restores `PluginState.params`
    /// through `param_map()` before calling the state hook, and its public parameter API
    /// exposes no plain-value setter.
    pub fn apply_state(&mut self, state: &InstrumentState) -> Result<(), String> {
        let project = state.checked_project()?;
        let project_json = state.project_json.clone();
        let cc_bindings = state.options.cc_bindings.clone();
        let transport = state.options.transport;
        let preview = state.options.preview;
        self.project_json = project_json;
        self.project = project;
        self.preset = state.options.preset.clone();
        self.cc_bindings = cc_bindings;
        self.transport = transport;
        self.preview = preview;
        Ok(())
    }
}
