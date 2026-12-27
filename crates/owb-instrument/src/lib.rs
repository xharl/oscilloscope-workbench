//! `owb-instrument` — the oscilloscope workbench as a CLAP instrument: the host parameter
//! shell.
//!
//! This crate is the instrument's CLAP surface and nothing else: [`InstrumentParams`] carries
//! one host parameter per `owb_params::table::registry().host_params_instrument()` entry (the
//! registry query `class == Signal && automatable`), and [`OwbInstrument`] exposes them to the
//! host. MIDI input (notes on/off, velocity, pitch bend, CC) drives [`MidiState`], which turns
//! them into a scan-loop rate and gate. The voice engine ([`Voice`], ) turns a
//! compiled closed loop into the stereo XY signal (left = X, right = Y) at that rate; until a
//! loop source is installed via [`OwbInstrument::set_loop_source`], `process` emits silence.
//!
//! ```text
//! owb_params::table::registry()  (class == Signal && automatable)
//! |
//! |  InstrumentParams::default  (one field per entry, registry order)
//! v
//! owb-instrument CLAP shell  (host automation / generic UI)
//! |
//! |  process: MIDI events -> MidiState -> advance (voice engine: )
//! v
//! stereo buffer  (L = X, R = Y)
//! ```
//!
//! # Loading it in a host
//!
//! ```text
//! cargo build -p owb-instrument --release
//! cp target/release/libowb_instrument.so ~/.clap/owb-instrument.clap
//! ```
//!
//! Any CLAP host should list it as an instrument (no input ports, stereo output).

use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use nih_plug::prelude::*;
use owb_params::ParamSpec;

mod loop_build;
mod midi;
mod params;
pub mod preview;
mod state;
mod voice;

#[cfg(test)]
mod tests;

pub use loop_build::loop_source_from_document;
pub use midi::{
    bend_semitones, rate_hz, MidiOut, MidiState, MAX_DEFLECTION_SCALE, RATE_MAX_HZ, RATE_MIN_HZ,
};
pub use params::{pitch_mode_syncs_to_display, InstrumentParams, HOST_PARAM_COUNT};
pub use preview::{PreviewSettings, ScopePreview, DEFAULT_PREVIEW_FPS, DEFAULT_PREVIEW_RASTER};
pub use state::{
    validate_cc_bindings, CcBinding, InstrumentDocument, InstrumentState, StateOptions,
    TransportMode, STATE_FIELD, STATE_FORMAT,
};
pub use voice::{LoopSource, Voice, BANK_COUNT, DEFAULT_DISPLAY_FPS};

/// Number of 7-bit MIDI CC numbers (`0..=127`).
const CC_COUNT: usize = 128;
/// Tolerance (normalised units) for deciding that the host has written a parameter since
/// the CC wrote it.
const HOST_TAKEOVER_EPS: f32 = 1e-6;

/// Shared lock-free CC-learn table and audio→host pending-learn queue (`s4-06`).
///
/// `specs` is the registry's host-parameter list in `InstrumentParams` field order
/// (`host_params_instrument()`), fixed for the lifetime of the plugin. `targets[cc]` is
/// `0` when CC `cc` is unbound, otherwise `host_index + 1` into `specs`: the precomputed
/// CC → parameter lookup the audio thread reads without locking or allocating (index →
/// `ParamPtr` is the immutable `OwbInstrument::param_ptrs` table, built once from
/// `param_map()` at construction). `pending_binds[cc]` carries a binding learned on the
/// audio thread until the host thread commits it into the shared [`InstrumentDocument`]
/// (and therefore into state options). The audio thread only performs fixed-size atomic
/// loads/stores here: it never calls `param_map()`, never locks and never allocates.
struct CcShared {
    specs: Vec<ParamSpec>,
    targets: [AtomicU8; CC_COUNT],
    pending_binds: [AtomicU8; CC_COUNT],
}

impl CcShared {
    fn new(specs: Vec<ParamSpec>) -> Self {
        Self {
            specs,
            targets: std::array::from_fn(|_| AtomicU8::new(0)),
            pending_binds: std::array::from_fn(|_| AtomicU8::new(0)),
        }
    }

    /// Precomputed host-parameter index for `cc` (`None` when unbound). Lock-free read.
    fn target(&self, cc: u8) -> Option<u8> {
        if cc as usize >= CC_COUNT {
            return None;
        }
        let slot = self.targets[cc as usize].load(Ordering::Acquire);
        if slot == 0 {
            None
        } else {
            Some(slot - 1)
        }
    }

    /// Install a learned binding into the audio-side table and queue it for persistence.
    /// Only fixed-size atomic stores and a fixed 128-slot scan: allocation-free and
    /// lock-free for the audio thread.
    fn learn_bind(&self, cc: u8, host_index: u8) {
        if cc as usize >= CC_COUNT || host_index as usize >= HOST_PARAM_COUNT {
            return;
        }
        let slot = host_index + 1;
        // One CC per parameter id: replace an older binding for this parameter on another CC.
        for other in 0..CC_COUNT {
            if other != cc as usize && self.targets[other].load(Ordering::Acquire) == slot {
                self.targets[other].store(0, Ordering::Release);
                self.pending_binds[other].store(0, Ordering::Release);
            }
        }
        self.targets[cc as usize].store(slot, Ordering::Release);
        self.pending_binds[cc as usize].store(slot, Ordering::Release);
    }

