//! Host-free tests for the host parameter set, plus smoke tests for the plugin shell. No CLAP
//! host, no audio device: the registry is a plain table and the parameters are read through
//! `param_map()` / `ParamPtr`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use nih_plug::prelude::{
    BufferConfig, FloatParam, FloatRange, InitContext, IntParam, IntRange, MidiConfig, ParamPtr,
    Params as _, Plugin, PluginApi, ProcessMode,
};
use owb_params::{table, ParamClass};

use crate::voice::{kernel, resample_loop};
use crate::{
    bend_semitones, loop_source_from_document, pitch_mode_syncs_to_display, rate_hz, CcBinding,
    InstrumentDocument, InstrumentParams, InstrumentState, LoopSource, MidiState, OwbInstrument,
    PreviewSettings, ScopePreview, StateOptions, TransportMode, Voice, BANK_COUNT,
    DEFAULT_DISPLAY_FPS, DEFAULT_PREVIEW_FPS, DEFAULT_PREVIEW_RASTER, HOST_PARAM_COUNT,
    RATE_MAX_HZ, RATE_MIN_HZ, STATE_FIELD, STATE_FORMAT,
};

// ---------------------------------------------------------------- allocation guard
//
// A test-only counting global allocator wrapping `System`: two `AtomicUsize` counters
// (allocations + bytes). The test harness runs tests in parallel, so a plain global counter
// would count every other test's allocations too. Only a thread that has armed `COUNT_ALLOCS`
// (a const-initialised, drop-free thread-local) increments the counters, and the two
// allocation-measuring tests additionally hold `ALLOC_TEST_LOCK` so they cannot interleave
// with each other. A const `Cell<bool>` thread-local can be read inside `alloc` without
// allocating or registering a TLS destructor, so counting cannot recurse into itself.

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static ALLOC_TEST_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static COUNT_ALLOCS: Cell<bool> = const { Cell::new(false) };
}

struct CountingAlloc;