    /// Commit audio-thread learned bindings into the shared document (host thread only).
    fn commit_pending(&self, document: &mut InstrumentDocument) {
        for cc in 0..CC_COUNT {
            let slot = self.pending_binds[cc].swap(0, Ordering::AcqRel);
            if slot == 0 {
                continue;
            }
            let host_index = (slot - 1) as usize;
            if let Some(spec) = self.specs.get(host_index) {
                let _ = document.bind_cc(cc as u8, spec.id);
            }
        }
    }

    /// Republish the audio-side CC table from a validated binding list (host thread, on
    /// state restore). Discards any uncommitted pending learn: a restored state wins.
    fn publish(&self, bindings: &[CcBinding]) {
        for cc in 0..CC_COUNT {
            self.targets[cc].store(0, Ordering::Release);
            self.pending_binds[cc].store(0, Ordering::Release);
        }
        for binding in bindings {
            if binding.cc as usize >= CC_COUNT {
                continue;
            }
            if let Some(host_index) = self
                .specs
                .iter()
                .position(|spec| spec.id == binding.param_id.as_str())
            {
                if host_index < HOST_PARAM_COUNT {
                    self.targets[binding.cc as usize]
                        .store((host_index + 1) as u8, Ordering::Release);
                }
            }
        }
    }
}

/// Map a normalised `0..=1` value onto a host parameter's plain value using the same
/// linear rule as the pinned `FloatParam::preview_plain` / `IntParam::preview_plain`.
fn cc_normalized_to_plain(spec: &ParamSpec, normalized: f32) -> f32 {
    let n = if normalized.is_finite() {
        normalized.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let min = spec.min as f32;
    let max = spec.max as f32;
    if spec.step >= 1.0 {
        (n * (max - min)).round() as i32 as f32 + min
    } else {
        n * (max - min) + min
    }
}

/// An armed CC-learn target: which registry host parameter the next MIDI CC binds to.
#[derive(Debug, Clone, Copy)]
struct CcLearnTarget {
    param_id: &'static str,
    host_index: u8,
}

/// A CC-written parameter override: the plain value the CC wrote plus the host
/// parameter's normalised baseline at write time (used for host-takeover detection).
#[derive(Debug, Clone, Copy)]
struct CcOverride {
    plain: f32,
    host_baseline_norm: f32,
}

/// The plugin's `Params` object: the 41 registry-driven host parameters (s4-01) plus the D4
/// state hook.
///
/// nih-plug's `Params` trait is the only state hook in this pin (`serialize_fields` /
/// `deserialize_fields`, stored in `PluginState::fields`; `Plugin` has no `state` method).
/// `#[derive(Params)]` on [`InstrumentParams`] only persists `#[persist]` fields and cannot
/// reject malformed input, so the impl is written out here: `param_map()` delegates to the
/// derived map (all 41 host params travel in `PluginState.params` through their `ParamPtr`s,
/// which is how the wrapper serialises/restores host parameter values), and
/// `serialize_fields()` / `deserialize_fields()` carry the [`InstrumentState`] JSON under
/// [`STATE_FIELD`].
///
/// Deref hands the 41 fields through `Deref<Target = InstrumentParams>` without copying
/// them; the parameter pointers stay stable for the wrapper's lifetime because the inner
/// [`InstrumentParams`] is never moved or replaced.
pub struct InstrumentHostParams {
    params: InstrumentParams,
    state: Arc<Mutex<InstrumentDocument>>,
    cc: Arc<CcShared>,
    /// Lock-free mirror of the persisted `StateOptions.transport` option (`s4-09`):
    /// `true` = `FollowHost`, `false` = `FreeRun`. Written by the host-thread setter / state
    /// restore and read by `process` with an atomic load (no lock in the audio thread).
    follow_host: Arc<AtomicBool>,
}

impl InstrumentHostParams {
    /// Wrap the registry-driven host params with a fresh empty document store.
    pub fn new(params: InstrumentParams) -> Self {
        let specs: Vec<ParamSpec> = owb_params::table::registry()
            .host_params_instrument()
            .copied()
            .collect();
        Self {
            params,
            state: Arc::new(Mutex::new(InstrumentDocument::new())),
            cc: Arc::new(CcShared::new(specs)),
            follow_host: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The inner registry-driven host parameter set.
    pub fn params(&self) -> &InstrumentParams {
        &self.params
    }

    /// Handle to the shared document store (the same `Arc` the plugin holds).
    pub fn document_handle(&self) -> Arc<Mutex<InstrumentDocument>> {
        self.state.clone()
    }

    /// Handle to the shared CC-learn table (the same `Arc` the plugin holds).
    fn cc_handle(&self) -> Arc<CcShared> {
        self.cc.clone()
    }

    /// Handle to the lock-free transport-mode mirror (the same `Arc` the plugin holds).
    fn transport_handle(&self) -> Arc<AtomicBool> {
        self.follow_host.clone()
    }

    /// The current CC-learn bindings after committing any learn captured on the audio
    /// thread into the shared document.
    pub fn cc_bindings(&self) -> Vec<CcBinding> {
        let mut document = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.cc.commit_pending(&mut document);
        document.cc_bindings().to_vec()
    }

    /// The current state payload: the embedded document text plus options.
    ///
    /// Commits any audio-thread-learned CC binding into the shared document first, so a
    /// state save right after a learn includes it. `options.frame_locked` is mirrored from
    /// the live `inst.pitch_mode` host parameter (`sync_to_display`) at save time;
    /// `options.preset` and `options.cc_bindings` come from the document store.
    pub fn instrument_state(&self) -> InstrumentState {
        let frame_locked = self.params.sync_to_display();
        let mut document = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.cc.commit_pending(&mut document);
        let mut options = document.options();
        options.frame_locked = frame_locked;
        InstrumentState {
            format: STATE_FORMAT,
            project_json: document.project_json().map(str::to_string),
            options,
        }
    }

    /// Serialise the persisted fields: the [`InstrumentState`] JSON text under
    /// [`STATE_FIELD`] (always written, even with no document, so options travel).
    pub fn serialize_state(&self) -> BTreeMap<String, String> {
        let mut fields = BTreeMap::new();
        if let Ok(bytes) = self.instrument_state().to_bytes() {
            if let Ok(text) = String::from_utf8(bytes) {
                fields.insert(STATE_FIELD.to_string(), text);
            }
        }
        fields
    }

    /// Restore persisted fields. `Err` is returned for a malformed payload and the previous
    /// document/options are left untouched; a map without [`STATE_FIELD`] is a no-op.
    ///
    /// Host parameter values are restored by nih-plug from `PluginState.params` (through
    /// `param_map()`) before this hook runs; this method only decodes and applies the
    /// [`InstrumentState`] payload (document + options).
    pub fn deserialize_state(&self, serialized: &BTreeMap<String, String>) -> Result<(), String> {
        let Some(payload) = serialized.get(STATE_FIELD) else {
            return Ok(());
        };
        let state = InstrumentState::from_bytes(payload.as_bytes())?;
        let mut document = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        document.apply_state(&state)?;
        // Host thread: rebuild the audio-side CC table from the restored bindings and
        // mirror the restored transport option into the atomic `process` reads.
        self.cc.publish(document.cc_bindings());
        self.follow_host.store(
            document.transport_mode() == TransportMode::FollowHost,
            Ordering::Release,
        );
        Ok(())
    }
}

impl Deref for InstrumentHostParams {
    type Target = InstrumentParams;

    fn deref(&self) -> &InstrumentParams {
        &self.params
    }
}

// The pin exposes plugin state through `Params::serialize_fields` / `deserialize_fields`
// (stored in `PluginState::fields`); the `#[derive(Params)]` macro only generates those
// for `#[persist]` fields and cannot reject malformed values, so the impl is written out
// here. `param_map` delegates to the derived map for the 41 host parameters, so their
// values travel in `PluginState.params` as usual (s5-03 mirrors this shape).
unsafe impl Params for InstrumentHostParams {
    fn param_map(&self) -> Vec<(String, ParamPtr, String)> {
        self.params.param_map()
    }

    fn serialize_fields(&self) -> BTreeMap<String, String> {
        self.serialize_state()
    }

    fn deserialize_fields(&self, serialized: &BTreeMap<String, String>) {
        // The trait method returns `()`, so a rejection cannot surface to the wrapper;
        // `deserialize_state` is the fallible form and leaves the previous state intact.
        let _ = self.deserialize_state(serialized);
    }
}

/// The instrument shell: the host parameter set, shared with the host through an `Arc`, plus
/// the MIDI input state, the optional voice engine and the D4 state document.
///
/// It holds no renderer and does no I/O; [`OwbInstrument::set_loop_source`] installs the
/// compiled closed loop and `process` renders it through the [`Voice`].
/// With no loop source installed the output stays silence. The embedded project document
/// (`.owb` text + parsed [`owb_project::Project`]) lives behind a shared [`Mutex`] with the
/// params' state hook and is only touched on the host thread (`load_project` / state
/// hook), never in `process`.
pub struct OwbInstrument {
    params: Arc<InstrumentHostParams>,
    midi: MidiState,
    voice: Option<Voice>,
    /// The D4 document store, shared with [`InstrumentHostParams`]'s state hook.
    state: Arc<Mutex<InstrumentDocument>>,
    /// Shared lock-free CC-learn table + pending-learn queue (same `Arc` as the params).
    cc: Arc<CcShared>,
    /// Lock-free mirror of the transport mode option (`s4-09`): `true` = `FollowHost`,
    /// `false` = `FreeRun`; same `Arc` as the params' state hook.
    transport_follow_host: Arc<AtomicBool>,
    /// Precomputed `param_map()` pointers indexed like `cc.specs` (registry host order);
    /// built once at construction, read-only afterwards.
    param_ptrs: [Option<ParamPtr>; HOST_PARAM_COUNT],
    /// Armed CC-learn target; host thread arms it (`begin_cc_learn`), audio thread consumes
    /// the next valid MIDI CC.
    learn_target: Option<CcLearnTarget>,
    /// Last normalised CC value written per CC number (`None` = not written yet); prevents
    /// re-writing an unchanged CC every block.
    cc_last_value: [Option<f32>; 128],
    /// Active CC-written overrides per host parameter, indexed like `cc.specs`.
    cc_overrides: [Option<CcOverride>; HOST_PARAM_COUNT],
    /// Precomputed host-parameter slots for the `inst.*` parameters `process` consumes.
    inst_gain_slot: Option<usize>,
    inst_glide_slot: Option<usize>,
    inst_keytrack_slot: Option<usize>,
    inst_deflection_slot: Option<usize>,
    inst_pitch_mode_slot: Option<usize>,
}

impl OwbInstrument {
    /// Build the instrument around a given registry-driven host parameter set (its default
    /// params when built via [`Default`]).
    pub fn with_params(params: InstrumentParams) -> Self {
        // Allocate the `Arc` first so the `ParamPtr`s taken from `param_map()` point into
        // the final heap location (moving the wrapper would move the inner params).
        let params = Arc::new(InstrumentHostParams::new(params));
        let state = params.document_handle();
        let cc = params.cc_handle();
        let transport_follow_host = params.transport_handle();
        // Precompute the host-parameter pointer table once from `param_map()` (host thread;
        // allocation allowed here, never in `process`). `param_map()` and `cc.specs` both
        // follow the registry's `host_params_instrument()` order.
        let mut param_ptrs = [None; HOST_PARAM_COUNT];
        for (id, ptr, _) in params.params().param_map() {
            if let Some(index) = cc.specs.iter().position(|spec| spec.id == id) {
                if index < HOST_PARAM_COUNT {
                    param_ptrs[index] = Some(ptr);
                }
            }
        }
        let slot_of = |id: &str| cc.specs.iter().position(|spec| spec.id == id);
        let inst_gain_slot = slot_of("inst.gain");
        let inst_glide_slot = slot_of("inst.glide");
        let inst_keytrack_slot = slot_of("inst.keytrack");
        let inst_deflection_slot = slot_of("inst.deflection");
        let inst_pitch_mode_slot = slot_of("inst.pitch_mode");
        Self {
            params,
            midi: MidiState::new(),
            voice: None,
            state,
            cc,
            transport_follow_host,
            param_ptrs,
            learn_target: None,
            cc_last_value: [None; 128],
            cc_overrides: [None; HOST_PARAM_COUNT],
            inst_gain_slot,
            inst_glide_slot,
            inst_keytrack_slot,
            inst_deflection_slot,
            inst_pitch_mode_slot,
        }
    }

    /// Block setup: copy the `inst.*` host parameters into the MIDI/voice state.
    ///
    /// Called once at the top of [`Plugin::process`] before events and `advance()`. Reads the
    /// host params (atomics) and writes plain fields on [`MidiState`]: `inst.glide` →
    /// glide ms, `inst.keytrack` → keytrack scale, `inst.deflection` → deflection scale,
    /// `inst.pitch_mode` → `sync_to_display`. `inst.gain` is read at the output stage via
    /// `OwbInstrument::effective_gain`. A currently active CC-written override for a
    /// param wins over the host value until the host writes (see the CC-learn takeover
    /// rule on [`OwbInstrument::begin_cc_learn`]). No allocation, locking or logging.
    fn apply_inst_params(&mut self) {
        self.refresh_cc_takeover();
        let glide_ms = self
            .cc_override_plain(self.inst_glide_slot)
            .unwrap_or_else(|| self.params.glide_ms());
        self.midi.set_glide_ms(glide_ms);
        let keytrack = self
            .cc_override_plain(self.inst_keytrack_slot)
            .unwrap_or_else(|| self.params.keytrack());
        self.midi.set_keytrack(keytrack);
        let deflection = self
            .cc_override_plain(self.inst_deflection_slot)
            .unwrap_or_else(|| self.params.deflection_scale());
        self.midi.set_deflection_scale(deflection);
        let sync_to_display = match self.cc_override_plain(self.inst_pitch_mode_slot) {
            Some(step) => pitch_mode_syncs_to_display(step.round() as i32),
            None => self.params.sync_to_display(),
        };
        self.midi.set_sync_to_display(sync_to_display);
    }

    /// `inst.gain` as a linear output gain, honouring an active CC-written override.
    fn effective_gain(&self) -> f64 {
        if let Some(plain) = self.cc_override_plain(self.inst_gain_slot) {
            return if plain.is_finite() {
                plain.clamp(0.0, 1.0)
            } else {
                0.8
            };
        }
        self.params.gain_linear()
    }

    /// The plain value an active CC-written override holds for `slot`, if any.
    fn cc_override_plain(&self, slot: Option<usize>) -> Option<f64> {
        let slot = slot?;
        self.cc_overrides
            .get(slot)
            .copied()
            .flatten()
            .map(|override_value| override_value.plain as f64)
    }

    /// Read a host parameter's current unmodulated normalised value through its precomputed
    /// `ParamPtr` (atomic load; lock-free, allocation-free).
    fn host_normalized_value(&self, host_index: usize) -> f32 {
        match self.param_ptrs.get(host_index).copied().flatten() {
            // SAFETY: `param_ptrs` was built from `param_map()` on `self.params`, which is
            // kept alive for the lifetime of `self` and never moved or replaced.
            Some(ptr) => unsafe { ptr.unmodulated_normalized_value() },
            None => f32::NAN,
        }
    }

    /// Host-automation takeover: drop any CC override whose host parameter has changed
    /// from the baseline captured when the CC wrote it (the host wrote the param since).
    /// Fixed-size scan of the 41 host params; allocation-free and lock-free.
    fn refresh_cc_takeover(&mut self) {
        for host_index in 0..HOST_PARAM_COUNT {
            let Some(override_value) = self.cc_overrides[host_index] else {
                continue;
            };
            let host_norm = self.host_normalized_value(host_index);
            if host_norm.is_finite()
                && (host_norm - override_value.host_baseline_norm).abs() > HOST_TAKEOVER_EPS
            {
                self.cc_overrides[host_index] = None;
            }
        }
    }

    /// Arm click-to-bind CC learn for the host parameter `param_id` (`s4-06`).
    ///
    /// The next valid MIDI CC event arriving in `process` binds `cc → param_id` (replacing
    /// any older binding for that CC or that parameter id), records the binding in the
    /// shared [`InstrumentDocument`] (and therefore in state options) and disarms. An
    /// unknown parameter id is rejected with `Err` and leaves the previous arming alone.
    ///
    /// # Binding / takeover rule (precedence with host automation)
    ///
    /// - A bound `MidiCC { cc, value }` writes the bound parameter's value now, mapping
    /// `value` (`0..=1`) through the same linear normalised→plain rule as the host
    /// parameter (`inst.glide` 0.5 → 1000 ms, etc.).
    /// - The **host may still write the parameter afterwards**: automation wins on the next
    /// host write. The CC write records the host parameter's normalised value at write
    /// time; on the next block (`apply_inst_params`), if the host value
    /// differs from that baseline the host has taken the parameter over and the CC
    /// override is dropped.
    /// - A CC that has **not moved** since the last written value is not re-written
    /// (the last value per CC is cached in a fixed `[Option<f32>; 128]`); after a host
    /// takeover, an unchanged CC therefore does not fight automation — moving the CC
    /// writes again.
    /// - The learn event itself binds only; it is **not** also applied as a parameter write.
    ///
    /// The CC → parameter lookup table is precomputed off the audio thread: the 41
    /// `ParamPtr`s come from `param_map()` once in [`OwbInstrument::with_params`], and the
    /// learned binding is installed into the fixed-size shared table with O(1) atomics in
    /// the audio thread. `process` never calls `param_map()`, locks or allocates.
    ///
    /// Note on the pinned nih-plug (`de42101`): `ParamPtr::set_normalized_value` /
    /// `ParamMut` are `pub(crate)` in the pin, so the plugin cannot write the host's
    /// `FloatParam`/`IntParam` atomics from the audio thread. The write is therefore
    /// carried by this plugin-side override layer (read by `process` and exposed through
    /// [`OwbInstrument::cc_param_value`]); a host automation write clears it as above.
    pub fn begin_cc_learn(&mut self, param_id: &str) -> Result<(), String> {
        let host_index = self
            .cc
            .specs
            .iter()
            .position(|spec| spec.id == param_id)
            .filter(|index| *index < HOST_PARAM_COUNT)
            .ok_or_else(|| {
                format!(
                    "cc learn: \"{param_id}\" is not one of the {HOST_PARAM_COUNT} host parameters"
                )
            })?;
        let param_id = self
            .cc
            .specs
            .get(host_index)
            .map(|spec| spec.id)
            .ok_or_else(|| format!("cc learn: \"{param_id}\" has no registry spec"))?;
        self.learn_target = Some(CcLearnTarget {
            param_id,
            host_index: host_index as u8,
        });
        Ok(())
    }

    /// Disarm CC learn without binding anything.
    pub fn cancel_cc_learn(&mut self) {
        self.learn_target = None;
    }

    /// The parameter id currently armed for CC learn, if any.
    pub fn cc_learn_target(&self) -> Option<&str> {
        self.learn_target.as_ref().map(|target| target.param_id)
    }

    /// The current CC-learn bindings (host thread; commits any audio-thread learn first).
    pub fn cc_bindings(&self) -> Vec<CcBinding> {
        self.params.cc_bindings()
    }

    /// The plain value an active CC-written override currently holds for `param_id`, if
    /// any (host thread inspection / tests). `None` when the CC does not own the param.
    pub fn cc_param_value(&self, param_id: &str) -> Option<f32> {
        let host_index = self.cc.specs.iter().position(|spec| spec.id == param_id)?;
        self.cc_overrides
            .get(host_index)
            .copied()
            .flatten()
            .map(|override_value| override_value.plain)
    }

    /// Audio-thread MIDI CC handling (`s4-06`): either binds the next CC while learn is
    /// armed, or writes the bound parameter. Allocation-free, lock-free, fixed-size only.
    fn on_midi_cc(&mut self, cc: u8, value: f32) {
        if cc as usize >= CC_COUNT {
            return;
        }
        let normalized = if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if let Some(target) = self.learn_target.take() {
            // Learn event: bind this CC to the armed param, persist via the pending queue,
            // and disarm. Not also applied as a parameter write.
            self.cc.learn_bind(cc, target.host_index);
            return;
        }
        let Some(host_index) = self.cc.target(cc) else {
            return;
        };
        let host_index = host_index as usize;
        if host_index >= HOST_PARAM_COUNT {
            return;
        }
        // A CC that has not moved since the last written value is not re-written.
        if self.cc_last_value[cc as usize] == Some(normalized) {
            return;
        }
        self.cc_last_value[cc as usize] = Some(normalized);
        let Some(spec) = self.cc.specs.get(host_index) else {
            return;
        };
        let plain = cc_normalized_to_plain(spec, normalized);
        let host_baseline_norm = self.host_normalized_value(host_index);
        self.cc_overrides[host_index] = Some(CcOverride {
            plain,
            host_baseline_norm,
        });
    }

    /// Install the compiled loop source the voice engine traces.
    ///
    /// Builds the [`Voice`] bank ladder at `fs` once, off the audio thread; passing a new
    /// source replaces any previous voice and resets the loop phase to 0. The compiled
    /// project / preview wiring calls this from setup, never from `process`.
    pub fn set_loop_source(&mut self, fs: f64, source: LoopSource) {
        self.voice = Some(Voice::new(fs, source));
    }

    /// Remove the installed loop source; `process` returns to silence.
    pub fn clear_loop_source(&mut self) {
        self.voice = None;
    }

    /// Rebuild the [`Voice`] from the embedded `.owb` document at `fs`, or clear it.
    ///
    /// Compiles the document currently held in the shared state store with
    /// [`loop_source_from_document`] and installs the resulting loop via
    /// [`OwbInstrument::set_loop_source`]. With no document loaded, or a document that
    /// fails to parse/compile, the voice is cleared ([`OwbInstrument::clear_loop_source`])
    /// so `process` stays silent and never panics. Returns whether a voice was installed.
    ///
    /// Host thread only (it parses the document and builds the voice bank ladder). The
    /// pinned nih-plug CLAP wrapper calls [`Plugin::initialize`] at activation **and again
    /// after every `clap.state.load`** (`set_state_inner`), which is what makes this path
    /// host-reachable; a sample-rate change re-runs `initialize` too, rebuilding the
    /// ladder at the new rate. `process` remains allocation-free and lock-free.
    pub fn rebuild_voice(&mut self, fs: f64) -> bool {
        let text = {
            let document = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            document.project_json().map(str::to_string)
        };
        let Some(text) = text else {
            self.clear_loop_source();
            return false;
        };
        match loop_source_from_document(&text) {
            Ok(source) => {
                self.set_loop_source(fs, source);
                true
            }
            Err(_) => {
                self.clear_loop_source();
                false
            }
        }
    }

    /// The installed voice, if any.
    pub fn voice(&self) -> Option<&Voice> {
        self.voice.as_ref()
    }

    /// The transport mode option (`s4-09`): [`TransportMode::FreeRun`] (default) or
    /// [`TransportMode::FollowHost`]. Reads the lock-free atomic mirror `process` uses.
    pub fn transport_mode(&self) -> TransportMode {
        if self.transport_follow_host.load(Ordering::Acquire) {
            TransportMode::FollowHost
        } else {
            TransportMode::FreeRun
        }
    }

    /// Set the transport mode option (`s4-09`), mirroring the persisted state hook: stores
    /// the mode in the shared state options (`StateOptions.transport`, so it travels in
    /// `state_bytes` / `serialize_fields`) and writes the atomic `process` reads.
    pub fn set_transport_mode(&mut self, mode: TransportMode) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_transport_mode(mode);
        self.transport_follow_host
            .store(mode == TransportMode::FollowHost, Ordering::Release);
    }

    /// The editor preview settings option (`s7-01`, `StateOptions.preview`): raster edge
    /// + preview fps. A state option, never a host parameter (D14).
    pub fn preview_settings(&self) -> PreviewSettings {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .preview_settings()
    }

    /// Set the editor preview settings option (`s7-01`), persisting them in the shared
    /// state options (`StateOptions.preview`, so they travel in `state_bytes` /
    /// `serialize_fields`). Validates first; `Err` leaves the previous settings untouched.
    /// Host-thread editor option, never a host parameter (D14).
    pub fn set_preview_settings(&mut self, settings: PreviewSettings) -> Result<(), String> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_preview_settings(settings)
    }

    /// Handle to the shared document store (same mutex as the params' state hook).
    pub fn document_handle(&self) -> Arc<Mutex<InstrumentDocument>> {
        self.state.clone()
    }

    /// The embedded `.owb` document text, exact as loaded, if any.
    pub fn document(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .project_json()
            .map(str::to_string)
    }

    /// The parsed, validated project document, if any (cloned out of the store).
    pub fn project(&self) -> Option<owb_project::Project> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .project()
            .cloned()
    }

    /// Load `.owb` text into the instrument (host thread). `Err` leaves the previous
    /// document untouched.
    pub fn load_project(&self, text: &str) -> Result<(), String> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .load_project_json(text)
    }

    /// Remove the embedded document (host thread); the instrument returns to silence /
    /// its host-param defaults.
    pub fn clear_project(&self) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    /// The current D4 state payload (document text + options mirrored from the host params).
    pub fn instrument_state(&self) -> InstrumentState {
        self.params.instrument_state()
    }

    /// Serialise the current state payload to bytes (`to_bytes`).
    pub fn state_bytes(&self) -> Result<Vec<u8>, String> {
        self.instrument_state().to_bytes()
    }

    /// Decode and apply a state payload. `Err` leaves the previous document/options
    /// untouched. On success the audio-side CC binding table is republished from the
    /// restored `cc_bindings` and the transport-mode mirror is updated from the restored
    /// `options.transport`.
    pub fn apply_state_bytes(&self, bytes: &[u8]) -> Result<(), String> {
        let state = InstrumentState::from_bytes(bytes)?;
        let mut document = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        document.apply_state(&state)?;
        self.cc.publish(document.cc_bindings());
        self.transport_follow_host.store(
            document.transport_mode() == TransportMode::FollowHost,
            Ordering::Release,
        );
        Ok(())
    }
}