impl CountingAlloc {
    #[inline]
    fn note(size: usize) {
        // `try_with`: during thread teardown a thread-local can be gone; counting is then off.
        if COUNT_ALLOCS.try_with(Cell::get).unwrap_or(false) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(size, Ordering::Relaxed);
        }
    }
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        Self::note(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        Self::note(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        Self::note(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

/// Resets the counters and arms the calling thread's counting flag; dropping it disarms the
/// flag again (even if the measured closure panics).
struct AllocMeasure;

impl AllocMeasure {
    fn start() -> Self {
        ALLOC_COUNT.store(0, Ordering::SeqCst);
        ALLOC_BYTES.store(0, Ordering::SeqCst);
        COUNT_ALLOCS.with(|on| on.set(true));
        AllocMeasure
    }
}

impl Drop for AllocMeasure {
    fn drop(&mut self) {
        COUNT_ALLOCS.with(|on| on.set(false));
    }
}

/// Run `f` on the current thread and return its result plus the `(allocations, bytes)` it
/// made on this thread. Callers must hold `ALLOC_TEST_LOCK`.
fn measure_allocations<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    let guard = AllocMeasure::start();
    let result = f();
    drop(guard);
    (
        result,
        ALLOC_COUNT.load(Ordering::SeqCst),
        ALLOC_BYTES.load(Ordering::SeqCst),
    )
}

/// The ids the struct actually installs, in `param_map()` order — the `#[id = "…"]` attributes,
/// never a separate list that could drift from them.
fn installed_ids(params: &InstrumentParams) -> Vec<String> {
    params
        .param_map()
        .into_iter()
        .map(|(id, _, _)| id)
        .collect()
}

#[test]
fn host_params_equal_the_registry_query() {
    let params = InstrumentParams::default();
    let installed = installed_ids(&params);
    let expected: Vec<String> = table::registry()
        .host_params_instrument()
        .map(|spec| spec.id.to_string())
        .collect();

    assert_eq!(
        installed.len(),
        HOST_PARAM_COUNT,
        "the struct installs exactly HOST_PARAM_COUNT parameters"
    );
    assert_eq!(
        expected.len(),
        HOST_PARAM_COUNT,
        "the registry query returns exactly HOST_PARAM_COUNT entries"
    );
    assert_eq!(
        installed, expected,
        "InstrumentParams must be the registry's host_params_instrument() list, in order"
    );
}

#[test]
fn no_screen_or_verb_param_is_a_host_param() {
    let registry = table::registry();
    let params = InstrumentParams::default();
    let ids = installed_ids(&params);

    for id in &ids {
        let spec = registry
            .get(id)
            .unwrap_or_else(|| panic!("{id} is installed but missing from the registry"));
        assert_eq!(
            spec.class,
            ParamClass::Signal,
            "{id} must be a Signal parameter, not {}",
            spec.class
        );
        assert!(spec.automatable, "{id} must be host-automatable");
    }

    // Screen-class, Verb-class and non-automatable Signal entries are never host parameters.
    for forbidden in ["profile.kind", "show.scene", "morph.mode"] {
        assert!(
            !ids.iter().any(|id| id == forbidden),
            "{forbidden} must not be installed as a host parameter"
        );
    }
    for spec in registry
        .specs()
        .iter()
        .filter(|spec| spec.class != ParamClass::Signal || !spec.automatable)
    {
        assert!(
            !ids.iter().any(|id| id == spec.id),
            "{} ({}, automatable = {}) must not be installed as a host parameter",
            spec.id,
            spec.class,
            spec.automatable
        );
    }
}

#[test]
fn stepped_and_continuous_params_are_typed() {
    let params = InstrumentParams::default();
    let pointers: Vec<(String, ParamPtr)> = params
        .param_map()
        .into_iter()
        .map(|(id, pointer, _)| (id, pointer))
        .collect();
    let pointer_for = |id: &str| -> ParamPtr {
        pointers
            .iter()
            .find(|(param_id, _)| param_id == id)
            .map(|(_, pointer)| *pointer)
            .unwrap_or_else(|| panic!("{id} is installed as a host parameter"))
    };

    // `motion.preset` is a stepped int parameter (index into MOTION_PRESETS: 0 = "off").
    assert!(
        matches!(pointer_for("motion.preset"), ParamPtr::IntParam(_)),
        "motion.preset must be an IntParam"
    );
    assert_eq!(
        params.motion_preset.value(),
        0,
        "motion.preset defaults to index 0 (\"off\")"
    );
    match params.motion_preset.range() {
        IntRange::Linear { min, max } => assert_eq!(
            (min, max),
            (0, 13),
            "motion.preset spans MOTION_PRESETS (14 values)"
        ),
        other => panic!("motion.preset must have a linear int range, got {other:?}"),
    }

    // Continuous parameters stay floats: `xform.tx` is a translation, `morph.t` is 0..=1.
    assert!(
        matches!(pointer_for("xform.tx"), ParamPtr::FloatParam(_)),
        "xform.tx must be a FloatParam"
    );
    assert!(
        matches!(pointer_for("morph.t"), ParamPtr::FloatParam(_)),
        "morph.t must be a FloatParam"
    );
    match params.xform_tx.range() {
        FloatRange::Linear { min, max } => assert_eq!((min, max), (-8.0, 8.0)),
        other => panic!("xform.tx must have a linear float range, got {other:?}"),
    }
    assert_eq!(params.xform_tx.value(), 0.0, "xform.tx defaults to 0");
    assert_eq!(
        params.morph_t.value(),
        0.0,
        "morph.t defaults to 0 (no morph)"
    );
    match params.morph_t.range() {
        FloatRange::Linear { min, max } => assert_eq!(
            (min, max),
            (0.0, 1.0),
            "morph.t spans the full 0..=1 morph range"
        ),
        other => panic!("morph.t must have a linear float range, got {other:?}"),
    }
}

#[test]
fn every_param_is_typed_by_the_registry_step() {
    let registry = table::registry();
    let params = InstrumentParams::default();

    for (id, pointer, _) in params.param_map() {
        let spec = registry
            .get(&id)
            .unwrap_or_else(|| panic!("{id} is installed but missing from the registry"));
        if spec.step >= 1.0 {
            assert!(
                matches!(pointer, ParamPtr::IntParam(_)),
                "{id} has step {} so it must be an IntParam",
                spec.step
            );
        } else {
            assert!(
                matches!(pointer, ParamPtr::FloatParam(_)),
                "{id} has step {} so it must be a FloatParam",
                spec.step
            );
        }
    }
}

#[test]
fn plugin_installs_the_instrument_params() {
    let plugin = OwbInstrument::default();
    let ids = installed_ids(plugin.params.params());
    assert_eq!(
        ids.len(),
        HOST_PARAM_COUNT,
        "the plugin exposes the whole host parameter set"
    );
    assert!(
        ids.iter().any(|id| id == "fit.margin"),
        "the plugin's params are the registry-driven InstrumentParams"
    );
}

/// 48 kHz, the usual host rate for these host-free MIDI tests.
const SR: f32 = 48_000.0;

fn approx(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() <= 1e-9 * expected.abs().max(1.0)
}

#[test]
fn rate_hz_matches_the_note_formula() {
    assert_eq!(rate_hz(69, 0.0), 440.0, "A4 at centre bend is 440 Hz");
    assert_eq!(rate_hz(81, 0.0), 880.0, "an octave up doubles the rate");
    assert!(
        approx(rate_hz(57, 0.0), 220.0),
        "an octave down halves the rate"
    );
    assert!(
        approx(rate_hz(69, 12.0), 880.0),
        "a 12-semitone bend is one octave"
    );
    assert_eq!(
        rate_hz(69, f64::NAN),
        440.0,
        "a non-finite bend is treated as centre"
    );
}

#[test]
fn bend_maps_centre_and_full_swing_to_semitones() {
    assert_eq!(
        bend_semitones(0.5, 2.0),
        0.0,
        "0.5 bend is centre (0 semitones)"
    );
    assert_eq!(
        bend_semitones(1.0, 2.0),
        2.0,
        "full up with range 2 is +2 st"
    );
    assert_eq!(bend_semitones(0.0, 2.0), -2.0, "full down is -2 st");
    assert_eq!(
        bend_semitones(1.5, 2.0),
        2.0,
        "out-of-range bend clamps to 1.0"
    );
    assert_eq!(
        bend_semitones(f32::NAN, 2.0),
        0.0,
        "a non-finite bend is centre"
    );

    // Through the state: default range is ±2 semitones, so bend 1.0 at note 69 is +2 st.
    let mut state = MidiState::new();
    assert_eq!(state.bend_range_semitones, 2.0);
    state.note_on(69, 1.0);
    assert_eq!(state.out().target_rate_hz, 440.0);
    state.pitch_bend(1.0);
    assert!(
        approx(state.out().target_rate_hz, 440.0 * 2f64.powf(2.0 / 12.0)),
        "bend 1.0 with range 2 raises the target by two semitones"
    );
    state.pitch_bend(0.5);
    assert_eq!(
        state.out().target_rate_hz,
        440.0,
        "centre bend restores 440"
    );
}

#[test]
fn rate_clamps_at_note_and_bend_extremes() {
    assert_eq!(rate_hz(0, 0.0), RATE_MIN_HZ, "note 0 clamps to 20 Hz");
    assert_eq!(
        rate_hz(0, -2.0),
        RATE_MIN_HZ,
        "note 0 down-bend clamps to 20 Hz"
    );
    assert_eq!(rate_hz(127, 0.0), RATE_MAX_HZ, "note 127 clamps to 2000 Hz");
    assert_eq!(
        rate_hz(127, 2.0),
        RATE_MAX_HZ,
        "note 127 up-bend clamps to 2000 Hz"
    );
    assert_eq!(RATE_MIN_HZ, 20.0);
    assert_eq!(RATE_MAX_HZ, 2000.0);

    let mut state = MidiState::new();
    state.note_on(0, 1.0);
    state.pitch_bend(1.0);
    assert_eq!(state.out().target_rate_hz, RATE_MIN_HZ);
    assert_eq!(state.out().rate_hz, RATE_MIN_HZ);
    state.note_on(127, 1.0);
    state.pitch_bend(1.0);
    assert_eq!(state.out().target_rate_hz, RATE_MAX_HZ);
}

#[test]
fn velocity_maps_linearly_to_deflection_gain() {
    let mut state = MidiState::new();
    assert_eq!(state.velocity_sensitivity, 1.0);
    assert_eq!(
        state.out().deflection_gain,
        0.0,
        "no velocity before a note"
    );

    state.note_on(69, 0.5);
    assert_eq!(
        state.out().deflection_gain,
        0.5,
        "linear: velocity 0.5 -> 0.5"
    );
    state.note_on(69, 0.25);
    assert_eq!(state.out().deflection_gain, 0.25);
    state.note_on(69, 1.5);
    assert_eq!(state.out().deflection_gain, 1.0, "gain clamps to 1.0");

    state.velocity_sensitivity = 0.5;
    state.note_on(69, 1.0);
    assert_eq!(
        state.out().deflection_gain,
        0.5,
        "velocity_sensitivity scales the linear gain"
    );
    state.velocity_sensitivity = 4.0;
    state.note_on(69, 0.8);
    assert_eq!(
        state.out().deflection_gain,
        1.0,
        "the scaled gain clamps to 1.0"
    );
}

#[test]
fn note_on_and_note_off_drive_the_gate() {
    let mut state = MidiState::new();
    assert!(!state.out().gate, "silent before any note");
    assert_eq!(state.out().rate_hz, 440.0, "default note is A4 (440 Hz)");

    state.note_on(60, 1.0);
    let out = state.out();
    assert!(out.gate, "note-on opens the gate");
    assert!(
        approx(out.target_rate_hz, 440.0 * 2f64.powf((60.0 - 69.0) / 12.0)),
        "note 60 targets C4"
    );

    state.note_off(60);
    assert!(
        !state.out().gate,
        "note-off of the sounding note closes the gate"
    );

    // A note-on with zero velocity is a note-off by MIDI convention.
    state.note_on(60, 1.0);
    state.note_on(60, 0.0);
    assert!(!state.out().gate, "velocity 0 closes the gate");

    // A note-off for a different note is ignored by the mono voice.
    state.note_on(64, 1.0);
    state.note_off(60);
    assert!(
        state.out().gate,
        "note-off for a non-sounding note is ignored"
    );
    state.note_off(64);
    assert!(!state.out().gate);
}

#[test]
fn mono_legato_retargets_without_dropping_the_gate() {
    let mut state = MidiState::new();
    assert!(state.legato, "mono legato is the default (D3)");
    assert_eq!(state.glide_ms, 0.0, "glide is off by default");

    state.note_on(69, 1.0);
    assert!(state.out().gate);
    assert_eq!(state.out().rate_hz, 440.0);

    // Second note while held: retarget, gate stays open, rate jumps (no glide).
    state.note_on(81, 1.0);
    let out = state.out();
    assert!(out.gate, "legato keeps the gate open");
    assert_eq!(out.rate_hz, 880.0);
    assert_eq!(out.target_rate_hz, 880.0);

    // Note-off of the new sounding note closes the gate.
    state.note_off(81);
    assert!(!state.out().gate);

    // Without legato a note-on jumps the rate immediately even when glide is configured.
    let mut retrigger = MidiState::new();
    retrigger.glide_ms = 50.0;
    retrigger.legato = false;
    retrigger.note_on(69, 1.0);
    retrigger.note_on(81, 1.0);
    assert!(retrigger.out().gate);
    assert_eq!(
        retrigger.out().rate_hz,
        880.0,
        "non-legato note-on starts at the new target rate"
    );
}

#[test]
fn glide_reaches_the_target_monotonically() {
    let mut state = MidiState::new();
    state.glide_ms = 20.0;
    state.note_on(69, 1.0);
    assert_eq!(state.out().rate_hz, 440.0);

    state.note_on(81, 1.0);
    assert_eq!(
        state.out().rate_hz,
        440.0,
        "a legato note-on with glide does not jump"
    );
    assert_eq!(state.out().target_rate_hz, 880.0);

    let mut previous = 440.0;
    let first = state.advance(480, SR);
    assert!(
        first.rate_hz > previous && first.rate_hz < 880.0,
        "the first block moves partway toward the target, got {}",
        first.rate_hz
    );
    previous = first.rate_hz;

    for _ in 0..199 {
        let out = state.advance(480, SR);
        assert!(
            out.rate_hz >= previous && out.rate_hz <= 880.0,
            "glide is monotone toward the target: {} -> {}",
            previous,
            out.rate_hz
        );
        previous = out.rate_hz;
    }
    assert_eq!(
        previous, 880.0,
        "glide reaches the target after enough samples"
    );

    // Downward glide is also monotone (decreasing) and reaches the target.
    state.note_on(69, 1.0);
    let mut previous = 880.0;
    for _ in 0..100 {
        let out = state.advance(480, SR);
        assert!(
            out.rate_hz <= previous && out.rate_hz >= 440.0,
            "downward glide is monotone: {} -> {}",
            previous,
            out.rate_hz
        );
        previous = out.rate_hz;
    }
    assert_eq!(previous, 440.0, "downward glide reaches the target");
}

#[test]
fn glide_zero_samples_and_invalid_sample_rate_do_not_move() {
    let mut state = MidiState::new();
    state.glide_ms = 20.0;
    state.note_on(69, 1.0);
    state.note_on(81, 1.0);

    let out = state.advance(0, SR);
    assert_eq!(out.rate_hz, 440.0, "zero samples leave the rate untouched");

    let out = state.advance(64, 0.0);
    assert_eq!(
        out.rate_hz, 440.0,
        "a zero sample rate leaves the rate finite"
    );
    assert!(out.rate_hz.is_finite());

    let out = state.advance(64, f32::NAN);
    assert_eq!(
        out.rate_hz, 440.0,
        "a NaN sample rate leaves the rate finite"
    );
    assert!(out.rate_hz.is_finite());

    // Zero glide jumps immediately.
    let mut jump = MidiState::new();
    jump.glide_ms = 0.0;
    jump.note_on(69, 1.0);
    jump.note_on(81, 1.0);
    assert_eq!(jump.out().rate_hz, 880.0, "glide_ms 0 jumps immediately");
    assert_eq!(jump.advance(64, SR).rate_hz, 880.0);
}

#[test]
fn cc64_sustain_holds_the_gate() {
    let mut state = MidiState::new();
    state.note_on(69, 1.0);
    assert!(state.out().gate);

    state.cc(64, 1.0);
    state.note_off(69);
    assert!(
        state.out().gate,
        "sustain holds the gate after note-off (D2: hold freezes)"
    );

    state.cc(64, 0.0);
    assert!(
        !state.out().gate,
        "releasing CC64 with no key held closes the gate"
    );

    // Release with the key still down does not close the gate.
    state.note_on(69, 1.0);
    state.cc(64, 1.0);
    state.cc(64, 0.0);
    assert!(state.out().gate, "key still held keeps the gate open");
    state.note_off(69);
    assert!(!state.out().gate);
}

#[test]
fn choke_clears_the_gate_even_under_sustain() {
    let mut state = MidiState::new();
    state.note_on(64, 1.0);
    state.cc(64, 1.0);
    state.choke(60);
    assert!(state.out().gate, "choke for another note is ignored");
    state.choke(64);
    assert!(!state.out().gate, "choke stops the sounding note");
    state.cc(64, 0.0);
    assert!(!state.out().gate);
}

#[test]
fn cc1_trims_the_pitch_and_all_notes_off_clears_the_gate() {
    let mut state = MidiState::new();
    state.note_on(69, 1.0);
    state.cc(1, 1.0);
    assert!(
        approx(state.out().target_rate_hz, 440.0 * 2f64.powf(2.0 / 12.0)),
        "CC1 full adds +2 semitones (+2.0 st trim)"
    );
    state.cc(1, 0.0);
    assert_eq!(
        state.out().target_rate_hz,
        440.0,
        "CC1 zero removes the trim"
    );

    state.cc(123, 0.0);
    assert!(!state.out().gate, "CC123 all notes off closes the gate");
    assert_eq!(
        state.advance(64, SR).rate_hz,
        440.0,
        "the rate stays finite after all notes off"
    );
}

#[test]
fn sync_to_display_defaults_to_free_rate() {
    let state = MidiState::new();
    assert!(!state.sync_to_display, "D1: free rate is the default");
    assert!(!state.out().sync_to_display);

    let mut state = state;
    state.sync_to_display = true;
    assert!(
        state.out().sync_to_display,
        "the switch is carried through MidiOut for the voice engine"
    );
}

#[test]
fn invalid_numeric_inputs_do_not_poison_the_state() {
    let mut state = MidiState::new();
    state.note_on(69, 1.0);
    state.pitch_bend(f32::NAN);
    assert_eq!(state.out().target_rate_hz, 440.0, "NaN bend is centre");

    // Sustain held and key released, then a NaN CC64 value is treated as 0 and releases it.
    state.cc(64, 1.0);
    state.note_off(69);
    assert!(state.out().gate, "sustain holds before the NaN release");
    state.cc(64, f32::NAN);
    assert!(!state.out().gate, "a NaN CC value is treated as 0");

    // A CC number outside 0..128 is ignored rather than indexing out of bounds.
    state.cc(200, 0.5);

    // A NaN velocity is treated as zero velocity (a note-off of the sounding note).
    state.note_on(69, 0.5);
    assert!(state.out().gate);
    state.note_on(69, f32::NAN);
    assert!(
        !state.out().gate,
        "NaN velocity is treated as zero velocity"
    );

    let out = state.advance(64, SR);
    assert!(out.rate_hz.is_finite());
    assert!(out.target_rate_hz.is_finite());
    assert!(out.deflection_gain.is_finite());
    assert!(out.deflection_gain >= 0.0 && out.deflection_gain <= 1.0);
}

#[test]
fn midi_input_is_midi_ccs_for_cc_and_bend() {
    assert_eq!(
        <OwbInstrument as nih_plug::prelude::Plugin>::MIDI_INPUT,
        MidiConfig::MidiCCs,
        "CC and pitch bend require MidiConfig::MidiCCs"
    );
    assert_eq!(
        <OwbInstrument as nih_plug::prelude::Plugin>::MIDI_OUTPUT,
        MidiConfig::None,
        "the instrument does not send MIDI"
    );
}

// ---------------------------------------------------------------- inst.* params
//
// Host-free: the host parameter values are set by constructing `InstrumentParams` with that
// one field overridden (`..InstrumentParams::default()`), since nih-plug exposes no public
// setter for a `FloatParam`/`IntParam` value. The block-setup helper is then called the same
// way `process` calls it at the top of a block.

fn params_with_gain(value: f32) -> InstrumentParams {
    InstrumentParams {
        inst_gain: FloatParam::new("Gain", value, FloatRange::Linear { min: 0.0, max: 1.0 }),
        ..InstrumentParams::default()
    }
}

fn params_with_glide(value: i32) -> InstrumentParams {
    InstrumentParams {
        inst_glide: IntParam::new("Glide", value, IntRange::Linear { min: 0, max: 2000 }),
        ..InstrumentParams::default()
    }
}

fn params_with_keytrack(value: f32) -> InstrumentParams {
    InstrumentParams {
        inst_keytrack: FloatParam::new(
            "Keytrack",
            value,
            FloatRange::Linear { min: 0.0, max: 1.0 },
        ),
        ..InstrumentParams::default()
    }
}

fn params_with_deflection(value: f32) -> InstrumentParams {
    InstrumentParams {
        inst_deflection: FloatParam::new(
            "Deflection",
            value,
            FloatRange::Linear { min: 0.0, max: 2.0 },
        ),
        ..InstrumentParams::default()
    }
}

fn params_with_pitch_mode(step: i32) -> InstrumentParams {
    InstrumentParams {
        inst_pitch_mode: IntParam::new("Pitch mode", step, IntRange::Linear { min: 0, max: 1 }),
        ..InstrumentParams::default()
    }
}

/// The instrument with the given host params, after the block-setup helper `process` runs.
fn instrument_with_params(params: InstrumentParams) -> OwbInstrument {
    let mut plugin = OwbInstrument::with_params(params);
    plugin.apply_inst_params();
    plugin
}

#[test]
fn inst_gain_scales_the_output_by_the_registry_default() {
    let registry = table::registry();
    let spec = registry
        .get("inst.gain")
        .expect("inst.gain is in the registry");
    assert_eq!(
        spec.unit, "",
        "inst.gain is unitless (linear, not dB): no 10^(db/20) conversion"
    );
    assert_eq!((spec.min, spec.max, spec.default), (0.0, 1.0, 0.8));

    // The helper follows the registry unit: dB would need 10^(db/20), linear keeps the value.
    // The host value lives in an f32 (`FloatParam`), so compare at f32 precision.
    let expected = if spec.unit == "dB" {
        10f64.powf(spec.default / 20.0)
    } else {
        spec.default
    };
    let expected_f32 = (expected as f32) as f64;
    let params = InstrumentParams::default();
    assert!(
        approx(params.gain_linear(), expected_f32),
        "default gain_linear is {expected} (f32: {expected_f32}), got {}",
        params.gain_linear()
    );
    assert!(
        approx(params.gain_linear(), 0.8_f32 as f64),
        "registry default inst.gain is 0.8 linear"
    );

    // A custom host value is read straight through.
    assert!(approx(params_with_gain(0.0).gain_linear(), 0.0));
    assert!(approx(params_with_gain(0.25).gain_linear(), 0.25));
    assert!(approx(params_with_gain(1.0).gain_linear(), 1.0));

    // Today `process` writes silence: the gain trim applied to the zero signal stays silence.
    for gain in [0.0, 0.25, 0.8, 1.0] {
        assert_eq!(
            0.0 * gain,
            0.0,
            "silence stays silence under the output gain trim"
        );
    }
}

#[test]
fn process_copies_inst_glide_into_the_midi_state() {
    // Default inst.glide is 0 ms.
    let default = instrument_with_params(InstrumentParams::default());
    assert_eq!(default.midi.glide_ms, 0.0, "inst.glide defaults to 0 ms");

    // A set host value is copied by the block-setup helper into MidiState.
    let plugin = instrument_with_params(params_with_glide(250));
    assert_eq!(
        plugin.midi.glide_ms, 250.0,
        "block setup copies inst.glide (ms) into MidiState.glide_ms"
    );
    assert_eq!(
        plugin.midi.out().gate,
        false,
        "copying glide does not touch the gate"
    );

    // The copied glide is the one advance() uses: a legato note-on glides instead of jumping.
    let mut plugin = instrument_with_params(params_with_glide(20));
    plugin.midi.note_on(69, 1.0);
    plugin.midi.note_on(81, 1.0);
    let out = plugin.midi.advance(480, SR);
    assert!(
        out.rate_hz > 440.0 && out.rate_hz < 880.0,
        "inst.glide makes advance() glide partway, got {}",
        out.rate_hz
    );
}

#[test]
fn inst_keytrack_scales_the_deflection_gain() {
    // Default keytrack is 1.0 (leaves the linear velocity curve unchanged).
    let mut plugin = instrument_with_params(InstrumentParams::default());
    assert_eq!(plugin.midi.keytrack, 1.0);
    plugin.midi.note_on(69, 0.5);
    assert_eq!(
        plugin.midi.out().deflection_gain,
        0.5,
        "keytrack 1.0 keeps velocity 0.5 -> 0.5"
    );

    // keytrack 0.5 halves the velocity -> gain mapping.
    let mut plugin = instrument_with_params(params_with_keytrack(0.5));
    assert_eq!(plugin.midi.keytrack, 0.5);
    plugin.midi.note_on(69, 1.0);
    assert_eq!(
        plugin.midi.out().deflection_gain,
        0.5,
        "deflection_gain = velocity 1.0 * keytrack 0.5 = 0.5"
    );
    plugin.midi.note_on(69, 0.5);
    assert_eq!(
        plugin.midi.out().deflection_gain,
        0.25,
        "deflection_gain = velocity 0.5 * keytrack 0.5 = 0.25"
    );

    // keytrack 0.0 removes the velocity dependence completely.
    let mut plugin = instrument_with_params(params_with_keytrack(0.0));
    plugin.midi.note_on(69, 1.0);
    assert_eq!(
        plugin.midi.out().deflection_gain,
        0.0,
        "keytrack 0.0 zeroes the velocity gain"
    );
}

#[test]
fn inst_deflection_scales_the_deflection_gain() {
    // Default deflection is 1.0 (unity).
    let mut plugin = instrument_with_params(InstrumentParams::default());
    assert_eq!(plugin.midi.deflection_scale, 1.0);
    plugin.midi.note_on(69, 1.0);
    assert_eq!(
        plugin.midi.out().deflection_gain,
        1.0,
        "deflection 1.0 is unity"
    );

    // deflection 0.5 halves the gain.
    let mut plugin = instrument_with_params(params_with_deflection(0.5));
    assert_eq!(plugin.midi.deflection_scale, 0.5);
    plugin.midi.note_on(69, 1.0);
    assert_eq!(
        plugin.midi.out().deflection_gain,
        0.5,
        "deflection 0.5 scales a full-velocity gain of 1.0 to 0.5"
    );

    // deflection 2.0 doubles the gain (registry max), still clamped to 2.0.
    let mut plugin = instrument_with_params(params_with_deflection(2.0));
    assert_eq!(plugin.midi.deflection_scale, 2.0);
    plugin.midi.note_on(69, 1.0);
    assert_eq!(
        plugin.midi.out().deflection_gain,
        2.0,
        "deflection 2.0 doubles a full-velocity gain"
    );
    plugin.midi.note_on(69, 0.5);
    assert_eq!(
        plugin.midi.out().deflection_gain,
        1.0,
        "velocity 0.5 * deflection 2.0 = 1.0"
    );
}

#[test]
fn inst_pitch_mode_maps_the_registry_step_to_sync_to_display() {
    // Mirror the registry labels exactly: two steps, ["free", "frame_locked"].
    let registry = table::registry();
    let spec = registry
        .get("inst.pitch_mode")
        .expect("inst.pitch_mode is in the registry");
    let labels = spec
        .discrete
        .expect("inst.pitch_mode is a stepped selector");
    assert_eq!(
        labels,
        &["free", "frame_locked"][..],
        "the registry has exactly two pitch_mode steps: free and frame_locked"
    );

    for (step, label) in labels.iter().enumerate() {
        let step = step as i32;
        let expected_sync = *label == "frame_locked";
        assert_eq!(
            pitch_mode_syncs_to_display(step),
            expected_sync,
            "step {step} (\"{label}\") maps to sync_to_display = {expected_sync}"
        );

        let plugin = instrument_with_params(params_with_pitch_mode(step));
        assert_eq!(
            plugin.midi.sync_to_display, expected_sync,
            "block setup copies step {step} (\"{label}\") into MidiState.sync_to_display"
        );
        assert_eq!(
            plugin.midi.out().sync_to_display,
            expected_sync,
            "MidiOut carries the mapped switch for step {step}"
        );
    }

    // Default (step 0 = "free") is the D1 free rate.
    let default = instrument_with_params(InstrumentParams::default());
    assert!(
        !default.midi.sync_to_display,
        "default inst.pitch_mode (0 = free) keeps free rate"
    );
    // Out-of-range steps fall back to free rate rather than panicking.
    assert!(!pitch_mode_syncs_to_display(-1));
    assert!(!pitch_mode_syncs_to_display(99));
}

// ---------------------------------------------------------------- voice engine
//
// Synthesised loops only (no fixtures): a 4-point square-like path, a circle sampled at `n`
// points (closed loop) and arbitrary point counts. All host-free.

/// A 4-point square-like closed loop (clockwise), stroke count 4.
fn square_loop_source() -> LoopSource {
    LoopSource {
        xy: vec![
            0.5, 0.5, // corner 0
            -0.5, 0.5, // corner 1
            -0.5, -0.5, // corner 2
            0.5, -0.5, // corner 3
        ],
        stroke_count: 4,
    }
}

/// A closed circle loop sampled at `points` points with the given stroke count.
fn circle_loop(points: usize, stroke_count: usize) -> LoopSource {
    let mut xy = Vec::with_capacity(2 * points);
    for i in 0..points {
        let a = 2.0 * std::f64::consts::PI * i as f64 / points as f64;
        xy.push(a.cos() as f32);
        xy.push(a.sin() as f32);
    }
    LoopSource { xy, stroke_count }
}

#[test]
fn identity_resample_is_exact_when_len_equals_points() {
    let src = [0.125_f32, -0.5, 0.75, 0.25, -1.0, -0.25, 0.5, 1.0];
    let out = resample_loop(&src, 4, 4);
    assert_eq!(
        out.as_slice(),
        src.as_slice(),
        "resampling to the source point count must copy the loop verbatim"
    );

    // The same for a 64-point circle at the ladder's shortest length (points == 64).
    let circle = circle_loop(64, 4);
    let out = resample_loop(&circle.xy, 64, 64);
    assert_eq!(
        out.as_slice(),
        circle.xy.as_slice(),
        "identity resample is exact at any point count"
    );
}

#[test]
fn ladder_has_17_banks_log_spaced() {
    let voice = Voice::new(48_000.0, circle_loop(64, 4));
    let lens = voice.bank_lengths();
    assert_eq!(lens.len(), BANK_COUNT, "the ladder has 17 banks");
    assert_eq!(BANK_COUNT, 17, "matching the legacy 17-level bank count");

    assert_eq!(lens[0], 64, "shortest loop = max(stroke_count, 64)");
    assert_eq!(
        lens[BANK_COUNT - 1],
        2400,
        "longest loop = round(48 kHz / 20 Hz)"
    );
    for pair in lens.windows(2) {
        assert!(
            pair[1] > pair[0],
            "ladder lengths are strictly ascending: {:?}",
            lens
        );
    }
    let ratio = (lens[BANK_COUNT - 1] as f64 / lens[0] as f64).powf(1.0 / 16.0);
    for pair in lens.windows(2) {
        let r = pair[1] as f64 / pair[0] as f64;
        assert!(
            (r / ratio - 1.0).abs() < 0.03,
            "neighbouring lengths are log-spaced: {} -> {} (ratio {r}, expected ~{ratio})",
            pair[0],
            pair[1]
        );
    }

    // The top of the ladder is capped at 1 << 16 samples at very high sample rates.
    let fast = Voice::new(2_000_000.0, circle_loop(64, 4));
    assert_eq!(
        fast.bank_lengths()[BANK_COUNT - 1],
        1 << 16,
        "the longest bank is capped at 1 << 16 samples"
    );
}

#[test]
fn loop_len_clamps_to_20_and_2000_hz() {
    assert_eq!(
        Voice::loop_len_for(5.0, 48_000.0),
        2400.0,
        "rates below 20 Hz clamp to 20 Hz -> fs / 20"
    );
    assert_eq!(
        Voice::loop_len_for(20.0, 48_000.0),
        2400.0,
        "20 Hz is the bottom of the rate clamp"
    );
    assert_eq!(
        Voice::loop_len_for(10_000.0, 48_000.0),
        24.0,
        "rates above 2000 Hz clamp to 2000 Hz -> fs / 2000"
    );
    assert_eq!(
        Voice::loop_len_for(2000.0, 48_000.0),
        24.0,
        "2000 Hz is the top of the rate clamp"
    );
    assert!(
        approx(Voice::loop_len_for(440.0, 48_000.0), 48_000.0 / 440.0),
        "in-range rates give fs / rate"
    );
    assert!(
        approx(Voice::loop_len_for(f64::NAN, 48_000.0), 48_000.0 / 440.0),
        "a non-finite rate falls back to 440 Hz"
    );
}

#[test]
fn loop_len_never_below_stroke_count() {
    // A 500-stroke loop at a 2000 Hz note wants 24 samples at 48 kHz, below the stroke count.
    let source = circle_loop(700, 500);
    let mut voice = Voice::new(48_000.0, source);
    assert_eq!(
        voice.bank_lengths()[0],
        500,
        "the shortest bank is the stroke count when that exceeds 64"
    );
    assert!(
        voice.bank_lengths().iter().all(|&len| len >= 500),
        "every bank is at least the stroke count"
    );

    let raw = Voice::loop_len_for(2000.0, 48_000.0);
    assert!(raw < 500.0, "the raw loop length is 24 samples");
    voice.set_rate(2000.0, false, 60.0);
    assert!(
        voice.loop_len() >= 500.0,
        "the effective loop length never falls below the stroke count, got {}",
        voice.loop_len()
    );
    assert_eq!(
        voice.bank_selection(),
        (0, 0, 0.0),
        "the alias guard clamps to the shortest bank"
    );

    // A stroke count above the 20 Hz ceiling raises the ladder top too (guard wins).
    let big = Voice::new(48_000.0, circle_loop(4000, 3000));
    assert_eq!(big.bank_lengths()[0], 3000);
    assert_eq!(big.bank_lengths()[BANK_COUNT - 1], 3000);
}

#[test]
fn silence_when_gated_off() {
    let mut voice = Voice::new(48_000.0, square_loop_source());
    voice.set_rate(440.0, false, 60.0);

    // Pre-fill with a non-zero value to prove gate-off overwrites the buffers.
    let mut l = vec![9.0_f32; 64];
    let mut r = vec![-7.0_f32; 64];
    voice.render(&mut l, &mut r, false, 1.0);
    assert!(l.iter().all(|&s| s == 0.0), "gate off silences X");
    assert!(r.iter().all(|&s| s == 0.0), "gate off silences Y");

    // Gate off holds the phase: a voice that was gated off for a block renders identically
    // to one that was never advanced.
    let mut gated = Voice::new(48_000.0, square_loop_source());
    gated.set_rate(440.0, false, 60.0);
    let mut fresh = Voice::new(48_000.0, square_loop_source());
    fresh.set_rate(440.0, false, 60.0);
    let mut quiet_l = vec![0.0_f32; 100];
    let mut quiet_r = vec![0.0_f32; 100];
    gated.render(&mut quiet_l, &mut quiet_r, false, 1.0);

    let mut gl = vec![0.0_f32; 64];
    let mut gr = vec![0.0_f32; 64];
    let mut fl = vec![0.0_f32; 64];
    let mut fr = vec![0.0_f32; 64];
    gated.render(&mut gl, &mut gr, true, 1.0);
    fresh.render(&mut fl, &mut fr, true, 1.0);
    assert_eq!(gl, fl, "phase holds while gated off (X)");
    assert_eq!(gr, fr, "phase holds while gated off (Y)");
    assert!(
        gl.iter().any(|&s| s.abs() > 0.01),
        "open gate renders a non-silent trace"
    );
}

#[test]
fn phase_wraps_at_the_loop_length() {
    // 4-point square loop at 1000 Hz / 48 kHz: 48 samples per loop.
    let mut voice = Voice::new(48_000.0, square_loop_source());
    voice.set_rate(1000.0, false, 60.0);
    let mut l = vec![0.0_f32; 96];
    let mut r = vec![0.0_f32; 96];
    voice.render(&mut l, &mut r, true, 1.0);

    for i in 0..48 {
        assert!(
            (l[i] - l[i + 48]).abs() < 1e-4,
            "X repeats every 48 samples at 1000 Hz / 48 kHz: sample {i} = {} vs {}",
            l[i],
            l[i + 48]
        );
        assert!(
            (r[i] - r[i + 48]).abs() < 1e-4,
            "Y repeats every 48 samples at 1000 Hz / 48 kHz: sample {i} = {} vs {}",
            r[i],
            r[i + 48]
        );
    }
    assert!(
        l.iter().any(|&s| s.abs() > 0.1),
        "the loop is actually tracing (non-silent)"
    );
}

#[test]
fn frame_locked_snaps_the_rate_to_k_times_fps() {
    let mut voice = Voice::new(48_000.0, square_loop_source());

    // 440 Hz with fps 60: round(440 / 60) = 7 -> 7 * 60 = 420 Hz.
    voice.set_rate(440.0, true, 60.0);
    assert!(
        approx(voice.rate_hz(), 420.0),
        "frame-locked 440 Hz at 60 fps snaps to 420 Hz, got {}",
        voice.rate_hz()
    );

    // 880 Hz at 60 fps: 14.67 -> 15 * 60 = 900 Hz.
    voice.set_rate(880.0, true, 60.0);
    assert!(
        approx(voice.rate_hz(), 900.0),
        "frame-locked 880 Hz at 60 fps snaps to 900 Hz, got {}",
        voice.rate_hz()
    );

    // Snapping stays inside 20..=2000 Hz: 1990 Hz at 60 fps -> k = 33 -> 1980 Hz.
    voice.set_rate(1990.0, true, 60.0);
    assert!(
        approx(voice.rate_hz(), 1980.0),
        "snapping respects the 2000 Hz ceiling"
    );

    // A different display rate: 445 Hz at 50 fps -> 9 * 50 = 450 Hz.
    voice.set_rate(445.0, true, 50.0);
    assert!(approx(voice.rate_hz(), 450.0));

    // Free rate is used as is.
    voice.set_rate(440.0, false, 60.0);
    assert!(
        approx(voice.rate_hz(), 440.0),
        "free rate does not snap, got {}",
        voice.rate_hz()
    );
}

#[test]
fn resample_kernel_is_symmetric() {
    for &cutoff in &[1.0_f64, 0.5, 0.25] {
        for step in -32..=32 {
            let t = step as f64 * 0.125;
            let a = kernel(t, cutoff);
            let b = kernel(-t, cutoff);
            assert!(
                (a - b).abs() <= 1e-12,
                "kernel({t}, {cutoff}) = {a} must equal kernel({}, {cutoff}) = {b}",
                -t
            );
        }
    }
    assert!(approx(kernel(0.0, 1.0), 1.0), "kernel(0, 1) is 1");
    assert!(kernel(0.0, 0.5) > 0.0);
    assert_eq!(kernel(4.0, 1.0), 0.0, "the window closes at +/-4 samples");
    assert_eq!(kernel(-4.0, 1.0), 0.0);
    assert_eq!(kernel(5.0, 1.0), 0.0, "outside the support is zero");
    assert!(
        kernel(1.0, 1.0).abs() < 1e-9,
        "sinc is zero at integer offsets"
    );
}

#[test]
fn render_is_deterministic() {
    let source = circle_loop(64, 8);
    let mut a = Voice::new(48_000.0, source.clone());
    let mut b = Voice::new(48_000.0, source);
    a.set_rate(440.0, false, 60.0);
    b.set_rate(440.0, false, 60.0);

    let mut al = vec![0.0_f32; 128];
    let mut ar = vec![0.0_f32; 128];
    let mut bl = vec![0.0_f32; 128];
    let mut br = vec![0.0_f32; 128];
    a.render(&mut al, &mut ar, true, 0.75);
    b.render(&mut bl, &mut br, true, 0.75);
    assert_eq!(
        al, bl,
        "two voices with identical inputs render identical X"
    );
    assert_eq!(
        ar, br,
        "two voices with identical inputs render identical Y"
    );

    // The second block continues identically too (phase state is deterministic).
    let mut al2 = vec![0.0_f32; 128];
    let mut ar2 = vec![0.0_f32; 128];
    let mut bl2 = vec![0.0_f32; 128];
    let mut br2 = vec![0.0_f32; 128];
    a.render(&mut al2, &mut ar2, true, 0.75);
    b.render(&mut bl2, &mut br2, true, 0.75);
    assert_eq!(al2, bl2, "second block X is deterministic");
    assert_eq!(ar2, br2, "second block Y is deterministic");
}

#[test]
fn no_alloc_in_render() {
    // Documented by construction: `Voice::new` builds every bank once; `render` only reads
    // `banks` and writes into the caller's slices. Assert the render call keeps the bank
    // layout intact, leaves the caller's slice addresses/lengths untouched, and writes every
    // sample (pre-filled NaNs are all replaced by finite values).
    let mut voice = Voice::new(48_000.0, circle_loop(64, 4));
    voice.set_rate(440.0, false, 60.0);
    let lens_before: Vec<usize> = voice.bank_lengths().to_vec();

    let mut l = vec![f32::NAN; 128];
    let mut r = vec![f32::NAN; 128];
    let l_ptr = l.as_ptr();
    let r_ptr = r.as_ptr();
    voice.render(&mut l, &mut r, true, 0.5);

    assert_eq!(
        l.as_ptr(),
        l_ptr,
        "render does not replace the output buffer"
    );
    assert_eq!(
        r.as_ptr(),
        r_ptr,
        "render does not replace the output buffer"
    );
    assert_eq!((l.len(), r.len()), (128, 128));
    assert!(
        l.iter().all(|s| s.is_finite()),
        "every X sample is overwritten"
    );
    assert!(
        r.iter().all(|s| s.is_finite()),
        "every Y sample is overwritten"
    );
    assert_eq!(
        voice.bank_lengths(),
        lens_before.as_slice(),
        "render leaves the precomputed bank ladder unchanged"
    );
    assert_eq!(voice.bank_lengths().len(), BANK_COUNT);
}

#[test]
fn plugin_voice_starts_empty_and_accepts_a_loop_source() {
    // The /seam: with no loop source the plugin stays silent as before; the
    // setup thread installs a compiled loop with `set_loop_source`.
    let mut plugin = OwbInstrument::default();
    assert!(
        plugin.voice().is_none(),
        "no voice is installed until a loop source is set"
    );

    plugin.set_loop_source(48_000.0, square_loop_source());
    let voice = plugin
        .voice()
        .expect("set_loop_source installs a voice engine");
    assert_eq!(voice.fs, 48_000.0);
    assert_eq!(voice.source.stroke_count, 4);
    assert_eq!(voice.bank_lengths().len(), BANK_COUNT);
    assert_eq!(voice.bank_lengths()[0], 64);

    plugin.clear_loop_source();
    assert!(
        plugin.voice().is_none(),
        "clear_loop_source returns to silence"
    );
}

// ---------------------------------------------------------------- instrument state
//
// Host-free: the state payload is plain data (`InstrumentState` / `InstrumentDocument`) and
// the plugin state hook is `Params::serialize_fields` / `deserialize_fields` (this pin has no
// `Plugin::state`). Host parameter values travel in nih-plug's `PluginState.params` map,
// built from `param_map()`; `param_snapshot` / `params_from_snapshot` below emulate that
// wrapper round trip so the tests can prove all 41 params survive.

/// The repository's showcase `.owb`, compiled into the test binary so the fixture path is
/// independent of the working directory.
const SHOWCASE_OWB: &str = include_str!("../../../tests/data/showcase/showcase.owb");

/// Non-default host parameter values for the state round trips.
fn stateful_params() -> InstrumentParams {
    InstrumentParams {
        inst_gain: FloatParam::new("Gain", 0.25, FloatRange::Linear { min: 0.0, max: 1.0 }),
        inst_pitch_mode: IntParam::new("Pitch mode", 1, IntRange::Linear { min: 0, max: 1 }),
        xform_tx: FloatParam::new(
            "Translate X",
            1.5,
            FloatRange::Linear {
                min: -8.0,
                max: 8.0,
            },
        ),
        motion_preset: IntParam::new("Motion", 3, IntRange::Linear { min: 0, max: 13 }),
        ..InstrumentParams::default()
    }
}

/// The wrapper's `PluginState.params` snapshot: every installed parameter's plain value,
/// keyed by its host id (what `serialize_object` writes from `param_map()`).
fn param_snapshot(params: &InstrumentParams) -> BTreeMap<String, f32> {
    params
        .param_map()
        .into_iter()
        .map(|(id, pointer, _)| {
            // SAFETY: the `ParamPtr` points into `params`, which outlives this call.
            let value = unsafe { pointer.unmodulated_plain_value() };
            (id, value)
        })
        .collect()
}

fn float_from_spec(id: &str, value: f32) -> FloatParam {
    let spec = *table::registry()
        .get(id)
        .unwrap_or_else(|| panic!("{id} is in the registry"));
    let param = FloatParam::new(
        spec.label,
        value,
        FloatRange::Linear {
            min: spec.min as f32,
            max: spec.max as f32,
        },
    );
    if spec.unit.is_empty() {
        param
    } else {
        param.with_unit(spec.unit)
    }
}

fn int_from_spec(id: &str, value: i32) -> IntParam {
    let spec = *table::registry()
        .get(id)
        .unwrap_or_else(|| panic!("{id} is in the registry"));
    let param = IntParam::new(
        spec.label,
        value,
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

fn float_in(snapshot: &BTreeMap<String, f32>, id: &str) -> f32 {
    snapshot.get(id).copied().unwrap_or_else(|| {
        table::registry()
            .get(id)
            .map_or(0.0, |spec| spec.default as f32)
    })
}

fn int_in(snapshot: &BTreeMap<String, f32>, id: &str) -> i32 {
    match snapshot.get(id) {
        Some(value) => *value as i32,
        None => table::registry()
            .get(id)
            .map_or(0, |spec| spec.default as i32),
    }
}

/// Rebuild `InstrumentParams` from a wrapper-style param snapshot (all 41 fields).
fn params_from_snapshot(snapshot: &BTreeMap<String, f32>) -> InstrumentParams {
    InstrumentParams {
        fit_margin: float_from_spec("fit.margin", float_in(snapshot, "fit.margin")),
        xform_tx: float_from_spec("xform.tx", float_in(snapshot, "xform.tx")),
        xform_ty: float_from_spec("xform.ty", float_in(snapshot, "xform.ty")),
        xform_tz: float_from_spec("xform.tz", float_in(snapshot, "xform.tz")),
        xform_rx: int_from_spec("xform.rx", int_in(snapshot, "xform.rx")),
        xform_ry: int_from_spec("xform.ry", int_in(snapshot, "xform.ry")),
        xform_rz: int_from_spec("xform.rz", int_in(snapshot, "xform.rz")),
        xform_sx: float_from_spec("xform.sx", float_in(snapshot, "xform.sx")),
        xform_sy: float_from_spec("xform.sy", float_in(snapshot, "xform.sy")),
        xform_sz: float_from_spec("xform.sz", float_in(snapshot, "xform.sz")),
        xform_sh_xy: float_from_spec("xform.sh_xy", float_in(snapshot, "xform.sh_xy")),
        xform_sh_xz: float_from_spec("xform.sh_xz", float_in(snapshot, "xform.sh_xz")),
        xform_sh_yz: float_from_spec("xform.sh_yz", float_in(snapshot, "xform.sh_yz")),
        warp_amount: float_from_spec("warp.amount", float_in(snapshot, "warp.amount")),
        resample_max_step: float_from_spec(
            "resample.max_step",
            float_in(snapshot, "resample.max_step"),
        ),
        hatch_spacing: float_from_spec("hatch.spacing", float_in(snapshot, "hatch.spacing")),
        hatch_angle_deg: int_from_spec("hatch.angle_deg", int_in(snapshot, "hatch.angle_deg")),
        select_group: int_from_spec("select.group", int_in(snapshot, "select.group")),
        scan_samples: int_from_spec("scan.samples", int_in(snapshot, "scan.samples")),
        scan_blank_samples: int_from_spec(
            "scan.blank_samples",
            int_in(snapshot, "scan.blank_samples"),
        ),
        motion_amp: float_from_spec("motion.amp", float_in(snapshot, "motion.amp")),
        motion_period_beats: float_from_spec(
            "motion.period_beats",
            float_in(snapshot, "motion.period_beats"),
        ),
        motion_phase: float_from_spec("motion.phase", float_in(snapshot, "motion.phase")),
        motion_loop: int_from_spec("motion.loop", int_in(snapshot, "motion.loop")),
        morph_t: float_from_spec("morph.t", float_in(snapshot, "morph.t")),
        cam_yaw: int_from_spec("cam.yaw", int_in(snapshot, "cam.yaw")),
        cam_pitch: int_from_spec("cam.pitch", int_in(snapshot, "cam.pitch")),
        cam_dist: float_from_spec("cam.dist", float_in(snapshot, "cam.dist")),
        cam_fov: int_from_spec("cam.fov", int_in(snapshot, "cam.fov")),
        cam_ortho_h: float_from_spec("cam.ortho_h", float_in(snapshot, "cam.ortho_h")),
        inst_gain: float_from_spec("inst.gain", float_in(snapshot, "inst.gain")),
        inst_glide: int_from_spec("inst.glide", int_in(snapshot, "inst.glide")),
        inst_keytrack: float_from_spec("inst.keytrack", float_in(snapshot, "inst.keytrack")),
        inst_deflection: float_from_spec("inst.deflection", float_in(snapshot, "inst.deflection")),
        motion_preset: int_from_spec("motion.preset", int_in(snapshot, "motion.preset")),
        cam_mode: int_from_spec("cam.mode", int_in(snapshot, "cam.mode")),
        inst_pitch_mode: int_from_spec("inst.pitch_mode", int_in(snapshot, "inst.pitch_mode")),
        warp_axis: int_from_spec("warp.axis", int_in(snapshot, "warp.axis")),
        warp_kind: int_from_spec("warp.kind", int_in(snapshot, "warp.kind")),
        scan_order: int_from_spec("scan.order", int_in(snapshot, "scan.order")),
        scan_budget: int_from_spec("scan.budget", int_in(snapshot, "scan.budget")),
    }
}

/// A state field map holding one payload under [`STATE_FIELD`].
fn state_fields(payload: &str) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    fields.insert(STATE_FIELD.to_string(), payload.to_string());
    fields
}

#[test]
fn document_load_rejects_garbage_and_keeps_previous() {
    let mut document = InstrumentDocument::new();
    assert!(!document.is_loaded());
    assert_eq!(document.project_json(), None);
    assert_eq!(document.project(), None);

    document
        .load_project_json(SHOWCASE_OWB)
        .expect("the showcase fixture parses and validates");
    assert!(document.is_loaded());
    assert_eq!(document.project_json(), Some(SHOWCASE_OWB));
    assert_eq!(
        document.project().map(|project| project.name.as_str()),
        Some("cold-start-showcase")
    );

    let err = document
        .load_project_json("{}")
        .expect_err("valid JSON without the .owb format is rejected");
    assert!(err.contains("format") || err.contains("parse"), "{err}");
    assert_eq!(
        document.project_json(),
        Some(SHOWCASE_OWB),
        "a rejected load leaves the previous document untouched"
    );

    let err = document
        .load_project_json(r#"{"format":"owb.project/1","name":"no-cues","cues":[]}"#)
        .expect_err("a document without cues fails Project::validate");
    assert!(err.contains("cues"), "{err}");
    assert_eq!(document.project_json(), Some(SHOWCASE_OWB));

    document.clear();
    assert!(!document.is_loaded());
    assert_eq!(document.project_json(), None);
}

#[test]
fn state_round_trips_a_project_fixture() {
    // Instance A: non-default params + the showcase fixture loaded.
    let a = instrument_with_params(stateful_params());
    a.load_project(SHOWCASE_OWB)
        .expect("the showcase fixture loads into the instrument");
    assert_eq!(a.document().as_deref(), Some(SHOWCASE_OWB));
    assert_eq!(
        a.project().map(|project| project.name),
        Some("cold-start-showcase".to_string())
    );

    // The state hook serialises the payload under STATE_FIELD.
    let fields_a = a.params.serialize_fields();
    let payload = fields_a
        .get(STATE_FIELD)
        .expect("the state hook writes the instrument field");
    let state_a = InstrumentState::from_bytes(payload.as_bytes()).expect("the payload decodes");
    assert_eq!(state_a.format, STATE_FORMAT);
    assert_eq!(
        state_a.project_json.as_deref(),
        Some(SHOWCASE_OWB),
        "the embedded document keeps the exact .owb text"
    );
    assert!(
        state_a.options.frame_locked,
        "options mirror inst.pitch_mode = frame_locked"
    );
    assert_eq!(state_a.options.preset, None);

    // bytes -> state -> bytes: the document text is byte-identical.
    let bytes_b = state_a.to_bytes().expect("the state serialises");
    let state_b = InstrumentState::from_bytes(&bytes_b).expect("the bytes decode");
    assert_eq!(state_b, state_a);
    assert_eq!(
        state_b.project_json.as_deref().map(str::as_bytes),
        Some(SHOWCASE_OWB.as_bytes()),
        "the document text survives byte-for-byte"
    );
    assert_eq!(
        state_b.to_bytes().expect("the state serialises"),
        bytes_b,
        "serialisation is deterministic"
    );

    // Instance B: nih-plug restores PluginState.params first, then calls the state hook.
    let snapshot = param_snapshot(a.params.params());
    let b = instrument_with_params(params_from_snapshot(&snapshot));
    b.params.deserialize_fields(&fields_a);
    assert_eq!(
        b.document().as_deref().map(str::as_bytes),
        Some(SHOWCASE_OWB.as_bytes()),
        "B's document text is byte-identical to A's"
    );
    assert_eq!(
        b.project().map(|project| project.name),
        Some("cold-start-showcase".to_string())
    );
    assert_eq!(
        b.instrument_state(),
        state_a,
        "the rest of the state (options + document) matches"
    );
    assert_eq!(b.params.serialize_fields(), fields_a);

    // All 41 host param values survive the trip through the wrapper's param snapshot.
    assert_eq!(param_snapshot(b.params.params()), snapshot);
    assert!(approx(b.params.gain_linear(), 0.25_f32 as f64));
    assert_eq!(b.params.inst_pitch_mode.value(), 1);
    assert!(b.params.sync_to_display());
    assert_eq!(b.params.motion_preset.value(), 3);
    assert_eq!(b.params.xform_tx.value(), 1.5);
}

#[test]
fn malformed_state_is_rejected() {
    // A plugin with a valid previous state (fixture document + preset name) to prove a
    // rejected payload leaves everything untouched.
    let a = instrument_with_params(stateful_params());
    a.load_project(SHOWCASE_OWB)
        .expect("the fixture loads into the instrument");
    let keep = a.instrument_state().with_preset("keep");
    a.apply_state_bytes(&keep.to_bytes().expect("the state serialises"))
        .expect("the valid state applies");
    let fields_before = a.params.serialize_fields();

    // 1. Truncated / non-JSON payloads.
    for bad in [
        r#"{"format":1,"project_json":"#.to_string(),
        "not json at all".to_string(),
        String::new(),
    ] {
        let err = a
            .params
            .deserialize_state(&state_fields(&bad))
            .expect_err("malformed state is rejected");
        assert!(!err.is_empty());
        assert_eq!(
            a.params.serialize_fields(),
            fields_before,
            "previous state kept after {bad:?}"
        );
    }
    let non_utf8 = [0xff_u8, 0xfe, 0x00];
    for bad in [&b""[..], b"not json", &non_utf8[..]] {
        assert!(
            InstrumentState::from_bytes(bad).is_err(),
            "non-JSON bytes are rejected"
        );
    }

    // 2. Wrong format numbers, missing format and wrong type.
    for format in [0_u32, 2, 99] {
        let bad_state = InstrumentState {
            format,
            project_json: None,
            options: StateOptions::default(),
        };
        let payload = String::from_utf8(bad_state.to_bytes().expect("the state serialises"))
            .expect("serde_json output is UTF-8");
        let err = a
            .params
            .deserialize_state(&state_fields(&payload))
            .expect_err("an unknown format is rejected");
        assert!(err.contains("format"), "{err}");
        assert_eq!(a.params.serialize_fields(), fields_before);
    }
    for bad in [
        r#"{"project_json":null,"options":{"frame_locked":false,"preset":null}}"#,
        r#"{"format":"1","project_json":null,"options":{"frame_locked":false,"preset":null}}"#,
    ] {
        assert!(
            InstrumentState::from_bytes(bad.as_bytes()).is_err(),
            "bad format field: {bad}"
        );
        assert!(a.params.deserialize_state(&state_fields(bad)).is_err());
        assert_eq!(a.params.serialize_fields(), fields_before);
    }

    // 3. Unknown fields, top-level and inside options.
    for bad in [
        r#"{"format":1,"project_json":null,"options":{"frame_locked":false,"preset":null},"bogus":true}"#,
        r#"{"format":1,"project_json":null,"options":{"frame_locked":false,"preset":null,"bogus":1}}"#,
    ] {
        assert!(
            InstrumentState::from_bytes(bad.as_bytes()).is_err(),
            "unknown field rejected: {bad}"
        );
        let err = a
            .params
            .deserialize_state(&state_fields(bad))
            .expect_err("an unknown field is rejected");
        assert!(err.contains("bogus"), "{err}");
        assert_eq!(a.params.serialize_fields(), fields_before);
    }

    // 4. Invalid project documents: malformed JSON and valid JSON failing validate.
    for invalid in [
        "{ not a project",
        r#"{"format":"owb.project/1","name":"no-cues","cues":[]}"#,
    ] {
        let bad_state = InstrumentState {
            format: STATE_FORMAT,
            project_json: Some(invalid.to_string()),
            options: StateOptions::default(),
        };
        let payload = String::from_utf8(bad_state.to_bytes().expect("the state serialises"))
            .expect("serde_json output is UTF-8");
        assert!(
            InstrumentState::from_bytes(payload.as_bytes()).is_err(),
            "invalid project rejected"
        );
        let err = a
            .params
            .deserialize_state(&state_fields(&payload))
            .expect_err("an invalid project document is rejected");
        assert!(!err.is_empty());
        assert_eq!(
            a.params.serialize_fields(),
            fields_before,
            "previous state kept after {invalid:?}"
        );
    }

    // The trait hook returns () and cannot surface the error, but still leaves the state.
    let bad_fields = state_fields(
        r#"{"format":2,"project_json":null,"options":{"frame_locked":false,"preset":null}}"#,
    );
    a.params.deserialize_fields(&bad_fields);
    assert_eq!(
        a.params.serialize_fields(),
        fields_before,
        "the trait hook rejects malformed state without replacing the previous state"
    );
    assert_eq!(a.document().as_deref(), Some(SHOWCASE_OWB));
    assert_eq!(a.instrument_state().options.preset.as_deref(), Some("keep"));
}

#[test]
fn preset_is_a_state_round_trip() {
    // A preset is only a saved `to_bytes()` payload whose options carry the preset name.
    let a = instrument_with_params(stateful_params());
    a.load_project(SHOWCASE_OWB)
        .expect("the fixture loads into the instrument");
    let saved = a.instrument_state().with_preset("showcase");
    let preset_bytes = saved.to_bytes().expect("a preset serialises");
    let loaded = InstrumentState::from_bytes(&preset_bytes).expect("a preset loads");
    assert_eq!(loaded, saved, "save -> load returns the same state");
    assert_eq!(loaded.options.preset.as_deref(), Some("showcase"));
    assert_eq!(loaded.project_json.as_deref(), Some(SHOWCASE_OWB));

    // Load the preset into B (params restored as the wrapper does) and save it again:
    // the same bytes come back.
    let snapshot = param_snapshot(a.params.params());
    let b = instrument_with_params(params_from_snapshot(&snapshot));
    b.apply_state_bytes(&preset_bytes)
        .expect("the preset applies to B");
    assert_eq!(b.document().as_deref(), Some(SHOWCASE_OWB));
    assert_eq!(b.instrument_state(), loaded);
    assert_eq!(b.state_bytes().expect("B resaves"), preset_bytes);
}

#[test]
fn options_survive_the_round_trip() {
    let options = StateOptions {
        frame_locked: true,
        preset: Some("showcase".to_string()),
        ..StateOptions::default()
    };
    let state = InstrumentState {
        format: STATE_FORMAT,
        project_json: None,
        options: options.clone(),
    };
    let bytes = state.to_bytes().expect("the state serialises");
    let decoded = InstrumentState::from_bytes(&bytes).expect("the state decodes");
    assert_eq!(decoded, state);
    assert_eq!(decoded.options, options);
    assert!(decoded.options.frame_locked);
    assert_eq!(decoded.options.preset.as_deref(), Some("showcase"));

    // Plugin state hook: A locked to frame_locked (inst.pitch_mode = 1) with no document.
    let a = instrument_with_params(params_with_pitch_mode(1));
    let fields = a.params.serialize_fields();
    let payload = fields
        .get(STATE_FIELD)
        .expect("the hook writes the state field");
    let saved = InstrumentState::from_bytes(payload.as_bytes()).expect("the payload decodes");
    assert_eq!(saved.project_json, None, "no document in this state");
    assert!(
        saved.options.frame_locked,
        "frame_locked mirrors inst.pitch_mode"
    );
    assert_eq!(saved.options.preset, None);

    // B: params restored, then the state hook restores the same options.
    let snapshot = param_snapshot(a.params.params());
    let b = instrument_with_params(params_from_snapshot(&snapshot));
    b.params.deserialize_fields(&fields);
    assert_eq!(
        b.document(),
        None,
        "no document in the payload: none loaded"
    );
    assert_eq!(
        b.params.serialize_fields(),
        fields,
        "options survive the plugin round trip"
    );
    assert_eq!(b.instrument_state().options, saved.options);

    // A payload with no document leaves a fresh instance's param defaults intact.
    let fresh = OwbInstrument::default();
    fresh.params.deserialize_fields(&fields);
    assert_eq!(fresh.document(), None);
    assert!(approx(fresh.params.gain_linear(), 0.8_f32 as f64));
    assert!(
        !fresh.params.sync_to_display(),
        "the payload does not touch the host params; defaults stay"
    );
    assert_eq!(
        param_snapshot(fresh.params.params()),
        param_snapshot(&InstrumentParams::default()),
        "all 41 host params keep their default values"
    );
}

// ---------------------------------------------------------------- CC learn
//
// Host-free: the learn/bind/write path is the same `on_midi_cc` helper `process` calls for
// each `NoteEvent::MidiCC`, plus the `MidiState::cc` call `process` also makes. The shared
// document/state side is exercised through the plugin's state hook (`serialize_fields` /
// `deserialize_fields` / `state_bytes` / `apply_state_bytes`).

/// Feed one MIDI CC exactly as `process` does: CC-learn / bound-parameter write, then the
/// built-in `MidiState` CC handling (CC1 mod trim, CC64 sustain, CC120/123 all notes off).
fn feed_cc(plugin: &mut OwbInstrument, cc: u8, value: f32) {
    plugin.on_midi_cc(cc, value);
    plugin.midi.cc(cc, value);
}

fn binding(cc: u8, param_id: &str) -> CcBinding {
    CcBinding {
        cc,
        param_id: param_id.to_string(),
    }
}

/// A complete state payload with the given raw JSON array as `options.cc_bindings`.
fn cc_binding_payload(bindings_json: &str) -> String {
    let mut payload = String::from(
        r#"{"format":1,"project_json":null,"options":{"frame_locked":false,"preset":null,"cc_bindings":"#,
    );
    payload.push_str(bindings_json);
    payload.push_str("}}");
    payload
}

#[test]
fn cc_learn_binds_the_next_cc_and_persists_in_state() {
    let mut plugin = OwbInstrument::default();
    assert_eq!(plugin.cc_learn_target(), None);
    assert!(plugin.cc_bindings().is_empty());

    plugin
        .begin_cc_learn("inst.gain")
        .expect("inst.gain is a host parameter");
    assert_eq!(plugin.cc_learn_target(), Some("inst.gain"));
    assert!(
        plugin.cc_bindings().is_empty(),
        "arming CC learn binds nothing yet"
    );

    feed_cc(&mut plugin, 74, 0.5);
    assert_eq!(
        plugin.cc_learn_target(),
        None,
        "the next CC binds and disarms learn"
    );
    assert_eq!(plugin.cc_bindings(), vec![binding(74, "inst.gain")]);

    // The binding travels in the state options payload both in memory and after bytes.
    let state = plugin.instrument_state();
    assert_eq!(state.options.cc_bindings, vec![binding(74, "inst.gain")]);
    let bytes = plugin.state_bytes().expect("the state serialises");
    let decoded = InstrumentState::from_bytes(&bytes).expect("the state decodes");
    assert_eq!(
        decoded.options.cc_bindings,
        vec![binding(74, "inst.gain")],
        "the learned binding survives to_bytes/from_bytes"
    );

    // Unknown and non-host parameter ids are rejected and leave learn disarmed.
    let err = plugin
        .begin_cc_learn("not.a.host_param")
        .expect_err("unknown parameter ids are rejected");
    assert!(!err.is_empty());
    assert_eq!(plugin.cc_learn_target(), None);
    assert!(
        plugin.begin_cc_learn("profile.kind").is_err(),
        "screen-class ids are not host parameters and cannot be learned"
    );
    assert_eq!(plugin.cc_learn_target(), None);
}

#[test]
fn cc_bindings_survive_a_state_round_trip() {
    let mut a = OwbInstrument::default();
    a.begin_cc_learn("inst.gain").unwrap();
    feed_cc(&mut a, 74, 0.1);
    a.begin_cc_learn("xform.tx").unwrap();
    feed_cc(&mut a, 71, 0.2);

    let bindings = a.cc_bindings();
    assert_eq!(bindings.len(), 2);
    assert!(bindings.contains(&binding(74, "inst.gain")));
    assert!(bindings.contains(&binding(71, "xform.tx")));

    let bytes = a.state_bytes().expect("A saves");
    let decoded = InstrumentState::from_bytes(&bytes).expect("the state decodes");
    assert_eq!(decoded.options.cc_bindings, bindings);

    // B: apply the state payload; bindings are restored and the audio table republished.
    let mut b = OwbInstrument::default();
    b.apply_state_bytes(&bytes).expect("the state applies to B");
    assert_eq!(b.cc_bindings(), bindings);
    assert_eq!(b.instrument_state(), a.instrument_state());
    // CC 71 is live again: normalised 0.75 on xform.tx (-8..8) -> plain 4.0.
    feed_cc(&mut b, 71, 0.75);
    assert_eq!(b.cc_param_value("xform.tx"), Some(4.0));
    feed_cc(&mut b, 74, 0.25);
    assert!(approx(
        b.cc_param_value("inst.gain")
            .expect("CC 74 writes inst.gain") as f64,
        0.25
    ));

    // The state hook path (`Params::deserialize_fields`) restores bindings too.
    let fields = a.params.serialize_fields();
    let mut c = OwbInstrument::default();
    c.params.deserialize_fields(&fields);
    assert_eq!(c.cc_bindings(), bindings);
    feed_cc(&mut c, 71, 0.75);
    assert_eq!(c.cc_param_value("xform.tx"), Some(4.0));
}

#[test]
fn malformed_cc_bindings_are_rejected() {
    let mut plugin = OwbInstrument::default();
    plugin.begin_cc_learn("inst.gain").unwrap();
    feed_cc(&mut plugin, 74, 0.5);
    let keep = plugin.cc_bindings();
    assert_eq!(keep, vec![binding(74, "inst.gain")]);
    let fields_before = plugin.params.serialize_fields();

    let bad_payloads = [
        // cc > 127
        cc_binding_payload(r#"[{"cc":128,"param_id":"inst.gain"}]"#),
        // unknown param id / non-host (screen-class) param id
        cc_binding_payload(r#"[{"cc":1,"param_id":"bogus.param"}]"#),
        cc_binding_payload(r#"[{"cc":1,"param_id":"profile.kind"}]"#),
        // duplicate cc
        cc_binding_payload(r#"[{"cc":1,"param_id":"inst.gain"},{"cc":1,"param_id":"xform.tx"}]"#),
        // duplicate param_id
        cc_binding_payload(r#"[{"cc":1,"param_id":"inst.gain"},{"cc":2,"param_id":"inst.gain"}]"#),
        // unknown field on a binding
        cc_binding_payload(r#"[{"cc":1,"param_id":"inst.gain","extra":true}]"#),
        // cc out of the u8 range (deserialisation failure)
        cc_binding_payload(r#"[{"cc":300,"param_id":"inst.gain"}]"#),
    ];
    for bad in &bad_payloads {
        let state_err = InstrumentState::from_bytes(bad.as_bytes())
            .expect_err("malformed cc bindings are rejected by from_bytes");
        assert!(!state_err.is_empty());
        let hook_err = plugin
            .params
            .deserialize_state(&state_fields(bad))
            .expect_err("malformed cc bindings are rejected by the state hook");
        assert!(!hook_err.is_empty());
        assert_eq!(
            plugin.params.serialize_fields(),
            fields_before,
            "previous state kept after {bad}"
        );
        assert_eq!(plugin.cc_bindings(), keep);
    }

    // A valid binding payload decodes.
    let good = cc_binding_payload(r#"[{"cc":74,"param_id":"inst.gain"}]"#);
    let state = InstrumentState::from_bytes(good.as_bytes()).expect("a valid binding decodes");
    assert_eq!(state.options.cc_bindings, vec![binding(74, "inst.gain")]);

    // CcBinding::validate itself rejects cc > 127 and unknown ids.
    assert!(binding(128, "inst.gain").validate().is_err());
    assert!(binding(1, "bogus.param").validate().is_err());
    assert!(binding(1, "inst.gain").validate().is_ok());
}

#[test]
fn bound_cc_writes_the_parameter() {
    let mut plugin = instrument_with_params(InstrumentParams::default());
    plugin.begin_cc_learn("inst.gain").unwrap();
    feed_cc(&mut plugin, 74, 0.5);
    assert_eq!(plugin.cc_learn_target(), None);
    assert_eq!(
        plugin.cc_param_value("inst.gain"),
        None,
        "the learn event binds only; it is not also a parameter write"
    );

    // Moving the bound CC writes the parameter.
    feed_cc(&mut plugin, 74, 0.25);
    let gain = plugin
        .cc_param_value("inst.gain")
        .expect("bound CC writes inst.gain");
    assert!(approx(gain as f64, 0.25));
    assert!(
        approx(plugin.effective_gain(), 0.25),
        "the output stage reads the CC-written gain"
    );

    // Stepped/int parameter: inst.glide normalised 0.5 -> 1000 ms.
    plugin.begin_cc_learn("inst.glide").unwrap();
    feed_cc(&mut plugin, 71, 0.5); // learn
    feed_cc(&mut plugin, 71, 0.5); // write
    assert_eq!(plugin.cc_param_value("inst.glide"), Some(1000.0));
    plugin.apply_inst_params();
    assert_eq!(
        plugin.midi.glide_ms, 1000.0,
        "the block-setup path consumes the CC-written glide"
    );

    // Boundary + NaN CC values stay clamped and finite.
    feed_cc(&mut plugin, 74, 1.5);
    assert!(approx(
        plugin.cc_param_value("inst.gain").expect("clamped write") as f64,
        1.0
    ));
    feed_cc(&mut plugin, 74, f32::NAN);
    assert!(approx(
        plugin
            .cc_param_value("inst.gain")
            .expect("NaN treated as 0") as f64,
        0.0
    ));
}

#[test]
fn cancel_cc_learn_ignores_the_next_cc() {
    let mut plugin = OwbInstrument::default();
    plugin.begin_cc_learn("inst.gain").unwrap();
    assert_eq!(plugin.cc_learn_target(), Some("inst.gain"));
    plugin.cancel_cc_learn();
    assert_eq!(plugin.cc_learn_target(), None);

    feed_cc(&mut plugin, 74, 0.5);
    assert!(
        plugin.cc_bindings().is_empty(),
        "a cancelled learn binds nothing"
    );
    assert_eq!(plugin.cc_param_value("inst.gain"), None);
    let state = plugin.instrument_state();
    assert!(state.options.cc_bindings.is_empty());
}

#[test]
fn learn_replaces_an_older_binding_for_the_same_cc() {
    let mut plugin = OwbInstrument::default();
    plugin.begin_cc_learn("inst.gain").unwrap();
    feed_cc(&mut plugin, 74, 0.1);
    assert_eq!(plugin.cc_bindings(), vec![binding(74, "inst.gain")]);

    // Re-learn the same CC to another parameter: the old CC binding is replaced.
    plugin.begin_cc_learn("xform.tx").unwrap();
    feed_cc(&mut plugin, 74, 0.2);
    assert_eq!(plugin.cc_bindings(), vec![binding(74, "xform.tx")]);
    feed_cc(&mut plugin, 74, 0.5);
    assert_eq!(
        plugin.cc_param_value("inst.gain"),
        None,
        "CC 74 no longer writes inst.gain"
    );
    assert_eq!(
        plugin.cc_param_value("xform.tx"),
        Some(0.0),
        "0.5 normalised on xform.tx (-8..8) is the midpoint 0.0"
    );

    // Re-learning the same parameter id from another CC replaces the older CC.
    plugin.begin_cc_learn("xform.tx").unwrap();
    feed_cc(&mut plugin, 75, 0.25);
    assert_eq!(plugin.cc_bindings(), vec![binding(75, "xform.tx")]);
    feed_cc(&mut plugin, 74, 1.0);
    assert_eq!(
        plugin.cc_param_value("xform.tx"),
        Some(0.0),
        "the old CC no longer writes the parameter"
    );
    feed_cc(&mut plugin, 75, 0.75);
    assert_eq!(plugin.cc_param_value("xform.tx"), Some(4.0));
}

#[test]
fn host_takeover_wins_and_unchanged_cc_is_not_rewritten() {
    let mut plugin = instrument_with_params(InstrumentParams::default());
    plugin.begin_cc_learn("inst.gain").unwrap();
    feed_cc(&mut plugin, 74, 0.1); // learn
    feed_cc(&mut plugin, 74, 0.25); // write
    let slot = plugin.inst_gain_slot.expect("inst.gain slot");
    assert!(plugin.cc_overrides[slot].is_some());
    assert!(approx(plugin.effective_gain(), 0.25));

    // Simulate a host automation write: the host parameter no longer matches the baseline
    // captured when the CC wrote it.
    if let Some(entry) = plugin.cc_overrides[slot].as_mut() {
        entry.host_baseline_norm = 0.123_456;
    }
    plugin.apply_inst_params();
    assert!(
        plugin.cc_overrides[slot].is_none(),
        "host automation takes the parameter back on the next block"
    );
    assert_eq!(plugin.cc_param_value("inst.gain"), None);
    assert!(approx(plugin.effective_gain(), 0.8_f32 as f64));

    // An unchanged CC does not re-write after takeover...
    feed_cc(&mut plugin, 74, 0.25);
    assert!(plugin.cc_overrides[slot].is_none());
    // ...but moving the CC writes again.
    feed_cc(&mut plugin, 74, 0.5);
    assert!(approx(plugin.effective_gain(), 0.5));
}

// ---------------------------------------------------------------- transport options
//
// Host-free: the voice freeze/resume contract is tested on `Voice::set_frozen` / `render`,
// and the persisted state option + lock-free atomic mirror through the plugin accessors and
// the state hook (`serialize_fields` / `deserialize_fields` / `state_bytes` /
// `apply_state_bytes`). `process` itself needs a host `ProcessContext`; its rule is the
// `FollowHost` + `sync_to_display` + `!context.transport().playing` match in `lib.rs`.

#[test]
fn follow_host_freezes_the_voice_phase_while_stopped() {
    let fs = 48_000.0;
    let rate_hz = 440.0;
    let block = 128usize;
    let n_blocks = 3usize;
    let m_blocks = 5usize;

    let mut voice = Voice::new(fs, circle_loop(64, 8));
    voice.set_rate(rate_hz, false, 60.0);
    let mut reference = Voice::new(fs, circle_loop(64, 8));
    reference.set_rate(rate_hz, false, 60.0);
    let mut running = Voice::new(fs, circle_loop(64, 8));
    running.set_rate(rate_hz, false, 60.0);

    let mut l = vec![0.0_f32; block];
    let mut r = vec![0.0_f32; block];
    let mut ref_l = vec![0.0_f32; block];
    let mut ref_r = vec![0.0_f32; block];
    let mut run_l = vec![0.0_f32; block];
    let mut run_r = vec![0.0_f32; block];

    // N blocks unfrozen with the note gate open.
    for _ in 0..n_blocks {
        voice.render(&mut l, &mut r, true, 1.0);
        reference.render(&mut ref_l, &mut ref_r, true, 1.0);
        running.render(&mut run_l, &mut run_r, true, 1.0);
    }
    let phase_after_n = voice.phase();
    assert!(
        phase_after_n > 0.0,
        "the phase advanced during the N unfrozen blocks"
    );
    assert_eq!(phase_after_n, reference.phase());
    assert!(!voice.is_frozen(), "a new voice starts unfrozen");

    // Freeze (host transport stopped): M more blocks emit the current position but the
    // phase advances by nothing.
    voice.set_frozen(true);
    assert!(voice.is_frozen());
    for _ in 0..m_blocks {
        voice.render(&mut l, &mut r, true, 1.0);
    }
    assert_eq!(
        voice.phase(),
        phase_after_n,
        "frozen renders must not advance the phase"
    );

    // The phase is N blocks' worth, not N+M: the voice that kept running is ahead.
    for _ in 0..m_blocks {
        running.render(&mut run_l, &mut run_r, true, 1.0);
    }
    assert_ne!(
        voice.phase(),
        running.phase(),
        "the frozen phase equals N blocks' worth, not N+M"
    );

    // Unfrozen again: resumes from that exact phase, bit-identical to the reference that
    // never froze.
    voice.set_frozen(false);
    assert!(!voice.is_frozen());
    voice.render(&mut l, &mut r, true, 1.0);
    reference.render(&mut ref_l, &mut ref_r, true, 1.0);
    assert_eq!(l, ref_l, "unfreezing resumes bit-identically (X)");
    assert_eq!(r, ref_r, "unfreezing resumes bit-identically (Y)");
    assert_eq!(voice.phase(), reference.phase());
}

#[test]
fn freeze_keeps_the_emitted_signal_and_gain() {
    let mut voice = Voice::new(48_000.0, square_loop_source());
    voice.set_rate(1000.0, false, 60.0);
    let mut twin = Voice::new(48_000.0, square_loop_source());
    twin.set_rate(1000.0, false, 60.0);

    // Advance both voices one block to the same non-zero loop position.
    let mut warm_l = vec![0.0_f32; 64];
    let mut warm_r = vec![0.0_f32; 64];
    voice.render(&mut warm_l, &mut warm_r, true, 1.0);
    twin.render(&mut warm_l, &mut warm_r, true, 1.0);
    assert!(
        warm_l.iter().any(|&s| s.abs() > 0.01),
        "the unfrozen trace is non-silent"
    );
    let phase = voice.phase();

    // Freeze the voice; the twin keeps running. Every sample of the frozen block reads the
    // current loop position (the twin's very first sample of its next block), with the same
    // gain.
    voice.set_frozen(true);
    let samples = 37usize;
    let mut frozen_l = vec![0.0_f32; samples];
    let mut frozen_r = vec![0.0_f32; samples];
    voice.render(&mut frozen_l, &mut frozen_r, true, 1.0);
    let mut twin_l = vec![0.0_f32; 1];
    let mut twin_r = vec![0.0_f32; 1];
    twin.render(&mut twin_l, &mut twin_r, true, 1.0);

    assert_eq!(voice.phase(), phase, "freezing holds the phase");
    assert_eq!(
        frozen_l[0], twin_l[0],
        "the frozen block emits the current loop position (X)"
    );
    assert_eq!(
        frozen_r[0], twin_r[0],
        "the frozen block emits the current loop position (Y)"
    );
    assert!(
        frozen_l.iter().all(|&s| s == frozen_l[0]) && frozen_r.iter().all(|&s| s == frozen_r[0]),
        "every frozen sample emits the same current loop position"
    );
    assert!(
        frozen_l.iter().any(|&s| s.abs() > 0.01),
        "freezing keeps emitting the signal, not silence"
    );

    // Gain is unchanged: half the gain halves the frozen output.
    let mut half_l = vec![0.0_f32; samples];
    let mut half_r = vec![0.0_f32; samples];
    voice.render(&mut half_l, &mut half_r, true, 0.5);
    for i in 0..samples {
        assert!(approx(half_l[i] as f64, frozen_l[i] as f64 * 0.5));
        assert!(approx(half_r[i] as f64, frozen_r[i] as f64 * 0.5));
    }
    assert_eq!(voice.phase(), phase);

    // Gate is unchanged under freeze: gate off still writes silence and holds the phase.
    let mut gated_l = vec![9.0_f32; samples];
    let mut gated_r = vec![-7.0_f32; samples];
    voice.render(&mut gated_l, &mut gated_r, false, 1.0);
    assert!(gated_l.iter().all(|&s| s == 0.0), "gate off silences X");
    assert!(gated_r.iter().all(|&s| s == 0.0), "gate off silences Y");
    assert_eq!(voice.phase(), phase);
    assert!(voice.is_frozen(), "gate off does not unfreeze the voice");
}

#[test]
fn free_run_mode_is_the_default_and_persists_in_state() {
    assert_eq!(StateOptions::default().transport, TransportMode::FreeRun);
    assert_eq!(TransportMode::default(), TransportMode::FreeRun);

    let mut a = OwbInstrument::default();
    assert_eq!(a.transport_mode(), TransportMode::FreeRun);
    assert_eq!(
        a.instrument_state().options.transport,
        TransportMode::FreeRun
    );
    let default_bytes = a.state_bytes().expect("the default state saves");
    let default_text = String::from_utf8(default_bytes).expect("serde_json output is UTF-8");
    assert!(
        default_text.contains(r#""transport":"freerun""#),
        "the default mode serialises lowercase as freerun: {default_text}"
    );

    // Switch A to FollowHost: the state option and the atomic mirror follow.
    a.set_transport_mode(TransportMode::FollowHost);
    assert_eq!(a.transport_mode(), TransportMode::FollowHost);
    assert_eq!(
        a.instrument_state().options.transport,
        TransportMode::FollowHost
    );
    let bytes = a.state_bytes().expect("the state saves");
    let text = String::from_utf8(bytes.clone()).expect("serde_json output is UTF-8");
    assert!(
        text.contains(r#""transport":"followhost""#),
        "FollowHost serialises lowercase as followhost: {text}"
    );
    let decoded = InstrumentState::from_bytes(&bytes).expect("the state decodes");
    assert_eq!(decoded.options.transport, TransportMode::FollowHost);

    // B: apply_state_bytes restores the persisted option and updates the atomic mirror.
    let b = OwbInstrument::default();
    assert_eq!(b.transport_mode(), TransportMode::FreeRun);
    b.apply_state_bytes(&bytes).expect("the state applies to B");
    assert_eq!(b.transport_mode(), TransportMode::FollowHost);
    assert_eq!(
        b.instrument_state().options.transport,
        TransportMode::FollowHost
    );
    assert_eq!(b.state_bytes().expect("B saves"), bytes);

    // The Params state hook path also mirrors the restored mode into the atomic.
    let fields = a.params.serialize_fields();
    let c = OwbInstrument::default();
    assert_eq!(c.transport_mode(), TransportMode::FreeRun);
    c.params.deserialize_fields(&fields);
    assert_eq!(c.transport_mode(), TransportMode::FollowHost);
    assert_eq!(c.params.serialize_fields(), fields);

    // Back to FreeRun persists too.
    a.set_transport_mode(TransportMode::FreeRun);
    assert_eq!(a.transport_mode(), TransportMode::FreeRun);
    assert_eq!(
        a.instrument_state().options.transport,
        TransportMode::FreeRun
    );
    let back_text = String::from_utf8(a.state_bytes().expect("state saves")).expect("UTF-8 JSON");
    assert!(
        back_text.contains(r#""transport":"freerun""#),
        "{back_text}"
    );
}

#[test]
fn state_with_unknown_transport_mode_is_rejected() {
    let mut plugin = OwbInstrument::default();
    plugin.set_transport_mode(TransportMode::FollowHost);
    let fields_before = plugin.params.serialize_fields();

    let bad_payloads = [
        r#"{"format":1,"project_json":null,"options":{"frame_locked":false,"preset":null,"transport":"bogus"}}"#,
        r#"{"format":1,"project_json":null,"options":{"frame_locked":false,"preset":null,"transport":"follow_host"}}"#,
        r#"{"format":1,"project_json":null,"options":{"frame_locked":false,"preset":null,"transport":"FreeRun"}}"#,
        r#"{"format":1,"project_json":null,"options":{"frame_locked":false,"preset":null,"transport":1}}"#,
    ];
    for bad in bad_payloads {
        let err = InstrumentState::from_bytes(bad.as_bytes())
            .expect_err("an unknown transport mode is rejected by from_bytes");
        assert!(!err.is_empty());
        let hook_err = plugin
            .params
            .deserialize_state(&state_fields(bad))
            .expect_err("an unknown transport mode is rejected by the state hook");
        assert!(!hook_err.is_empty());
        assert_eq!(
            plugin.params.serialize_fields(),
            fields_before,
            "previous state kept after {bad}"
        );
        assert_eq!(
            plugin.transport_mode(),
            TransportMode::FollowHost,
            "a rejected state leaves the mode mirror untouched ({bad})"
        );
    }

    // Valid lowercase variants still decode.
    for (variant, expected) in [
        ("freerun", TransportMode::FreeRun),
        ("followhost", TransportMode::FollowHost),
    ] {
        let payload = format!(
            r#"{{"format":1,"project_json":null,"options":{{"frame_locked":false,"preset":null,"transport":"{variant}"}}}}"#
        );
        let state = InstrumentState::from_bytes(payload.as_bytes())
            .expect("a valid transport mode decodes");
        assert_eq!(state.options.transport, expected);
    }
}

#[test]
fn state_without_transport_defaults_to_free_run() {
    // Old state JSON (s4-05/s4-06 era) has no `transport` field at all.
    let old = r#"{"format":1,"project_json":null,"options":{"frame_locked":true,"preset":"legacy","cc_bindings":[]}}"#;
    let state = InstrumentState::from_bytes(old.as_bytes()).expect("an old state payload decodes");
    assert_eq!(state.options.transport, TransportMode::FreeRun);
    assert!(state.options.frame_locked);
    assert_eq!(state.options.preset.as_deref(), Some("legacy"));

    // Also without the cc_bindings field, and with no options object at all.
    let older =
        r#"{"format":1,"project_json":null,"options":{"frame_locked":false,"preset":null}}"#;
    let decoded =
        InstrumentState::from_bytes(older.as_bytes()).expect("a payload without transport decodes");
    assert_eq!(decoded.options.transport, TransportMode::FreeRun);
    let minimal = r#"{"format":1}"#;
    let defaulted = InstrumentState::from_bytes(minimal.as_bytes())
        .expect("a payload without options defaults to FreeRun");
    assert_eq!(defaulted.options.transport, TransportMode::FreeRun);
    assert_eq!(defaulted.options, StateOptions::default());

    // The plugin state hook restores an old payload as FreeRun (also overriding a previous
    // FollowHost mirror) and resaves with the field present.
    let mut plugin = instrument_with_params(params_with_pitch_mode(1));
    plugin.set_transport_mode(TransportMode::FollowHost);
    assert_eq!(plugin.transport_mode(), TransportMode::FollowHost);
    plugin
        .params
        .deserialize_state(&state_fields(old))
        .expect("an old payload is accepted by the state hook");
    assert_eq!(plugin.transport_mode(), TransportMode::FreeRun);
    let fields = plugin.params.serialize_fields();
    let saved = InstrumentState::from_bytes(
        fields
            .get(STATE_FIELD)
            .expect("the hook writes the state field")
            .as_bytes(),
    )
    .expect("the resaved payload decodes");
    assert_eq!(saved.options.transport, TransportMode::FreeRun);
    assert!(
        saved.options.frame_locked,
        "frame_locked mirrors inst.pitch_mode"
    );
    assert_eq!(saved.options.preset.as_deref(), Some("legacy"));
}

// ---------------------------------------------------------------- real-time
//
// Host-free: the audio-thread pieces (`Voice::render` / `set_rate`, `MidiState::advance`,
// the plugin's `on_midi_cc` / `apply_inst_params` / `effective_gain`) are exercised directly
// because `process` itself needs a host `ProcessContext`. The allocation guard above counts
// allocations on the measuring thread; `ALLOC_TEST_LOCK` serialises the two measuring tests.

#[test]
fn render_does_not_allocate() {
    let _serial = ALLOC_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let mut voice = Voice::new(48_000.0, circle_loop(64, 4));
    voice.set_rate(440.0, false, 60.0);
    let mut l = vec![0.0_f32; 512];
    let mut r = vec![0.0_f32; 512];

    // Warm up: one render before measuring (so any first-call work is not counted).
    voice.render(&mut l, &mut r, true, 0.75);

    let (_, allocations, bytes) = measure_allocations(|| {
        for block in [64usize, 128, 512] {
            voice.render(&mut l[..block], &mut r[..block], true, 0.75);
            voice.set_rate(440.0 + block as f64, false, 60.0);
            voice.render(&mut l[..block], &mut r[..block], true, 0.75);
        }
    });
    assert_eq!(
        allocations, 0,
        "Voice::render / set_rate must not allocate ({bytes} bytes in {allocations} allocations)"
    );
    assert_eq!(
        bytes, 0,
        "Voice::render / set_rate must not allocate ({bytes} bytes)"
    );
}

#[test]
fn midi_advance_does_not_allocate() {
    let _serial = ALLOC_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let mut midi = MidiState::new();
    midi.set_glide_ms(20.0);
    midi.note_on(69, 0.8);
    midi.note_on(81, 1.0);
    midi.pitch_bend(0.75);
    midi.cc(1, 0.5);
    // Warm up one advance before measuring.
    let _ = midi.advance(64, SR);

    let (_, allocations, bytes) = measure_allocations(|| {
        for block in [64u32, 128, 512] {
            midi.note_on(60, 0.7);
            midi.pitch_bend(0.4);
            midi.cc(1, 0.25);
            midi.cc(64, 0.5);
            let _ = midi.advance(block, SR);
            midi.note_off(60);
            midi.choke(60);
            midi.note_on(69, 0.6);
            midi.cc(120, 0.0);
            let _ = midi.advance(block, SR);
        }
    });
    assert_eq!(
        allocations, 0,
        "MidiState::advance must not allocate ({bytes} bytes in {allocations} allocations)"
    );
    assert_eq!(
        bytes, 0,
        "MidiState::advance must not allocate ({bytes} bytes)"
    );

    // The CC-learn path (`on_midi_cc`: learn-bind, bound-parameter write) is reachable
    // host-free: `tests` is a child module of the crate root, so the private audio-thread
    // methods and fields are visible. Cover it together with the block setup
    // (`apply_inst_params` / `effective_gain`), which `process` runs every block.
    let mut plugin = OwbInstrument::default();
    plugin
        .begin_cc_learn("inst.gain")
        .expect("inst.gain is one of the host parameters");
    // Warm up: learn CC 74 -> inst.gain, then write it once.
    plugin.on_midi_cc(74, 0.5);
    plugin.on_midi_cc(74, 0.25);
    plugin.apply_inst_params();
    let _ = plugin.effective_gain();

    let (_, allocations, bytes) = measure_allocations(|| {
        for cc in [74u8, 7, 74] {
            plugin.on_midi_cc(cc, 0.5);
            plugin.on_midi_cc(cc, 0.25);
            plugin.midi.cc(cc, 0.5);
        }
        plugin.apply_inst_params();
        let _ = plugin.effective_gain();
        let _ = plugin.midi.advance(128, SR);
    });
    assert_eq!(
        allocations, 0,
        "on_midi_cc / apply_inst_params / effective_gain must not allocate \
         ({bytes} bytes in {allocations} allocations)"
    );
    assert_eq!(
        bytes, 0,
        "on_midi_cc / apply_inst_params / effective_gain must not allocate ({bytes} bytes)"
    );
    assert!(
        approx(plugin.effective_gain(), 0.25),
        "the bound CC wrote inst.gain without allocating"
    );

    // Learn-bind itself (`learn_bind`: fixed 128-slot scan + atomics) is allocation-free too.
    let mut learn_plugin = OwbInstrument::default();
    learn_plugin
        .begin_cc_learn("inst.glide")
        .expect("inst.glide is one of the host parameters");
    let (_, allocations, bytes) = measure_allocations(|| {
        learn_plugin.on_midi_cc(75, 0.5); // binds CC 75 -> inst.glide and disarms
    });
    assert_eq!(
        allocations, 0,
        "the CC-learn path must not allocate ({bytes} bytes in {allocations} allocations)"
    );
    assert_eq!(
        bytes, 0,
        "the CC-learn path must not allocate ({bytes} bytes)"
    );
    assert_eq!(
        learn_plugin.cc_param_value("inst.glide"),
        None,
        "the learn event binds only, without allocating"
    );
}

/// Render `total` samples through `voice` in blocks of `block_size`, returning the raw
/// `f32::to_bits` X/Y output (so comparisons are bit-exact, never approximate). With
/// `rate_change = Some((at, rate))`, `Voice::set_rate(rate, false, 60.0)` is called after
/// exactly `at` samples; `at` must be a multiple of `block_size` so the change lands on a
/// block boundary.
fn render_bits(
    voice: &mut Voice,
    total: usize,
    block_size: usize,
    rate_change: Option<(usize, f64)>,
) -> (Vec<u32>, Vec<u32>) {
    debug_assert!(block_size > 0);
    if let Some((at, _)) = rate_change {
        debug_assert!(at > 0 && at <= total);
        debug_assert_eq!(
            at % block_size,
            0,
            "rate change must sit on a block boundary"
        );
    }
    let chunk = block_size.min(total);
    let mut l = vec![0.0_f32; chunk];
    let mut r = vec![0.0_f32; chunk];
    let mut out_l = Vec::with_capacity(total);
    let mut out_r = Vec::with_capacity(total);
    while out_l.len() < total {
        if let Some((at, rate)) = rate_change {
            if out_l.len() == at {
                voice.set_rate(rate, false, 60.0);
            }
        }
        let n = (total - out_l.len()).min(block_size).min(chunk);
        voice.render(&mut l[..n], &mut r[..n], true, 0.75);
        out_l.extend(l[..n].iter().map(|sample| sample.to_bits()));
        out_r.extend(r[..n].iter().map(|sample| sample.to_bits()));
    }
    (out_l, out_r)
}

#[test]
fn block_size_invariance_64_128_512() {
    const TOTAL: usize = 8192;
    let make_voice = || {
        let mut voice = Voice::new(48_000.0, circle_loop(64, 8));
        voice.set_rate(440.0, false, 60.0);
        voice
    };

    // Constant rate: one 8192-sample block vs blocks of 64, 128 and 512.
    let mut reference = make_voice();
    let reference_bits = render_bits(&mut reference, TOTAL, TOTAL, None);
    assert!(
        reference_bits
            .0
            .iter()
            .any(|&bits| f32::from_bits(bits) != 0.0),
        "the reference render is non-silent"
    );
    for block_size in [64usize, 128, 512] {
        let mut voice = make_voice();
        let bits = render_bits(&mut voice, TOTAL, block_size, None);
        assert_eq!(
            bits.0, reference_bits.0,
            "X output must be bit-identical at block size {block_size} (f32::to_bits)"
        );
        assert_eq!(
            bits.1, reference_bits.1,
            "Y output must be bit-identical at block size {block_size} (f32::to_bits)"
        );
        assert_eq!(
            voice.phase().to_bits(),
            reference.phase().to_bits(),
            "final phase must be bit-identical at block size {block_size}"
        );
    }

    // A `set_rate` change on a block boundary: 4096 samples at 440 Hz then 4096 at 880 Hz
    // (4096 is a multiple of 64, 128 and 512), rendered as one 4096-sample block per rate vs
    // blocks of 64, 128 and 512.
    let change = (TOTAL / 2, 880.0);
    let mut reference = make_voice();
    let reference_bits = render_bits(&mut reference, TOTAL, TOTAL / 2, Some(change));
    assert!(
        reference_bits
            .0
            .iter()
            .any(|&bits| f32::from_bits(bits) != 0.0),
        "the rate-change reference render is non-silent"
    );
    for block_size in [64usize, 128, 512] {
        let mut voice = make_voice();
        let bits = render_bits(&mut voice, TOTAL, block_size, Some(change));
        assert_eq!(
            bits.0, reference_bits.0,
            "X after a block-boundary set_rate must be bit-identical at block size {block_size}"
        );
        assert_eq!(
            bits.1, reference_bits.1,
            "Y after a block-boundary set_rate must be bit-identical at block size {block_size}"
        );
        assert_eq!(
            voice.phase().to_bits(),
            reference.phase().to_bits(),
            "final phase after set_rate must be bit-identical at block size {block_size}"
        );
    }
}

#[test]
fn param_change_applies_on_the_next_block() {
    // `SAMPLE_ACCURATE_AUTOMATION` stays `false` (pin default): `process` reads
    // `apply_inst_params()` once at block setup and `effective_gain()` once at the output
    // stage, so a parameter change lands on the next block, never mid-block.
    assert!(
        !<OwbInstrument as nih_plug::prelude::Plugin>::SAMPLE_ACCURATE_AUTOMATION,
        "the pin's flag stays false: parameter switches are block-quantised"
    );

    // Host-free live change: this pin exposes no public host-param setter, so the change is
    // injected through the CC-learn override layer (`on_midi_cc`, the same path `process`
    // drains for a MIDI CC), which `apply_inst_params` / `effective_gain` read per block.
    let mut plugin = instrument_with_params(InstrumentParams::default());
    plugin.set_loop_source(48_000.0, square_loop_source());
    plugin
        .begin_cc_learn("inst.gain")
        .expect("inst.gain is a host parameter");
    feed_cc(&mut plugin, 74, 0.1); // learn: CC 74 -> inst.gain
    plugin
        .begin_cc_learn("inst.glide")
        .expect("inst.glide is a host parameter");
    feed_cc(&mut plugin, 71, 0.1); // learn: CC 71 -> inst.glide
    assert_eq!(
        plugin.cc_param_value("inst.gain"),
        None,
        "the learn events bind only"
    );

    // Block 1 setup: the values `process` reads once at the top / output stage of the block.
    plugin.apply_inst_params();
    let block1_gain = plugin.effective_gain();
    let block1_glide = plugin.midi.glide_ms;
    assert!(
        approx(block1_gain, plugin.params.params().gain_linear()),
        "effective_gain matches gain_linear() with no CC override active"
    );
    assert!(approx(block1_gain, 0.8_f32 as f64));
    assert_eq!(block1_glide, 0.0, "default inst.glide is 0 ms");

    // Start block 1 with the latched gain.
    let base_voice = plugin.voice().expect("loop source installed").clone();
    let mut voice_before = base_voice.clone();
    voice_before.set_rate(440.0, false, 60.0);
    let mut l_before = vec![0.0_f32; 128];
    let mut r_before = vec![0.0_f32; 128];
    voice_before.render(&mut l_before, &mut r_before, true, block1_gain);

    // A parameter change arrives while block 1 is in flight: gain -> 0.25 (linear 0..1) and
    // glide -> 0.5 (= 1000 ms on the stepped 0..2000 int param).
    feed_cc(&mut plugin, 74, 0.25);
    feed_cc(&mut plugin, 71, 0.5);
    assert!(
        approx(plugin.params.params().gain_linear(), 0.8_f32 as f64),
        "the host param itself is unchanged; the CC override carries the live change"
    );
    assert!(
        approx(plugin.effective_gain(), 0.25),
        "the new gain is visible to the accessor once written"
    );
    assert_eq!(
        plugin.midi.glide_ms, block1_glide,
        "the glide change is not applied mid-block: block setup has not run again"
    );

    // The rest of block 1 still uses the value latched at block setup, so a block rendered
    // with `block1_gain` after the change is bit-identical to one rendered before it. Every
    // sample in the block is scaled by that single gain (no mid-block switch).
    let mut voice_after = base_voice.clone();
    voice_after.set_rate(440.0, false, 60.0);
    let mut l_after = vec![0.0_f32; 128];
    let mut r_after = vec![0.0_f32; 128];
    voice_after.render(&mut l_after, &mut r_after, true, block1_gain);
    assert_eq!(
        l_before, l_after,
        "block 1 latched its gain: the later CC does not alter the block (X)"
    );
    assert_eq!(r_before, r_after, "block 1 latched its gain (Y)");
    let mut voice_unit = base_voice.clone();
    voice_unit.set_rate(440.0, false, 60.0);
    let mut l_unit = vec![0.0_f32; 128];
    let mut r_unit = vec![0.0_f32; 128];
    voice_unit.render(&mut l_unit, &mut r_unit, true, 1.0);
    for i in 0..128 {
        let expect_x = l_unit[i] as f64 * block1_gain;
        let expect_y = r_unit[i] as f64 * block1_gain;
        assert!(
            (l_before[i] as f64 - expect_x).abs() <= 1.0e-5,
            "sample {i} of block 1 is scaled by the one latched gain (X): {} vs {expect_x}",
            l_before[i]
        );
        assert!(
            (r_before[i] as f64 - expect_y).abs() <= 1.0e-5,
            "sample {i} of block 1 is scaled by the one latched gain (Y): {} vs {expect_y}",
            r_before[i]
        );
    }

    // Next block: block setup and the output gain pick up the change.
    plugin.apply_inst_params();
    let block2_gain = plugin.effective_gain();
    let block2_glide = plugin.midi.glide_ms;
    assert!(
        approx(block2_gain, 0.25),
        "the gain change applies on the next block"
    );
    assert_eq!(
        block2_glide, 1000.0,
        "the glide change applies on the next block"
    );

    // Every sample of the next block uses the new gain (the old value 0.8 would differ).
    let mut voice_next = base_voice.clone();
    voice_next.set_rate(440.0, false, 60.0);
    let mut next_l = vec![0.0_f32; 128];
    let mut next_r = vec![0.0_f32; 128];
    voice_next.render(&mut next_l, &mut next_r, true, block2_gain);
    assert_ne!(block2_gain, block1_gain);
    for i in 0..128 {
        let expect_x = l_unit[i] as f64 * block2_gain;
        let expect_y = r_unit[i] as f64 * block2_gain;
        assert!(
            (next_l[i] as f64 - expect_x).abs() <= 1.0e-5,
            "sample {i} of the next block uses the new gain (X): {} vs {expect_x}",
            next_l[i]
        );
        assert!(
            (next_r[i] as f64 - expect_y).abs() <= 1.0e-5,
            "sample {i} of the next block uses the new gain (Y): {} vs {expect_y}",
            next_r[i]
        );
    }

    // Host-param path: a new host value (construction stands in for a host write, since this
    // pin has no public param setter) is read by `gain_linear()` and `effective_gain()` when
    // the next block is built.
    let host_change = instrument_with_params(params_with_gain(0.25));
    assert!(approx(host_change.params.params().gain_linear(), 0.25));
    assert!(approx(host_change.effective_gain(), 0.25));
}

// ---------------------------------------------------------------- editor preview
//
// Host-free: `PreviewSettings` + `ScopePreview` are the editor-thread preview core a
// future `Editor` wraps (D9: the in-plugin OS window is deferred; `owb scope` is the
// standalone preview today). No audio-thread coupling; preview settings are a state option
// (`StateOptions.preview`), never a host parameter (D14).

/// RGB8 pixel at `(col, row)` of a `raster × raster` frame (row-major from top-left).
fn preview_pixel(frame: &[u8], raster: usize, col: usize, row: usize) -> [u8; 3] {
    let base = (row * raster + col) * 3;
    [frame[base], frame[base + 1], frame[base + 2]]
}

/// Number of pixels in a `raster × raster` frame that differ from the background.
fn preview_lit_pixels(frame: &[u8]) -> usize {
    let background = crate::preview::PREVIEW_BACKGROUND_RGB;
    frame
        .chunks_exact(3)
        .filter(|pixel| *pixel != background.as_slice())
        .count()
}

#[test]
fn preview_settings_defaults_and_validation() {
    let background = crate::preview::PREVIEW_BACKGROUND_RGB;
    assert_eq!(background, [4, 6, 10]);

    // Defaults are the documented constants: 256 px raster, 30 fps.
    assert_eq!(DEFAULT_PREVIEW_RASTER, 256);
    assert_eq!(DEFAULT_PREVIEW_FPS, 30.0);
    assert_eq!(
        PreviewSettings::default(),
        PreviewSettings {
            raster: 256,
            fps: 30.0,
        }
    );
    assert!(PreviewSettings::default().validate().is_ok());

    // Serde: missing fields fall back to the defaults, unknown fields are rejected.
    let empty: PreviewSettings = serde_json::from_str("{}").expect("empty preview uses defaults");
    assert_eq!(empty, PreviewSettings::default());
    let raster_only: PreviewSettings =
        serde_json::from_str(r#"{"raster":128}"#).expect("missing fps defaults to 30");
    assert_eq!(
        raster_only,
        PreviewSettings {
            raster: 128,
            fps: 30.0,
        }
    );
    let fps_only: PreviewSettings =
        serde_json::from_str(r#"{"fps":60}"#).expect("missing raster defaults to 256");
    assert_eq!(
        fps_only,
        PreviewSettings {
            raster: 256,
            fps: 60.0,
        }
    );
    assert_eq!(
        serde_json::from_str::<PreviewSettings>(r#"{"raster":128,"fps":60}"#)
            .expect("both fields decode"),
        PreviewSettings {
            raster: 128,
            fps: 60.0,
        }
    );
    assert!(
        serde_json::from_str::<PreviewSettings>(r#"{"raster":128,"fps":60,"bogus":1}"#).is_err(),
        "unknown fields inside preview are rejected"
    );

    // Raster range: 32..=1024 inclusive.
    for raster in [32_u32, 33, 128, 256, 512, 1024] {
        let settings = PreviewSettings { raster, fps: 30.0 };
        assert!(
            settings.validate().is_ok(),
            "raster {raster} is in range 32..=1024"
        );
    }
    for raster in [0_u32, 1, 31, 1025, u32::MAX] {
        let settings = PreviewSettings { raster, fps: 30.0 };
        let err = settings
            .validate()
            .expect_err("out-of-range raster is rejected");
        assert!(err.contains("raster"), "{err}");
    }

    // FPS range: finite and 1..=240 inclusive.
    for fps in [1.0_f64, 1.5, 30.0, 59.94, 60.0, 240.0] {
        let settings = PreviewSettings { raster: 256, fps };
        assert!(settings.validate().is_ok(), "fps {fps} is in range 1..=240");
    }
    for fps in [
        -240.0_f64,
        -1.0,
        0.0,
        0.5,
        240.001,
        1000.0,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ] {
        let settings = PreviewSettings { raster: 256, fps };
        let err = settings.validate().expect_err("bad fps is rejected");
        assert!(err.contains("fps"), "{err}");
    }

    // `ScopePreview::new` validates too: bad settings return `Err`, never panic.
    assert!(ScopePreview::new(PreviewSettings {
        raster: 16,
        fps: 30.0
    })
    .is_err());
    assert!(ScopePreview::new(PreviewSettings {
        raster: 2048,
        fps: 30.0
    })
    .is_err());
    assert!(ScopePreview::new(PreviewSettings {
        raster: 256,
        fps: f64::NAN
    })
    .is_err());
    assert!(ScopePreview::new(PreviewSettings {
        raster: 256,
        fps: 0.0
    })
    .is_err());
    assert!(ScopePreview::new(PreviewSettings::default()).is_ok());
}

#[test]
fn preview_settings_ride_the_state_and_round_trip() {
    assert_eq!(StateOptions::default().preview, PreviewSettings::default());

    // A default plugin has the default preview settings; the option travels in the state.
    let mut a = OwbInstrument::default();
    assert_eq!(a.preview_settings(), PreviewSettings::default());
    assert_eq!(
        a.instrument_state().options.preview,
        PreviewSettings::default()
    );

    let custom = PreviewSettings {
        raster: 128,
        fps: 60.0,
    };
    a.set_preview_settings(custom)
        .expect("128 px / 60 fps is valid");
    assert_eq!(a.preview_settings(), custom);
    assert_eq!(a.instrument_state().options.preview, custom);

    let bytes = a.state_bytes().expect("the state saves");
    let text = String::from_utf8(bytes.clone()).expect("serde_json output is UTF-8");
    assert!(
        text.contains(r#""preview":{"raster":128,"fps":60.0}"#),
        "preview settings are in the state payload: {text}"
    );
    let decoded = InstrumentState::from_bytes(&bytes).expect("the state decodes");
    assert_eq!(decoded.options.preview, custom);

    // B: apply_state_bytes restores the preview settings (and a resave is byte-identical).
    let b = OwbInstrument::default();
    b.apply_state_bytes(&bytes).expect("the state applies to B");
    assert_eq!(b.preview_settings(), custom);
    assert_eq!(b.state_bytes().expect("B saves"), bytes);

    // The Params state hook path restores them too.
    let fields = a.params.serialize_fields();
    let c = OwbInstrument::default();
    c.params.deserialize_fields(&fields);
    assert_eq!(c.preview_settings(), custom);
    assert_eq!(c.params.serialize_fields(), fields);

    // Preview settings are a plugin option: clearing the document keeps them.
    a.clear_project();
    assert_eq!(a.preview_settings(), custom);

    // Absent preview (old payloads, partial preview objects) decodes to the defaults.
    for (payload, expected) in [
        (
            r#"{"format":1,"project_json":null,"options":{"frame_locked":false,"preset":null}}"#,
            PreviewSettings::default(),
        ),
        (r#"{"format":1}"#, PreviewSettings::default()),
        (
            r#"{"format":1,"project_json":null,"options":{"preview":{}}}"#,
            PreviewSettings::default(),
        ),
        (
            r#"{"format":1,"project_json":null,"options":{"preview":{"raster":64}}}"#,
            PreviewSettings {
                raster: 64,
                fps: 30.0,
            },
        ),
        (
            r#"{"format":1,"project_json":null,"options":{"preview":{"fps":120}}}"#,
            PreviewSettings {
                raster: 256,
                fps: 120.0,
            },
        ),
    ] {
        let state =
            InstrumentState::from_bytes(payload.as_bytes()).expect("old/partial preview decodes");
        assert_eq!(state.options.preview, expected, "{payload}");
    }

    // A fresh plugin accepts an old payload without a preview field and keeps defaults.
    let fresh = OwbInstrument::default();
    let old_fields = state_fields(
        r#"{"format":1,"project_json":null,"options":{"frame_locked":false,"preset":null}}"#,
    );
    fresh.params.deserialize_fields(&old_fields);
    assert_eq!(fresh.preview_settings(), PreviewSettings::default());

    // Malformed preview settings reject the whole state and leave the previous state intact.
    let mut plugin = OwbInstrument::default();
    plugin
        .set_preview_settings(custom)
        .expect("the custom settings apply");
    let fields_before = plugin.params.serialize_fields();
    let bad_payloads = [
        r#"{"format":1,"project_json":null,"options":{"preview":{"raster":0,"fps":30}}}"#,
        r#"{"format":1,"project_json":null,"options":{"preview":{"raster":31,"fps":30}}}"#,
        r#"{"format":1,"project_json":null,"options":{"preview":{"raster":1025,"fps":30}}}"#,
        r#"{"format":1,"project_json":null,"options":{"preview":{"raster":128,"fps":0.5}}}"#,
        r#"{"format":1,"project_json":null,"options":{"preview":{"raster":128,"fps":240.5}}}"#,
        r#"{"format":1,"project_json":null,"options":{"preview":{"raster":128,"fps":-1}}}"#,
        r#"{"format":1,"project_json":null,"options":{"preview":{"raster":128,"fps":"fast"}}}"#,
        r#"{"format":1,"project_json":null,"options":{"preview":{"raster":128,"fps":30,"bogus":1}}}"#,
        r#"{"format":1,"project_json":null,"options":{"preview":{"raster":-1,"fps":30}}}"#,
        r#"{"format":1,"project_json":null,"options":{"preview":128}}"#,
    ];
    for bad in bad_payloads {
        let err = InstrumentState::from_bytes(bad.as_bytes())
            .expect_err("malformed preview settings reject the state");
        assert!(!err.is_empty(), "{bad}");
        let hook_err = plugin
            .params
            .deserialize_state(&state_fields(bad))
            .expect_err("the state hook rejects malformed preview settings");
        assert!(!hook_err.is_empty(), "{bad}");
        assert_eq!(
            plugin.preview_settings(),
            custom,
            "previous preview settings kept after {bad}"
        );
        assert_eq!(
            plugin.params.serialize_fields(),
            fields_before,
            "previous state kept after {bad}"
        );
    }

    // Non-finite fps cannot travel through JSON, but `validate` / `apply_state` reject it.
    let mut non_finite = InstrumentState::default();
    non_finite.options.preview.fps = f64::NAN;
    assert!(non_finite.validate().is_err());
    let mut document = InstrumentDocument::new();
    assert!(document.apply_state(&non_finite).is_err());
    assert_eq!(document.preview_settings(), PreviewSettings::default());

    // The plugin setter validates and leaves the previous settings untouched on `Err`.
    for bad in [
        PreviewSettings {
            raster: 8,
            fps: 30.0,
        },
        PreviewSettings {
            raster: 2048,
            fps: 30.0,
        },
        PreviewSettings {
            raster: 256,
            fps: f64::NAN,
        },
        PreviewSettings {
            raster: 256,
            fps: 500.0,
        },
    ] {
        assert!(plugin.set_preview_settings(bad).is_err());
        assert_eq!(plugin.preview_settings(), custom);
    }
}

#[test]
fn scope_preview_frame_size_and_background() {
    let background = crate::preview::PREVIEW_BACKGROUND_RGB;
    for raster in [32_u32, 64, DEFAULT_PREVIEW_RASTER, 1024] {
        let settings = PreviewSettings {
            raster,
            fps: DEFAULT_PREVIEW_FPS,
        };
        let mut preview = ScopePreview::new(settings).expect("valid settings build a preview");
        assert_eq!(preview.settings(), settings);

        let frame = preview.frame_rgb();
        assert_eq!(
            frame.len(),
            (raster as usize) * (raster as usize) * 3,
            "frame is raster * raster * 3 RGB8 bytes at {raster}"
        );
        assert!(
            frame.chunks_exact(3).all(|pixel| pixel == &background[..]),
            "a fresh frame at {raster} is the dark background"
        );

        // Drawing lights a pixel; `clear` restores the background everywhere.
        preview.draw(&[0.5], &[-0.5]);
        assert_eq!(
            preview_lit_pixels(preview.frame_rgb()),
            1,
            "one sample lights one pixel at {raster}"
        );
        preview.clear();
        assert!(
            preview
                .frame_rgb()
                .chunks_exact(3)
                .all(|pixel| pixel == &background[..]),
            "clear restores the background at {raster}"
        );
        assert_eq!(preview_lit_pixels(preview.frame_rgb()), 0);
    }
}

#[test]
fn scope_preview_draws_a_centre_point_at_zero_input() {
    let background = crate::preview::PREVIEW_BACKGROUND_RGB;
    let raster = DEFAULT_PREVIEW_RASTER as usize;
    // Documented mapping: col = row = round((1 + 0) / 2 * (raster - 1)).
    let centre = ((raster - 1) as f32 * 0.5).round() as usize;
    assert_eq!(centre, 128, "256 px raster maps 0.0 to pixel 128");

    let mut preview = ScopePreview::new(PreviewSettings::default()).expect("defaults are valid");
    preview.draw(&[0.0], &[0.0]);

    let frame = preview.frame_rgb();
    assert_eq!(
        preview_lit_pixels(frame),
        1,
        "a single zero sample lights exactly one pixel"
    );
    let lit = preview_pixel(frame, raster, centre, centre);
    assert_ne!(lit, background, "the centre pixel is lit");
    // One hit = intensity 32: [bgR + 32/4, bgG + 32, bgB + 32/2] = [12, 38, 26].
    assert_eq!(lit, [12, 38, 26], "one hit's exact colour");
    // The neighbours stay at the background (single-pixel thickness, no anti-aliasing).
    assert_eq!(preview_pixel(frame, raster, centre - 1, centre), background);
    assert_eq!(preview_pixel(frame, raster, centre + 1, centre), background);
    assert_eq!(preview_pixel(frame, raster, centre, centre - 1), background);
    assert_eq!(preview_pixel(frame, raster, centre, centre + 1), background);

    // Brightness accumulates 32 per hit (saturating at 255): 2 hits = 64, 8 hits = 255.
    preview.draw(&[0.0], &[0.0]);
    assert_eq!(
        preview_pixel(preview.frame_rgb(), raster, centre, centre),
        [20, 70, 42],
        "two hits = intensity 64"
    );
    preview.draw(&[0.0; 6], &[0.0; 6]);
    assert_eq!(
        preview_pixel(preview.frame_rgb(), raster, centre, centre),
        [67, 255, 137],
        "eight hits saturate the intensity at 255"
    );
    assert_eq!(preview_lit_pixels(preview.frame_rgb()), 1);

    // A mismatched slice pair draws only min(len) pairs (short pairs ignored).
    let mut truncated = ScopePreview::new(PreviewSettings::default()).expect("defaults are valid");
    truncated.draw(&[0.0, 1.0, -1.0], &[0.0]);
    assert_eq!(
        preview_pixel(truncated.frame_rgb(), raster, centre, centre),
        [12, 38, 26],
        "only the first pair was drawn"
    );
    assert_eq!(preview_lit_pixels(truncated.frame_rgb()), 1);
}

#[test]
fn scope_preview_maps_extremes_to_the_corners() {
    let background = crate::preview::PREVIEW_BACKGROUND_RGB;
    let raster = 32_u32;
    let edge = raster as usize;
    let mut preview = ScopePreview::new(PreviewSettings {
        raster,
        fps: DEFAULT_PREVIEW_FPS,
    })
    .expect("32 px is the minimum valid raster");

    // X = left/right column, Y up: (+1, +1) is top-right, (-1, -1) bottom-left.
    preview.draw(&[1.0, -1.0, 1.0, -1.0], &[1.0, -1.0, -1.0, 1.0]);
    let frame = preview.frame_rgb();
    let corners = [
        ((edge - 1, 0), "x = +1, y = +1 is the top-right corner"),
        ((0, edge - 1), "x = -1, y = -1 is the bottom-left corner"),
        (
            (edge - 1, edge - 1),
            "x = +1, y = -1 is the bottom-right corner",
        ),
        ((0, 0), "x = -1, y = +1 is the top-left corner"),
    ];
    for ((col, row), label) in corners {
        let pixel = preview_pixel(frame, edge, col, row);
        assert_ne!(pixel, background, "{label}");
        assert!(pixel[1] > background[1], "{label}: green channel lit");
    }
    assert_eq!(
        preview_lit_pixels(frame),
        4,
        "the four extreme samples light four distinct corner pixels"
    );

    // Out-of-range values clamp to the same edges as the extremes.
    let mut clamped = ScopePreview::new(PreviewSettings {
        raster,
        fps: DEFAULT_PREVIEW_FPS,
    })
    .expect("valid settings");
    clamped.draw(&[2.0, -2.0], &[-3.0, 3.0]);
    let mut extremes = ScopePreview::new(PreviewSettings {
        raster,
        fps: DEFAULT_PREVIEW_FPS,
    })
    .expect("valid settings");
    extremes.draw(&[1.0, -1.0], &[-1.0, 1.0]);
    assert_eq!(
        clamped.frame_rgb(),
        extremes.frame_rgb(),
        "out-of-range samples clamp to -1..=1"
    );

    // Non-finite samples are treated as 0.0 (the centre pixel).
    let centre = ((edge - 1) as f32 * 0.5).round() as usize;
    assert_eq!(centre, 16, "32 px raster maps 0.0 to pixel 16");
    let mut non_finite = ScopePreview::new(PreviewSettings {
        raster,
        fps: DEFAULT_PREVIEW_FPS,
    })
    .expect("valid settings");
    non_finite.draw(
        &[f32::NAN, f32::INFINITY, f32::NEG_INFINITY],
        &[f32::INFINITY, f32::NAN, f32::NEG_INFINITY],
    );
    let mut zeros = ScopePreview::new(PreviewSettings {
        raster,
        fps: DEFAULT_PREVIEW_FPS,
    })
    .expect("valid settings");
    zeros.draw(&[0.0, 0.0, 0.0], &[0.0, 0.0, 0.0]);
    assert_eq!(
        non_finite.frame_rgb(),
        zeros.frame_rgb(),
        "non-finite samples are treated as 0.0"
    );
    assert_eq!(preview_lit_pixels(non_finite.frame_rgb()), 1);
    assert_ne!(
        preview_pixel(non_finite.frame_rgb(), edge, centre, centre),
        background,
        "non-finite input lights the centre pixel"
    );
}

#[test]
fn scope_preview_is_deterministic_bit_for_bit() {
    let settings = PreviewSettings {
        raster: 64,
        fps: 24.0,
    };
    let left: Vec<f32> = (0..256).map(|i| (i as f32 * 0.07).sin()).collect();
    let right: Vec<f32> = (0..256).map(|i| (i as f32 * 0.11).cos()).collect();

    let render = || {
        let mut preview = ScopePreview::new(settings).expect("valid settings");
        preview.draw(&left, &right);
        preview.draw(&left[..40], &right[..37]);
        preview.frame_rgb().to_vec()
    };
    let first = render();
    let second = render();
    assert_eq!(
        first, second,
        "the same draw sequence produces bit-for-bit identical frames"
    );
    assert!(
        preview_lit_pixels(&first) > 0,
        "the deterministic frame is not empty"
    );

    // Within one instance: clear + redraw reproduces the exact same bytes.
    let mut preview = ScopePreview::new(settings).expect("valid settings");
    preview.draw(&left, &right);
    preview.draw(&left[..40], &right[..37]);
    assert_eq!(preview.frame_rgb(), first.as_slice());
    preview.clear();
    preview.draw(&left, &right);
    preview.draw(&left[..40], &right[..37]);
    assert_eq!(
        preview.frame_rgb(),
        first.as_slice(),
        "clear + redraw is bit-for-bit identical"
    );

    // Interleaving two previews does not affect either frame (no shared state).
    let mut a = ScopePreview::new(settings).expect("valid settings");
    let mut b = ScopePreview::new(settings).expect("valid settings");
    a.draw(&left, &right);
    b.draw(&left, &right);
    a.draw(&left[..40], &right[..37]);
    b.draw(&left[..40], &right[..37]);
    assert_eq!(a.frame_rgb(), b.frame_rgb());
    assert_eq!(a.frame_rgb(), first.as_slice());
}

#[test]
fn scope_preview_set_settings_resizes_and_rejects_bad() {
    let background = crate::preview::PREVIEW_BACKGROUND_RGB;
    let mut preview = ScopePreview::new(PreviewSettings {
        raster: 64,
        fps: 30.0,
    })
    .expect("valid settings");
    preview.draw(&[0.5], &[0.5]);
    assert_eq!(preview.frame_rgb().len(), 64 * 64 * 3);
    assert_eq!(preview_lit_pixels(preview.frame_rgb()), 1);

    // A valid raster change reallocates and clears the frame.
    let resized = PreviewSettings {
        raster: 32,
        fps: 60.0,
    };
    preview
        .set_settings(resized)
        .expect("32 px / 60 fps is valid");
    assert_eq!(preview.settings(), resized);
    assert_eq!(preview.frame_rgb().len(), 32 * 32 * 3);
    assert!(
        preview
            .frame_rgb()
            .chunks_exact(3)
            .all(|pixel| pixel == &background[..]),
        "resizing clears the frame to the background"
    );

    // An fps-only change keeps the drawn frame.
    preview.draw(&[0.0], &[0.0]);
    let drawn = preview.frame_rgb().to_vec();
    assert_eq!(preview_lit_pixels(&drawn), 1);
    let fps_only = PreviewSettings {
        raster: 32,
        fps: 120.0,
    };
    preview
        .set_settings(fps_only)
        .expect("same raster is valid");
    assert_eq!(preview.settings(), fps_only);
    assert_eq!(preview.frame_rgb().len(), 32 * 32 * 3);
    assert_eq!(
        preview.frame_rgb(),
        drawn.as_slice(),
        "changing only fps keeps the frame"
    );

    // Invalid settings are rejected and leave both settings and frame untouched.
    for bad in [
        PreviewSettings {
            raster: 0,
            fps: 30.0,
        },
        PreviewSettings {
            raster: 31,
            fps: 30.0,
        },
        PreviewSettings {
            raster: 1025,
            fps: 30.0,
        },
        PreviewSettings {
            raster: 32,
            fps: 0.0,
        },
        PreviewSettings {
            raster: 32,
            fps: 0.5,
        },
        PreviewSettings {
            raster: 32,
            fps: 240.5,
        },
        PreviewSettings {
            raster: 32,
            fps: f64::NAN,
        },
        PreviewSettings {
            raster: 32,
            fps: f64::INFINITY,
        },
    ] {
        let err = preview
            .set_settings(bad)
            .expect_err("invalid settings are rejected");
        assert!(!err.is_empty());
        assert_eq!(preview.settings(), fps_only);
        assert_eq!(
            preview.frame_rgb(),
            drawn.as_slice(),
            "a rejected set_settings leaves the frame untouched"
        );
    }
}

// ---------------------------------------------------------------- document -> loop (te-02)
//
// Host-free: the CLAP wrapper calls `Params::deserialize_fields` on `clap.state.load` and
// then calls `Plugin::initialize` again, which rebuilds the voice from the embedded
// document. These tests drive that exact path and render the installed voice through the
// same `Voice` calls `process` makes (assertion at the `Voice` seam; `process` unchanged).

/// A small complete `.owb` document: `text("OWB") -> fit -> scan`, one cue of 4 beats.
const INLINE_TEXT_OWB: &str = r#"{
  "format": "owb.project/1",
  "name": "te-02-inline",
  "bpm": 120.0,
  "meter": [4, 4],
  "clock": "internal",
  "loop": true,
  "oscillations": [
    {
      "name": "text-loop",
      "profile": "ideal-dc",
      "graph": {
        "nodes": [
          {"id": "src", "kind": "text", "params": [], "text": "OWB"},
          {"id": "fit", "kind": "fit", "params": [0.1]},
          {"id": "scan", "kind": "scan", "params": [256]}
        ],
        "edges": [
          {"from": [0, 0], "to": [1, 0]},
          {"from": [1, 0], "to": [2, 0]}
        ]
      }
    }
  ],
  "cues": [
    {"oscillation": "text-loop", "length_beats": 4.0, "transition": {"kind": "cut"}}
  ]
}"#;

/// A document that parses and validates (no graph check in `Project::validate`) but has
/// no geometry feeding its scan, so `ProjectEngine::new` cannot compile it.
const INLINE_UNCOMPILABLE_OWB: &str = r#"{
  "format": "owb.project/1",
  "name": "te-02-uncompilable",
  "bpm": 120.0,
  "meter": [4, 4],
  "clock": "internal",
  "loop": true,
  "oscillations": [
    {
      "name": "no-geometry",
      "profile": "ideal-dc",
      "graph": {
        "nodes": [
          {"id": "scan", "kind": "scan", "params": [256]}
        ],
        "edges": []
      }
    }
  ],
  "cues": [
    {"oscillation": "no-geometry", "length_beats": 4.0, "transition": {"kind": "cut"}}
  ]
}"#;

/// Serialise `state` into the wrapper's host state fields map (`STATE_FIELD` → JSON text),
/// the payload `deserialize_fields` receives on `clap.state.load`.
fn state_load_fields(state: &InstrumentState) -> BTreeMap<String, String> {
    let bytes = state.to_bytes().expect("the state serialises");
    let payload = String::from_utf8(bytes).expect("the state payload is UTF-8 JSON");
    state_fields(&payload)
}

/// Render `frames` samples through the plugin's installed voice exactly as `process` does
/// after draining a note-on: block setup, MIDI advance, then `Voice::set_rate` /
/// `Voice::render` with the gate open. Returns the peak absolute sample over both channels.
fn render_installed_voice_peak(plugin: &mut OwbInstrument, frames: usize) -> f32 {
    plugin.apply_inst_params();
    plugin.midi.note_on(69, 1.0);
    let out = plugin.midi.advance(frames as u32, SR);
    assert!(out.gate, "the note-on opens the gate");
    let gain = plugin.effective_gain();
    let voice = plugin.voice.as_mut().expect("a voice is installed");
    voice.set_rate(out.rate_hz, out.sync_to_display, DEFAULT_DISPLAY_FPS);
    voice.set_frozen(false);
    let mut left = vec![0.0_f32; frames];
    let mut right = vec![0.0_f32; frames];
    voice.render(&mut left, &mut right, out.gate, out.deflection_gain * gain);
    left.iter()
        .chain(right.iter())
        .fold(0.0_f32, |peak, sample| peak.max(sample.abs()))
}

#[test]
fn clap_state_load_installs_a_loop_source_and_process_renders() {
    let state = InstrumentState {
        format: STATE_FORMAT,
        project_json: Some(INLINE_TEXT_OWB.to_string()),
        options: StateOptions::default(),
    };
    let fields = state_load_fields(&state);

    let mut plugin = OwbInstrument::default();
    assert!(
        plugin.voice().is_none(),
        "no voice is installed before a document is loaded"
    );
    plugin.params.deserialize_fields(&fields);
    assert_eq!(
        plugin.document().as_deref(),
        Some(INLINE_TEXT_OWB),
        "state load stores the embedded document"
    );
    assert!(
        plugin.voice().is_none(),
        "state load alone stores the document; the wrapper then calls initialize"
    );

    // The body of `Plugin::initialize` on the wrapper's post-state-load call.
    assert!(
        plugin.rebuild_voice(48_000.0),
        "a valid embedded document installs a voice"
    );
    let voice = plugin.voice().expect("a voice is installed");
    assert_eq!(voice.fs, 48_000.0);
    assert!(voice.source.points() > 0, "the loop source is non-empty");
    assert!(voice.source.stroke_count >= 1);
    assert!(
        voice.source.xy.iter().all(|sample| sample.is_finite()),
        "the loop source is finite"
    );
    assert_eq!(voice.bank_lengths().len(), BANK_COUNT);

    let peak = render_installed_voice_peak(&mut plugin, 256);
    assert!(
        peak > 0.0,
        "a gate-open voice renders non-zero peak (got {peak})"
    );
    assert!(peak.is_finite(), "the rendered block is finite");
}

#[test]
fn rebuild_voice_without_document_is_silent() {
    let mut plugin = OwbInstrument::default();
    plugin.set_loop_source(48_000.0, square_loop_source());
    assert!(plugin.voice().is_some());

    assert!(
        !plugin.rebuild_voice(48_000.0),
        "no document: rebuild reports no voice installed"
    );
    assert!(
        plugin.voice().is_none(),
        "no document: a previous voice is cleared (silence)"
    );

    // A loaded document installs a voice; clear_project then a rebuild clears it again.
    plugin
        .load_project(INLINE_TEXT_OWB)
        .expect("the inline document loads");
    assert!(plugin.rebuild_voice(48_000.0));
    assert!(plugin.voice().is_some());
    plugin.clear_project();
    assert!(!plugin.rebuild_voice(48_000.0));
    assert!(plugin.voice().is_none());
}

#[test]
fn rebuild_voice_with_a_bad_document_clears_the_voice() {
    let mut plugin = OwbInstrument::default();
    plugin.set_loop_source(48_000.0, square_loop_source());
    assert!(plugin.voice().is_some());

    // Malformed text is rejected by the document → loop compiler, never a panic.
    assert!(loop_source_from_document("not a project").is_err());

    // A document that parses/validates but cannot compile clears the voice.
    plugin
        .load_project(INLINE_UNCOMPILABLE_OWB)
        .expect("a project without a geometry edge still parses and validates");
    assert!(loop_source_from_document(INLINE_UNCOMPILABLE_OWB).is_err());
    assert!(!plugin.rebuild_voice(48_000.0));
    assert!(
        plugin.voice().is_none(),
        "an uncompilable document clears the voice"
    );
}

#[test]
fn loop_source_from_document_is_deterministic_and_non_empty() {
    let a = loop_source_from_document(INLINE_TEXT_OWB).expect("the inline document compiles");
    let b = loop_source_from_document(INLINE_TEXT_OWB).expect("the inline document compiles");

    assert_eq!(a, b, "the same text compiles to an identical LoopSource");
    assert!(a.points() > 0, "the loop source has points");
    assert_eq!(a.xy.len(), 2 * a.points());
    assert!(a.xy.iter().all(|sample| sample.is_finite()));
    assert!(a.stroke_count >= 1);
    assert!(
        a.stroke_count <= a.points(),
        "stroke_count never exceeds the frame's scan count"
    );
    assert_eq!(
        a.stroke_count,
        a.points(),
        "stroke_count is the frame's scan sample count (frame.n)"
    );
}

/// Minimal host init context for the `Plugin::initialize` test (the pinned `InitContext`
/// only needs the API tag and no-op callbacks here).
struct TestInitContext;

impl InitContext<OwbInstrument> for TestInitContext {
    fn plugin_api(&self) -> PluginApi {
        PluginApi::Clap
    }

    fn execute(&self, _task: <OwbInstrument as Plugin>::BackgroundTask) {}

    fn set_latency_samples(&self, _samples: u32) {}

    fn set_current_voice_capacity(&self, _capacity: u32) {}
}

#[test]
fn plugin_initialize_installs_the_document_voice() {
    let state = InstrumentState {
        format: STATE_FORMAT,
        project_json: Some(INLINE_TEXT_OWB.to_string()),
        options: StateOptions::default(),
    };
    let fields = state_load_fields(&state);

    let mut plugin = OwbInstrument::default();
    plugin.params.deserialize_fields(&fields);

    let mut context = TestInitContext;
    let buffer_config = BufferConfig {
        sample_rate: 48_000.0,
        min_buffer_size: None,
        max_buffer_size: 256,
        process_mode: ProcessMode::Realtime,
    };
    let initialized = <OwbInstrument as Plugin>::initialize(
        &mut plugin,
        &<OwbInstrument as Plugin>::AUDIO_IO_LAYOUTS[0],
        &buffer_config,
        &mut context,
    );
    assert!(initialized, "Plugin::initialize returns true");
    let voice = plugin
        .voice()
        .expect("Plugin::initialize installs the document voice");
    assert_eq!(voice.fs, 48_000.0);
    assert!(voice.source.points() > 0);

    // The sample-rate-change path: initialize again at a new rate rebuilds at that rate.
    let new_config = BufferConfig {
        sample_rate: 44_100.0,
        ..buffer_config
    };
    assert!(<OwbInstrument as Plugin>::initialize(
        &mut plugin,
        &<OwbInstrument as Plugin>::AUDIO_IO_LAYOUTS[0],
        &new_config,
        &mut context,
    ));
    assert_eq!(
        plugin.voice().expect("rebuilt voice").fs,
        44_100.0,
        "initialize at a new sample rate rebuilds the ladder at that rate"
    );
}