impl Default for OwbInstrument {
    fn default() -> Self {
        Self::with_params(InstrumentParams::default())
    }
}

/// The editor preview is **deferred** (D9, decided: "instrument editor preview: later
/// (scope window standalone first)"), so this impl has no `editor()` override and the
/// pinned trait's default returns `None` (no in-plugin OS window). The host-free preview
/// core is [`ScopePreview`] + [`PreviewSettings`] in [`preview`] (`s7-01`): a future
/// `Editor` backend wraps it and drives it from the editor thread (it never touches the
/// audio thread or `process`); preview settings persist in `StateOptions.preview`.
/// Today the standalone preview is `owb scope <file.owb>` (`s4-08`).
impl Plugin for OwbInstrument {
    const NAME: &'static str = "OWB Instrument";
    const VENDOR: &'static str = "OWB";
    const URL: &'static str = "https://github.com/xharl/oscilloscope-workbench";
    const EMAIL: &'static str = "noreply@example.com";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    /// Instrument: no input ports, stereo output.
    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[AudioIOLayout {
        main_input_channels: None,
        main_output_channels: NonZeroU32::new(2),
        ..AudioIOLayout::const_default()
    }];

    /// `MidiCCs` (not `Basic`) is required for CC and pitch bend; no MIDI out.
    const MIDI_INPUT: MidiConfig = MidiConfig::MidiCCs;
    const MIDI_OUTPUT: MidiConfig = MidiConfig::None;

    /// `false` on purpose (`s4-07`): parameter/scene switches are **block-quantised**, not
    /// sample-accurate. `process` reads `apply_inst_params()` (glide, keytrack, deflection,
    /// pitch mode) once at block setup and `effective_gain()` once at the output stage — once
    /// per block, never per sample — so a host-automation or CC change applies to the next
    /// block, never mid-block. Kept at the pin's default; do not flip it.
    const SAMPLE_ACCURATE_AUTOMATION: bool = false;

    type SysExMessage = ();
    type BackgroundTask = ();

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    /// Rebuild the voice from the embedded document at the host sample rate.
    ///
    /// The pinned nih-plug CLAP wrapper calls this at activation and again after every
    /// `clap.state.load` (`set_state_inner`), and on a sample-rate change: that is the
    /// host-reachable path that compiles the embedded `.owb` document into a loop source.
    /// Host thread only; `process` stays allocation-free and lock-free.
    fn initialize(
        &mut self,
        _audio_io_layout: &AudioIOLayout,
        buffer_config: &BufferConfig,
        _context: &mut impl InitContext<Self>,
    ) -> bool {
        self.rebuild_voice(buffer_config.sample_rate as f64);
        true
    }

    /// Audio thread: no allocation, no locking, no logging.
    ///
    /// Drain the host's MIDI events (`context.next_event()`, available because `MIDI_INPUT` is
    /// `MidiCCs`) into [`MidiState`], advance glide/gate for this block, then render the voice
    /// engine if a loop source is installed: left = X, right = Y, at the MIDI rate (frame-locked
    /// snapped to `k * 60 fps` when `inst.pitch_mode` is frame-locked) and scaled by
    /// `MidiOut.deflection_gain * inst.gain`. With no loop source the channels are zero-filled
    /// so the host always gets a finite, centered stereo pair.
    ///
    /// # Transport option (`s4-09`)
    ///
    /// The transport mode is a **state option** (`StateOptions.transport`), not a host
    /// parameter — the host-param set stays the 41 registry ids. In `FreeRun` (the default)
    /// nothing changes: the voice advances every block exactly as before, independent of the
    /// host transport. In `FollowHost`, **and** only when the pitch mode is frame-locked
    /// (`out.sync_to_display`), the host transport is read (`context.transport()`) and the
    /// voice is frozen while the transport is not playing (`!playing`): it keeps emitting
    /// from its current loop position without advancing the phase; when the transport plays
    /// (or in free-rate pitch mode) it is unfrozen. The mode comes from the lock-free
    /// `AtomicBool` mirror written by [`OwbInstrument::set_transport_mode`] and state
    /// restore; reading it is one atomic load (no lock, no allocation).
    fn process(
        &mut self,
        buffer: &mut Buffer,
        _aux: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        let samples = buffer.samples() as u32;
        let sample_rate = context.transport().sample_rate;

        // Block setup: copy the inst.* host params into MidiState (glide, keytrack,
        // deflection, pitch mode) before draining events and advancing.
        self.apply_inst_params();

        // `NoteEvent` is `#[non_exhaustive]`: everything not handled here falls into `_`.
        while let Some(event) = context.next_event() {
            match event {
                NoteEvent::NoteOn { note, velocity, .. } => self.midi.note_on(note, velocity),
                NoteEvent::NoteOff { note, .. } => self.midi.note_off(note),
                NoteEvent::Choke { note, .. } => self.midi.choke(note),
                NoteEvent::MidiPitchBend { value, .. } => self.midi.pitch_bend(value),
                NoteEvent::MidiCC { cc, value, .. } => {
                    // CC-learn bind / bound-parameter write (allocation- and lock-free),
                    // then the built-in CC1/CC64/CC120/CC123 handling in `MidiState`.
                    self.on_midi_cc(cc, value);
                    self.midi.cc(cc, value);
                }
                _ => {}
            }
        }

        let out = self.midi.advance(samples, sample_rate);
        debug_assert!(out.rate_hz.is_finite());
        debug_assert!(out.target_rate_hz.is_finite());
        debug_assert!(out.deflection_gain.is_finite());

        // `inst.gain` trims whatever `process` writes (linear output gain, 0..=1); a CC
        // override for `inst.gain` wins until the host writes it.
        let gain = self.effective_gain();
        debug_assert!(gain.is_finite());

        // Follow-host transport option (`s4-09`): in `FreeRun` (default) never freeze and
        // never read the host transport; in `FollowHost` + frame-locked pitch mode freeze
        // the loop phase while the host transport is stopped. Computed before the mutable
        // `voice` borrow; the match short-circuits so `context.transport()` is only read
        // in `FollowHost` mode.
        let frozen = match self.transport_mode() {
            TransportMode::FreeRun => false,
            TransportMode::FollowHost if out.sync_to_display => !context.transport().playing,
            TransportMode::FollowHost => false,
        };

        if let Some(voice) = self.voice.as_mut() {
            // Choose the loop-length bank pair for the glide-followed rate (phase is kept)
            // and render. The voice scales by velocity/deflection gain; `inst.gain` is the
            // post trim. `MidiOut.deflection_gain` already carries `inst.deflection`.
            voice.set_rate(out.rate_hz, out.sync_to_display, DEFAULT_DISPLAY_FPS);
            voice.set_frozen(frozen);
            let voice_gain = out.deflection_gain * gain;
            debug_assert!(voice_gain.is_finite());
            let channels = buffer.as_slice();
            if channels.len() >= 2 {
                let (left, right) = channels.split_at_mut(1);
                voice.render(&mut *left[0], &mut *right[0], out.gate, voice_gain);
            } else {
                for channel in channels.iter_mut() {
                    for sample in channel.iter_mut() {
                        *sample = 0.0;
                    }
                }
            }
        } else {
            // No loop source installed: silence under the gain trim.
            let silence = (0.0_f64 * gain) as f32;
            for channel in buffer.as_slice() {
                for sample in channel.iter_mut() {
                    *sample = silence;
                }
            }
        }
        ProcessStatus::Normal
    }
}

impl ClapPlugin for OwbInstrument {
    const CLAP_ID: &'static str = "com.owb.owb-instrument";
    const CLAP_DESCRIPTION: Option<&'static str> = Some(
        "The oscilloscope workbench instrument: registry-driven host parameters (voice engine: )",
    );
    const CLAP_MANUAL_URL: Option<&'static str> = Some(Self::URL);
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = &[
        ClapFeature::Instrument,
        ClapFeature::Synthesizer,
        ClapFeature::Stereo,
    ];
}

nih_export_clap!(OwbInstrument);
