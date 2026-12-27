# Instrument — `owb-instrument` implemented reference

The oscilloscope workbench as a CLAP instrument: the host parameter set, MIDI-to-rate/gate
mapping, the loop-bank voice engine, D4 state, CC-learn, transport options, the real-time
contract and the standalone preview command. The design and decisions (D1–D4, D9, D14) live
in [`live-design.md`](live-design.md) §5; this page records what the code does.

Related pages: [`live.md`](live.md) — the live surfaces implemented reference (`## Stage output
path (D7)`, `## Morph and 3D geometry`, `## tap — audio ring → Tap → AudioBridge →
AudioEvent`, `## Audio tap acceptance`, `## Real-time acceptance`); [`gui.md`](gui.md)
— the desktop surfaces and the GUI acceptance table; [`laptop-test.md`](laptop-test.md) — the
hardware run sheet.

## Crate layout

`crates/owb-instrument` is a `cdylib` + `rlib` workspace member (`publish = false`) built
against `nih_plug` with `default-features = false` (CLAP only). It is pinned to the
`xharl/nih-plug` fork at `41d4866f…` — upstream `de421011…` plus two CLAP-wrapper fixes:
`ext_state_load` reads the state in 64 KiB chunks instead of preallocating the
untrusted 8-byte length prefix (else a malformed state aborts the host), and
`set_state_inner` schedules `rescan(CLAP_PARAM_RESCAN_VALUES)` so the host re-reads the
parameters a state load changed. `owb-show-plug` and `owb-plug` are pinned to the same
revision:

| file | contents |
|---|---|
| `src/lib.rs` | `OwbInstrument` (the `Plugin` / `ClapPlugin` shell, `process`, `Plugin::initialize`), `InstrumentHostParams` (the `Params` object + state hook), the CC-learn tables (`CcShared`, `CcLearnTarget`, `CcOverride`), the voice seam (`set_loop_source`, `clear_loop_source`, `rebuild_voice`, `voice`) and the host-thread accessors; re-exports `loop_source_from_document` from `loop_build` and `PreviewSettings`, `ScopePreview`, `DEFAULT_PREVIEW_FPS`, `DEFAULT_PREVIEW_RASTER` from `preview`. |
| `src/loop_build.rs` | `loop_source_from_document(text)` — compiles the embedded `.owb` document's first frame into a `LoopSource`: `parse_project` → `ProjectEngine::new` → `frame_at(0.0)` (beat 0), `stroke_count = frame.n` (capped at the point count), rejecting malformed/empty frames and non-finite samples. |
| `src/params.rs` | `InstrumentParams` — one field per `registry().host_params_instrument()` entry, in registry order, with `#[id = "…"]` set to the registry id verbatim; helpers `spec`, `float_param`, `int_param`; accessors `gain_linear`, `glide_ms`, `keytrack`, `deflection_scale`, `sync_to_display`; `pitch_mode_syncs_to_display`; `HOST_PARAM_COUNT = 41`. |
| `src/midi.rs` | `MidiState` (notes, gate, velocity, bend, CC cache, glide), `MidiOut`, `rate_hz`, `bend_semitones`, the rate/gain/glide formulas and the CC-mapping constants. |
| `src/voice.rs` | `LoopSource`, `Voice` (loop-length bank ladder, resampler, phase-locked render), `BANK_COUNT = 17`, `DEFAULT_DISPLAY_FPS = 60.0`, `kernel`, `resample_loop`. |
| `src/preview.rs` | The host-free editor preview core (D9): `PreviewSettings` (`raster` 32…=1024 px, `fps` 1.0…=240.0, defaults 256 / 30, `validate`, serde `default` + `deny_unknown_fields`), `ScopePreview` (`new`, `settings`, `set_settings`, `clear`, `draw`, `frame_rgb`), `DEFAULT_PREVIEW_RASTER`, `DEFAULT_PREVIEW_FPS`, `MIN_PREVIEW_*` / `MAX_PREVIEW_*`, `PREVIEW_BACKGROUND_RGB`, `PREVIEW_HIT_BRIGHTNESS`. Editor-thread only: `process` never calls it. |
| `src/state.rs` | `InstrumentState` (`STATE_FORMAT = 1`, `STATE_FIELD = "instrument"`), `StateOptions` (including `preview: PreviewSettings`), `CcBinding`, `validate_cc_bindings`, `TransportMode`, `InstrumentDocument`. Host-free (no `nih_plug` types). |
| `src/tests.rs` | The host-free suite (parameter registry equality, MIDI formulas, voice ladder/render, document → loop compilation and `Plugin::initialize` voice install, state/CC-learn/transport, editor preview settings and rasterizer, allocation guards, block-size invariance). |

**D9 note — editor window deferred.** The `Plugin` impl leaves the pinned trait's editor default
(`None`): there is no in-plugin OS editor window. `preview.rs` is the host-free
editor-thread core a future `Editor` backend wraps (preview settings persist in
`StateOptions.preview` and are never host parameters, D14); today the preview surface is the
standalone `owb scope <file.owb>` (`## Standalone preview` below).

Build and load in a host:

```sh
cargo build -p owb-instrument --release
cp target/release/libowb_instrument.so ~/.clap/owb-instrument.clap
```

The plugin has no audio input ports and one stereo output (`AUDIO_IO_LAYOUTS` in
`OwbInstrument::process`'s `Plugin` impl): **left = X, right = Y**. MIDI input is
`MidiConfig::MidiCCs` (required for CC and pitch bend), MIDI output is `MidiConfig::None`.
The plugin exports one CLAP entry point (`nih_export_clap!(OwbInstrument)`,
`CLAP_ID = "com.owb.owb-instrument"`). The instrument is not silent on load: an embedded
`.owb` document carried in the host state is compiled to a `LoopSource` by
`loop_source_from_document(text)` (`src/loop_build.rs`: `parse_project` →
`ProjectEngine::new` → `frame_at(0.0)` → `LoopSource`, beat 0, `stroke_count` = the frame's
scan sample count `frame.n`, rejecting empty/malformed frames and non-finite samples) and
installed by `OwbInstrument::rebuild_voice(fs)` (reads the document from the shared state
store, installs it via `set_loop_source`, or clears the voice on no/invalid document).
`Plugin::initialize` calls `rebuild_voice(buffer_config.sample_rate as f64)`; the pinned
CLAP wrapper calls `initialize` at activation **and again after `set_state_inner` on every
`clap.state.load`**, which makes a loaded project audible, and a sample-rate change
re-initialises and rebuilds the loop at the new `fs`. With no loop source installed
`process` writes silence (zero-fills both channels).

## Host parameters (41)

`registry().host_params_instrument()` (`crates/owb-params/src/lib.rs`) yields every entry
with `class == ParamClass::Signal && automatable` — **41** parameters: 34 continuous entries
and 7 automatable stepped selectors. `InstrumentParams::default` builds each field from the
registry spec at construction (`spec(id)` in `params.rs`), so labels, ranges, defaults and
units cannot drift from `crates/owb-params/src/table.rs`; only the field name, the `#[id]`
string and the Int/Float choice are literal. The type rule is driven by the registry step:
`step >= 1.0` → `IntParam` with `IntRange::Linear`, otherwise → `FloatParam` with
`FloatRange::Linear`; non-empty units are passed with `.with_unit(spec.unit)`.

| # | id | unit | range | default |
|---|---|---|---|---|
| 1 | `fit.margin` | — | 0…0.5 | 0.08 |
| 2 | `xform.tx` | — | -8…8 | 0 |
| 3 | `xform.ty` | — | -8…8 | 0 |
| 4 | `xform.tz` | — | -8…8 | 0 |
| 5 | `xform.rx` | deg | -3600…3600 | 0 |
| 6 | `xform.ry` | deg | -3600…3600 | 0 |
| 7 | `xform.rz` | deg | -3600…3600 | 0 |
| 8 | `xform.sx` | — | -8…8 | 1 |
| 9 | `xform.sy` | — | -8…8 | 1 |
| 10 | `xform.sz` | — | -8…8 | 1 |
| 11 | `xform.sh_xy` | — | -4…4 | 0 |
| 12 | `xform.sh_xz` | — | -4…4 | 0 |
| 13 | `xform.sh_yz` | — | -4…4 | 0 |
| 14 | `warp.amount` | — | -4…4 | 0 |
| 15 | `resample.max_step` | — | 1e-4…8 | 0.01 |
| 16 | `hatch.spacing` | — | 1e-4…8 | 0.05 |
| 17 | `hatch.angle_deg` | deg | -180…180 | 0 |
| 18 | `select.group` | — | 0…65535 | 0 |
| 19 | `scan.samples` | smp | 0…65536 | 0 |
| 20 | `scan.blank_samples` | smp | 0…64 | 2 |
| 21 | `motion.amp` | — | 0…1 | 0.10 |
| 22 | `motion.period_beats` | beats | 0.05…64 | 2 |
| 23 | `motion.phase` | — | 0…1 | 0 |
| 24 | `motion.loop` | fr | 1…1000 | 120 |
| 25 | `morph.t` | — | 0…1 | 0 |
| 26 | `cam.yaw` | deg | -360…360 | 0 |
| 27 | `cam.pitch` | deg | -89…89 | 0 |
| 28 | `cam.dist` | — | 0.01…100 | 5 |
| 29 | `cam.fov` | deg | 5…150 | 50 |
| 30 | `cam.ortho_h` | — | 0.01…8 | 1 |
| 31 | `inst.gain` | — | 0…1 | 0.8 |
| 32 | `inst.glide` | ms | 0…2000 | 0 |
| 33 | `inst.keytrack` | — | 0…1 | 1 |
| 34 | `inst.deflection` | — | 0…2 | 1 |
| 35 | `motion.preset` | — | stepped, 14 labels (`[0] = "off"`) | 0 |
| 36 | `cam.mode` | — | stepped, 2 (`ortho`, `persp`) | 0 (`ortho`) |
| 37 | `inst.pitch_mode` | — | stepped, 2 (`free`, `frame_locked`) | 0 (`free`) |
| 38 | `warp.axis` | — | stepped, 3 (`x`, `y`, `z`) | 0 (`x`) |
| 39 | `warp.kind` | — | stepped, 4 (`bend`, `twist`, `taper`, `spherize`) | 0 (`bend`) |
| 40 | `scan.order` | — | stepped, 2 (`solve`, `preserve`) | 0 (`solve`) |
| 41 | `scan.budget` | — | stepped, 3 (`length`, `time_weight`, `uniform`) | 0 (`length`) |

Entries 1–34 are `FloatParam` or `IntParam` by the `step >= 1.0` rule (`IntParam`:
`xform.rx`/`ry`/`rz`, `hatch.angle_deg`, `select.group`, `scan.samples`,
`scan.blank_samples`, `motion.loop`, `cam.yaw`, `cam.pitch`, `cam.fov`, `inst.glide`);
entries 35–41 are stepped `IntParam` selectors. Continuous `FloatParam`s carry
`FloatRange::Linear` and the registry unit, but no `.with_step_size` (the registry `step`
quantises Int-vs-Float typing and CC-learn integer snapping only).

**Never host parameters (D14).** Every `ParamClass::Screen` entry is excluded:
`look.exposure`, `look.bloom`, `look.halo`, `look.persistence`, `render.preview_fps`,
`look.kind`, `scan.blanking`, `profile.kind`, `render.raster`. Also excluded are the two
signal entries that are not automatable (`source.height`, `morph.mode`) and the six
`ParamClass::Verb` verbs (`show.scene`, `show.next`, `show.prev`, `show.go`, `show.hold`,
`show.resume`). The registry-side invariants are pinned by the tests
`host_params_equal_the_registry_query`, `no_screen_or_verb_param_is_a_host_param`,
`stepped_and_continuous_params_are_typed`, `every_param_is_typed_by_the_registry_step` and
`plugin_installs_the_instrument_params` (`crates/owb-instrument/src/tests.rs`).

### The `inst.*` parameters

| id | meaning | mapping in the code |
|---|---|---|
| `inst.gain` | linear output gain, 0…1, default 0.8 | `InstrumentParams::gain_linear()` (`0..=1`, non-finite → 0.8) is the output trim; it is **linear**, not dB. Read by `effective_gain()` in `process`. |
| `inst.glide` | portamento time, ms, 0…2000, default 0 | `glide_ms()` → `MidiState::set_glide_ms` each block via `apply_inst_params()`; `MidiState::advance` uses `tau = glide_ms / 1000`. |
| `inst.keytrack` | velocity → deflection keytrack scale, 0…1, default 1 | `keytrack()` → `MidiState.keytrack`; multiplies the linear velocity curve (`velocity * velocity_sensitivity * keytrack`, clamped `0..=1`). |
| `inst.deflection` | deflection scale, 0…2, default 1 | `deflection_scale()` → `MidiState.deflection_scale`; scales the deflection gain (`clamp(base * scale, 0, 2)`). |
| `inst.pitch_mode` | stepped selector `PITCH_MODES = ["free", "frame_locked"]`, default `free` | `sync_to_display()` / `pitch_mode_syncs_to_display(step)`: `0 = "free"` → `false` (D1 default), `1 = "frame_locked"` → `true`; out-of-range → `free`. Copied into `MidiState.sync_to_display` and carried in `MidiOut.sync_to_display`. |

`apply_inst_params()` is called once at block setup in `process`; it also refreshes the
CC-override takeover check (`refresh_cc_takeover`). The tests for this mapping are
`inst_gain_scales_the_output_by_the_registry_default`,
`process_copies_inst_glide_into_the_midi_state`, `inst_keytrack_scales_the_deflection_gain`,
`inst_deflection_scales_the_deflection_gain` and
`inst_pitch_mode_maps_the_registry_step_to_sync_to_display`.

## MIDI: notes, CC, bend, gate, glide

`MidiState` (`crates/owb-instrument/src/midi.rs`) is host-free: `process` drains
`context.next_event()` and maps `NoteOn`, `NoteOff`, `Choke`, `MidiPitchBend` and `MidiCC`
into `note_on`, `note_off`, `choke`, `pitch_bend` and `cc`, then calls
`advance(samples, sample_rate)` once per block.

- **Note → rate.** `rate_hz(note, bend_semitones) = 440 · 2^((note − 69)/12) ·
  2^(bend_semitones/12)`, clamped to `RATE_MIN_HZ = 20.0` … `RATE_MAX_HZ = 2000.0`.
  `bend_semitones(value_01, range) = (clamp(value_01, 0, 1) − 0.5) · 2 · max(range, 0)`;
  the default bend range is `DEFAULT_BEND_RANGE_SEMITONES = 2.0` (value 0.5 = centre).
  CC1 (mod wheel) adds a linear upward trim of 0…`MOD_TRIM_SEMITONES` (+2 semitones) to the
  bend offset. Initial note is `DEFAULT_NOTE = 69` (A4, 440 Hz at centre bend).
- **Velocity → deflection gain.** `clamp(velocity, 0, 1) * velocity_sensitivity * keytrack`
  clamped to `0..=1`, then scaled by `inst.deflection` (`0..=2`) and clamped to `0..=2`
  (`MidiOut.deflection_gain`; `MAX_DEFLECTION_SCALE = 2.0`). A non-finite velocity is 0 and
  behaves as a note-off; the gain is independent of the gate and holds the last velocity.
- **Gate (D2).** `note_on(note, velocity)` opens the gate; `note_off(note)` closes it only
  for the sounding note and only when CC64 is `>= 0.5`; `Choke { note }` closes it for the
  sounding note bypassing sustain; releasing CC64 with no key held closes the gate.
  CC120 / CC123 clear key and gate state. CC values live in a fixed `cc_values: [f32; 128]`
  cache (clamped `0..=1`, non-finite → 0; CC numbers `>= 128` are ignored). With the gate
  closed the voice writes silence and holds its phase (`Voice::render`, `silence_when_gated_off`).
- **Mono legato (D3).** A second note-on while a key is held retargets the rate without
  closing the gate; `note_off` for any note other than the sounding one is ignored.
  Polyphony is the documented additive hook in `voice.rs` (one `Voice` per mono legato
  voice, N voices summed) and is not implemented yet.
- **Glide.** Per block `dt = samples / sample_rate`, `tau = glide_ms / 1000`, and the rate
  moves as `rate += (target − rate) · (1 − exp(−dt / tau))` in f64; `glide_ms <= 0` or a
  non-finite value jumps to the target. The rate snaps to the target once within
  `GLIDE_SNAP_REL · max(|target|, 1.0)`, so the end state is exact and monotone. A zero
  sample count or invalid sample rate leaves the rate unchanged.
- **Pitch-bend / CC tests.** `rate_hz_matches_the_note_formula`,
  `bend_maps_centre_and_full_swing_to_semitones`, `rate_clamps_at_note_and_bend_extremes`,
  `velocity_maps_linearly_to_deflection_gain`, `note_on_and_note_off_drive_the_gate`,
  `mono_legato_retargets_without_dropping_the_gate`, `glide_reaches_the_target_monotonically`,
  `glide_zero_samples_and_invalid_sample_rate_do_not_move`, `cc64_sustain_holds_the_gate`,
  `choke_clears_the_gate_even_under_sustain`,
  `cc1_trims_the_pitch_and_all_notes_off_clears_the_gate`,
  `sync_to_display_defaults_to_free_rate`, `invalid_numeric_inputs_do_not_poison_the_state`,
  `midi_input_is_midi_ccs_for_cc_and_bend`.

## Voice engine

`Voice` (`crates/owb-instrument/src/voice.rs`) traces one compiled closed XY loop at the
note-controlled scan-loop rate: `L = fs / rate_hz` samples per loop, left = X, right = Y.

- **17 loop-length banks** (`BANK_COUNT = 17`, matching the legacy `owb-plug` bank count).
  The ladder runs from `lo = max(stroke_count, 64)` to
  `hi = max(clamp(round(fs / 20), 1, 1 << 16), lo)` samples, log-spaced:
  `len[i] = round(lo * (hi / lo)^(i / 16))` for `i = 0..=16`, with `len[0] = lo` and
  `len[16] = hi`. At 48 kHz with `stroke_count <= 64` the lengths are
  `64, 80, 101, 126, 158, 199, 249, 312, 392, 492, 617, 773, 970, 1216, 1526, 1914, 2400`.
  If `stroke_count` exceeds the 20 Hz ceiling the alias guard raises the top to
  `max(stroke_count, 64)` as well.
- **Windowed-sinc resample.** Each bank is the source loop resampled once in `Voice::new`
  with an 8-tap Blackman-windowed sinc (half-width `R = 4` source samples):
  `h(t, c) = c · sinc(c t) · w(t)` for `|t| < 4`, `0` otherwise,
  `w(x) = 0.42 + 0.5 cos(π x) + 0.08 cos(2π x)`, cutoff `c = min(1, dst_len / src_points)`.
  Taps wrap modulo the source point count (closed loop) and their weights are normalised
  to sum 1; a bank whose length equals the source point count is a verbatim copy. The
  kernel is symmetric (`resample_kernel_is_symmetric`).
- **Render.** Per sample, `Voice::render` reads the two bracketing banks at the current
  `phase` with linear interpolation, blends them by `(L − len[lo]) / (len[hi] − len[lo])`,
  applies `gain` in f64 and writes f32. The phase advances by `rate_hz / fs` and wraps at
  1.0; with `gate == false` it writes silence and does not advance (D2).
- **Frame-locked pitch (D1).** With `sync_to_display == true`, `Voice::set_rate` snaps the
  rate to the nearest `k · fps` inside 20…2000 Hz (`k = clamp(round(rate / fps), k_min,
  k_max)`); free-rate mode uses the rate as is, clamped to 20…2000 Hz. The host shell
  passes `DEFAULT_DISPLAY_FPS = 60.0` (`process` calls
  `voice.set_rate(out.rate_hz, out.sync_to_display, DEFAULT_DISPLAY_FPS)`) because the
  registry has no display-frame-rate host parameter.
- **Loop source seam.** `LoopSource { xy: Vec<f32> /* interleaved x, y */, stroke_count:
  usize }` is supplied from setup through `OwbInstrument::set_loop_source(fs, source)`
  (builds the bank ladder once, off the audio thread, resets phase to 0) and removed with
  `clear_loop_source()`. Until a source is installed `voice()` is `None` and `process`
  zero-fills both channels.
- **Document → loop source (host-reachable install).** `loop_source_from_document(text)`
  (`src/loop_build.rs`) compiles the embedded document's beat-0 frame
  (`parse_project` → `ProjectEngine::new` → `frame_at(0.0)`) into a `LoopSource`: `xy` are
  the frame's interleaved scan samples, `stroke_count = min(frame.n, point count)` (at
  least 1), so the voice ladder never shortens the loop below the geometry's full scan; a
  malformed or empty project, an engine compile/evaluation error, an empty/malformed frame
  or any non-finite sample is rejected with `Err(String)`. It is deterministic (same text →
  identical `LoopSource`). `OwbInstrument::rebuild_voice(fs)` reads the embedded document
  from the shared state store, installs the compiled loop with `set_loop_source` or calls
  `clear_loop_source` when there is no document or it fails to compile, and returns whether
  a voice was installed. `Plugin::initialize` calls
  `rebuild_voice(buffer_config.sample_rate as f64)`; the pinned CLAP wrapper runs
  `initialize` at activation **and again after `set_state_inner` on every
  `clap.state.load`**, so a project loaded through the host state becomes audible, and a
  sample-rate change re-initialises and rebuilds the ladder at the new `fs`. Both run on
  the host thread; `process` stays allocation-free and lock-free.
- **Tests.** `identity_resample_is_exact_when_len_equals_points`,
  `ladder_has_17_banks_log_spaced`, `loop_len_clamps_to_20_and_2000_hz`,
  `loop_len_never_below_stroke_count`, `silence_when_gated_off`,
  `phase_wraps_at_the_loop_length`, `frame_locked_snaps_the_rate_to_k_times_fps`,
  `resample_kernel_is_symmetric`, `render_is_deterministic`, `no_alloc_in_render`,
  `plugin_voice_starts_empty_and_accepts_a_loop_source`.
- **Loop install tests.** `clap_state_load_installs_a_loop_source_and_process_renders`,
  `plugin_initialize_installs_the_document_voice`, `rebuild_voice_without_document_is_silent`,
  `rebuild_voice_with_a_bad_document_clears_the_voice`,
  `loop_source_from_document_is_deterministic_and_non_empty` (`src/tests.rs`). Evidence
  level: host-free — they assert at the `Voice` seam (source installed, `Voice.fs`,
  non-empty bank ladder, non-zero gate-open render) and call the real `Plugin::initialize`
  at 48 kHz and again at 44.1 kHz; a raw-ABI CLAP host run on the release build confirms the
  host path (48 kHz / 256-frame blocks, note-on 69 and `inst.gain` 0.5 after `state.load`:
  peak 0.405 with a loaded document, 0.000 without one).

## State (D4): document, options, presets

`crates/owb-instrument/src/state.rs` holds a host-free payload serialised as JSON under the
`fields` key `"instrument"` (`STATE_FIELD`) by `InstrumentHostParams::serialize_fields` /
`deserialize_fields`; host parameter values themselves travel in nih-plug's own
`PluginState.params` map through `Params::param_map()` (the 41 `ParamPtr`s), not in this
payload.

```text
InstrumentState {
    format: 1,                         // STATE_FORMAT; only 1 is valid
    project_json: "<exact .owb text>" | null,
    options: StateOptions {
        frame_locked: bool,            // save-time mirror of inst.pitch_mode
        preset: null | "name",
        cc_bindings: [ { cc, param_id } ],   // default []
        transport: "freerun" | "followhost",  // default "freerun"
        preview: { raster, fps }       // 256 px / 30 fps defaults; missing/{} = defaults
    }
}
```

- **Embedded document (D4).** The document is stored as **text**, never re-serialised from
  `Project`, so a `.owb` round-trips byte-for-byte through `to_bytes()` / `from_bytes()`.
  `InstrumentDocument` (`load_project_json`, `apply_state`, `clear`, `project_json`,
  `project`, `preset`, `options`, `bind_cc`, `set_cc_bindings`, `transport_mode`) is the
  shared store behind an `Arc<Mutex<…>>`; it is touched only on the host thread.
- **Presets = saved states.** There is no separate preset table or format: a preset is a
  saved `InstrumentState::to_bytes()` payload whose `options.preset` carries the name
  (`InstrumentState::with_preset`). Loading is `InstrumentState::from_bytes` followed by
  `apply_state` / `apply_state_bytes`. The payload is self-contained and relocatable.
- **Malformed state is rejected.** `InstrumentState::from_bytes` rejects non-JSON or
  truncated bytes, missing/unknown/wrong-type `format`, unknown fields
  (`#[serde(deny_unknown_fields)]` on `InstrumentState`, `StateOptions` and `CcBinding`), a
  `project_json` failing `owb_project::parse_project` or `Project::validate`, invalid CC
  bindings (`validate_cc_bindings`) and unknown/non-lowercase `transport` variants. A
  rejected payload leaves the previous document, options and transport mirror untouched;
  a fields map without `"instrument"` is a no-op. Nothing panics on arbitrary input.
- **Params are restored by the host.** `options.frame_locked` is a save-time mirror; the
  authoritative pitch mode is the `inst.pitch_mode` host parameter. nih-plug restores
  `PluginState.params` before `deserialize_fields` runs; the state hook does not write
  parameter values (the pinned API has no public plain-value setter).
- **Preview settings.** `StateOptions.preview` is a `PreviewSettings` (`raster`
  32…=1024 px, `fps` 1.0…=240.0) and travels in the same `"instrument"` payload through
  `state_bytes` / `serialize_fields`; `InstrumentDocument::preview_settings` /
  `set_preview_settings` and `OwbInstrument::preview_settings` /
  `set_preview_settings` read and write it on the host thread (`Err` leaves the previous
  settings untouched). It is validated on every state decode
  (`PreviewSettings::validate`), a malformed preview rejects the whole state with the previous
  state kept, missing `preview` (or a partial `{}` / one-field object) decodes to the defaults
  and unknown fields inside `preview` are rejected. It is a state option, never a host
  parameter (D14); the audio thread never reads it.
- **Tests.** `state_round_trips_a_project_fixture`, `malformed_state_is_rejected`,
  `preset_is_a_state_round_trip`, `options_survive_the_round_trip`,
  `document_load_rejects_garbage_and_keeps_previous`,
  `preview_settings_defaults_and_validation`,
  `preview_settings_ride_the_state_and_round_trip`.

## CC-learn: bind, persist, host takeover

CC-learn maps a 7-bit MIDI CC (`0..=127`) onto one of the 41 host parameters and persists
the binding in `StateOptions.cc_bindings`. The API on `OwbInstrument` is
`begin_cc_learn(param_id)` (arm the next CC for a host-param id; `Err` for unknown or
screen-class ids, previous arming untouched), `cancel_cc_learn()`, `cc_learn_target()`,
`cc_bindings()` and `cc_param_value(param_id)`. The learn flow itself has no in-plugin
control surface yet — the click-to-bind widget belongs to the deferred editor; the code
provides the arm/bind/state layer.

- **Learn.** While armed, the next valid CC in `process` (`on_midi_cc`) binds
  `cc → param_id`, replaces any older binding for that same CC or that parameter id,
  queues the binding for persistence and disarms. The learn event **binds only** — it is
  not also applied as a parameter write.
- **Persistence.** The audio thread records the learned `cc → host_index` in a fixed
  `[AtomicU8; 128]` queue; the next host-thread `cc_bindings()`, `instrument_state()`,
  `state_bytes()` or state save commits it into `InstrumentDocument`. `CcBinding::validate`
  / `validate_cc_bindings` reject `cc > 127`, unknown ids and duplicate `cc` or `param_id`.
  Restoring state republishes the audio-side CC table and discards uncommitted learns.
- **Apply.** A bound `MidiCC { cc, value }` maps the clamped value (`0..=1`, non-finite →
  0) onto the parameter's plain value with the same linear rule as the pin's
  `FloatParam::preview_plain` / `IntParam::preview_plain` (`spec.step >= 1.0` snaps to an
  integer, otherwise linear; e.g. `inst.glide` 0.5 → 1000 ms, `xform.tx` 0.75 → 4.0).
  The value feeds `process` (`inst.gain` through `effective_gain`, the other `inst.*`
  through `apply_inst_params`) and is readable via `cc_param_value`. A CC unchanged since
  its last written value is not re-written (per-CC cache `cc_last_value`).
- **Precedence / host takeover.** When a CC writes a parameter, `on_midi_cc` records the
  host parameter's current normalised value as `host_baseline_norm`. On the next block
  `refresh_cc_takeover` compares the host value with that baseline and drops the override
  when they differ by more than `HOST_TAKEOVER_EPS = 1e-6`: **host automation wins on the
  next host write**. An unchanged CC does not re-write after takeover, so it does not
  fight automation; moving the CC writes again.
- **Pin limitation (override layer).** In the pinned nih-plug (`de42101`)
  `ParamPtr::set_normalized_value` / the `ParamMut` trait are `pub(crate)`; `FloatParam` /
  `IntParam` expose no public value setter. The CC write is therefore carried by the
  plugin-side override layer `cc_overrides: [Option<CcOverride>; 41]` rather than writing
  the host parameter atomics. Consequence: a CC write does not move the host's own
  parameter value or host UI, and a CC-written value is not persisted in
  `PluginState.params` — only the bindings persist (as required). Host takeover is still
  detected through the precomputed `ParamPtr` table (`param_ptrs`, built once from
  `param_map()` in `with_params`) via `unmodulated_normalized_value()`.
- **Realtime.** `process` never calls `param_map()`, locks the document mutex or
  allocates; it uses fixed `[..; 128]` / `[..; 41]` arrays and atomics.
- **Tests.** `cc_learn_binds_the_next_cc_and_persists_in_state`,
  `cc_bindings_survive_a_state_round_trip`, `malformed_cc_bindings_are_rejected`,
  `bound_cc_writes_the_parameter`, `cancel_cc_learn_ignores_the_next_cc`,
  `learn_replaces_an_older_binding_for_the_same_cc`,
  `host_takeover_wins_and_unchanged_cc_is_not_rewritten`.

## Transport options (free-run / follow host)

`TransportMode` (`crates/owb-instrument/src/state.rs`) is a **state option**, not a host
parameter (the 41-param set is unchanged), serialised lowercase as
`"transport": "freerun" | "followhost"` with `#[serde(default)] = FreeRun`.

- **`FreeRun` (default).** The instrument advances the voice phase on every rendered sample
  while the gate is open, independent of the host transport; `process` never reads
  `context.transport()` in this mode and the output is bit-identical to the unfrozen
  behaviour.
- **`FollowHost`.** Only in frame-locked pitch mode (`inst.pitch_mode` = `"frame_locked"`,
  `out.sync_to_display == true`) the host transport is read and the voice is frozen while
  `!context.transport().playing`: `Voice::set_frozen(true)` keeps emitting from the
  current loop position (gate and gain unchanged) without advancing the phase; playing
  again (or free-rate pitch mode) unfreezes. `Voice::new` starts unfrozen and
  `set_frozen(false)` restores the exact unfrozen arithmetic.
- **Storage and mirror.** The persisted source of truth is `StateOptions.transport` on
  `InstrumentDocument`; the audio thread reads a lock-free `Arc<AtomicBool>` mirror
  (`follow_host`, written by `OwbInstrument::set_transport_mode` and both state-restore
  paths, loaded with `Acquire` in `process`). Old payloads without `transport` decode as
  `FreeRun`; unknown modes (`"bogus"`, `"follow_host"`, `"FreeRun"`, numeric) are rejected.
- **Tests.** `follow_host_freezes_the_voice_phase_while_stopped`,
  `freeze_keeps_the_emitted_signal_and_gain`,
  `free_run_mode_is_the_default_and_persists_in_state`,
  `state_with_unknown_transport_mode_is_rejected`,
  `state_without_transport_defaults_to_free_run`.

## Real-time rules

`OwbInstrument::process` (`crates/owb-instrument/src/lib.rs`) is allocation-free,
lock-free and log-free: block setup (`apply_inst_params`), the `context.next_event()` drain
(`on_midi_cc`, `midi.cc`, note/off/choke/bend), `midi.advance`, `effective_gain`, the
transport-mode atomic load, `voice.set_rate` / `set_frozen` / `render` and the silence
branch are fixed-size arithmetic, precomputed tables and atomics. The document mutex and
JSON parsing/serialising are host-thread only.

- **Block-size invariance.** Rendering 8192 samples at 48 kHz gives bit-identical X/Y
  samples and phase whether rendered as one block or as blocks of 64, 128 or 512
  (including a rate change at a block boundary) — `block_size_invariance_64_128_512`.
- **Block-quantised parameter switches.**
  `<OwbInstrument as Plugin>::SAMPLE_ACCURATE_AUTOMATION = false`: `process` reads
  `apply_inst_params()` once at block setup and `effective_gain()` once at the output
  stage, so a host-automation or CC change applies on the next block, never mid-block —
  `param_change_applies_on_the_next_block`.
- **Allocation guards.** `crates/owb-instrument/src/tests.rs` installs a counting
  `#[global_allocator]` (`CountingAlloc` wrapping `System`, thread-local arm flag so the
  parallel suite is not counted, `ALLOC_TEST_LOCK` serialising the two measuring tests).
  `render_does_not_allocate` covers `Voice::render` / `set_rate` at 64/128/512;
  `midi_advance_does_not_allocate` covers `MidiState::advance`, `on_midi_cc` (learn-bind,
  bound write, unbound CC), `apply_inst_params`, `effective_gain` and the armed-learn
  path.
- **Debug safety.** `process` carries `debug_assert!` finiteness checks for the rate,
  target rate, deflection gain, effective gain and voice gain; library code has no
  `unwrap()` on input and no unfinished placeholder code.

## Editor preview core

`crates/owb-instrument/src/preview.rs` is the host-free, `std`-only core a future in-plugin
editor wraps (D9: the editor window itself is deferred, and `owb scope` is the standalone
preview today). It is owned by the editor thread: `process` never calls it, locks it or shares a
buffer with it.

- **`PreviewSettings`** (`StateOptions.preview`, never a host parameter — D14): `raster`
  32…=1024 px and `fps` 1.0…=240.0, defaults `DEFAULT_PREVIEW_RASTER = 256` and
  `DEFAULT_PREVIEW_FPS = 30.0`; `#[serde(default, deny_unknown_fields)]` with an explicit
  `validate()` (a non-finite or out-of-range value is an `Err`). It rides the state payload as
  described under `## State (D4)` above.
- **`ScopePreview`**: a square RGB8 frame (`raster × raster` pixels, `3 · raster · raster`
  bytes, row-major from the top-left, cleared to `PREVIEW_BACKGROUND_RGB = [4, 6, 10]`).
  `draw(left, right)` consumes one stereo block (left = X, right = Y; non-finite → `0.0`,
  clamped to −1…=1), maps `col = round((x + 1)/2 · (raster − 1))` and
  `row = round((1 − y)/2 · (raster − 1))` (Y up: +1 is the top row), adds
  `PREVIEW_HIT_BRIGHTNESS = 32` per hit to a saturating per-pixel intensity `L`, and shades the
  pixel `[bgR + L/4, bgG + L, bgB + L/2]`.
- **Deterministic and allocation-free on the draw path**: no RNG, no clock; `draw`, `clear`
  and `frame_rgb` allocate nothing (`new` allocates; `set_settings` reallocates and clears only
  when `raster` changes, and rejects invalid settings leaving the frame untouched).
- **Tests** (`tests.rs`): `preview_settings_defaults_and_validation`,
  `preview_settings_ride_the_state_and_round_trip`, `scope_preview_frame_size_and_background`,
  `scope_preview_draws_a_centre_point_at_zero_input`,
  `scope_preview_maps_extremes_to_the_corners`, `scope_preview_is_deterministic_bit_for_bit`,
  `scope_preview_set_settings_resizes_and_rejects_bad`.

## Standalone preview: `owb scope`

The standalone preview is the standalone-first decision (D9); the in-plugin editor window is deferred
and its host-free core is `preview.rs` above. The command lives in
`crates/owb-cli/src/cmd/scope.rs` (dispatched from `cmd/mod.rs`); its module doc header records
the same call sequence described here:

```text
owb scope <file.owb> [--fps 30] [--res 512] [--port 8099] [--bind 127.0.0.1]
                     [--seconds S] [--look scope|oracle]
```

- Reads, parses and prepares the `.owb` (import paths resolved against the document's
  directory, as `owb show` does), builds a `ShowRuntime` on the internal clock
  (`ShowClock::Internal`, `transport_start(0.0)`) and advances it by `dt = 1 / fps` per
  frame (`advance_internal(dt)` then `beat_now` / `frame_now`; `position` reports the same
  clock). Frame `k` is rendered at `t = k / fps`; wall time only paces publication, so
  `Preview::next` is deterministic (same project, schedule and flags → identical frames and
  JPEG bytes).
- Each frame is rasterised through the shared `cmd::pipeline` path (`build_sim`,
  `cue_look_at`, `render_frame`, `check_image`, `frame_samples` with
  `Subject::Project`): `--look scope` (default) is the RGB8 photoreal CRT composite,
  `--look oracle` the gray oracle raster encoded as L8; JPEG quality 85, the `owb view`
  encoder settings.
- Routes: `GET /` (bezel page with `<img src="/stream.mjpg">`), `GET /stream.mjpg`
  (`multipart/x-mixed-replace`), `GET /frame.jpg` (latest frame, `200 OK`, `image/jpeg`),
  `404` elsewhere. Defaults: `--fps 30` (accepted 0.1…240), `--res 512` (16…4096),
  `--port 8099` (0 = ephemeral), `--bind 127.0.0.1`, `--seconds` absent = run until
  stopped, `--look scope`.
- `--seconds S` renders `round(S · fps)` frames (at least 1, at most 200 000) and exits 0;
  without it the server runs until stopped. Exit codes: 0 success (`--help`, bounded run),
  2 bad command line (including frame ceiling and bad `--look`), 1 unreadable/malformed/
  invalid `.owb`, render/listen/encode failure. A bad project binds nothing (parsed before
  `TcpListener::bind`).
- No audio device and no `--dry`: the command only serves the picture of the running show
  on the internal clock; MIDI and host clocks are not part of the preview surface.
- **Tests** (`scope.rs`): `scope_defaults_are_30fps_512_and_8099`,
  `scope_bad_arguments_exit_2`, `scope_seconds_past_the_frame_ceiling_is_a_usage_error`,
  `scope_preview_matches_the_show_runtime_and_is_deterministic`,
  `scope_oracle_look_encodes_a_gray_jpeg`,
  `scope_invalid_owb_is_exit_1_and_binds_nothing`,
  `scope_frame_jpg_is_200_image_jpeg`,
  `scope_index_page_has_stream_img_and_the_routes_404`,
  `scope_render_thread_publishes_a_frame_and_stops_at_the_bound`,
  `scope_seconds_run_exits_zero_after_rendering`.

## CI coverage

Ground truth is `.github/workflows/ci.yml` (and `release.yml` for releases):

- The `test` job (`ubuntu-latest`) runs `cargo fmt --all -- --check`, `cargo test
  --workspace`, the `owb-control --features link` tests, `owb selftest`, the `crt_profile`
  harness and a CLI smoke; the `windows` job (`windows-latest`, MSVC) runs `cargo test
  --workspace`, `owb selftest`, `crt_profile` and the CLI smoke on Windows.
  `cargo test --workspace` compiles and runs the `owb-instrument` crate's tests and the
  `owb-cli` `scope.rs` tests on both operating systems, plus the show plugin's real-time
  loopback (`rt_loopback_audio_callback_independent_of_show`, `live.md` §Real-time acceptance) and the `owb-react` tap suite — there is no separate plugin build job and no
  hardware in CI.
- Both the `app-linux` job (`ubuntu-22.04`) and the `windows` job run the GUI crate's unit
  suite (`cd app/src-tauri && cargo test --no-fail-fast`); `app-linux` builds `owb-gui` on
  every run, the `windows` job builds `owb-gui.exe` only on `workflow_dispatch`, and
  `release.yml` builds both on tags (`v*`).
- Docs-only changes (`**.md`, `docs/**`) are ignored by the CI triggers, so a docs-only
  commit does not run the jobs. Real CLAP-host loading, audible output and MIDI hardware
  are not checked anywhere in CI (see the hardware-only list below).

## Instrument acceptance

Acceptance checklist for the instrument and `owb scope`. `ok` = the code or a test backs it;
`gate run` = verified by the project's CI run, not by a docs-only change; `hardware run` = needs
a real CLAP host, audio device or MIDI controller and is kept in the next section.

| Criterion | Status | Evidence |
|---|---|---|
| host parameter set equals `registry().host_params_instrument()` — 41 parameters (34 continuous + 7 stepped), in registry order, ids verbatim | ok | `crates/owb-instrument/src/params.rs` (`InstrumentParams`, `HOST_PARAM_COUNT = 41`, `spec`/`float_param`/`int_param`); tests `host_params_equal_the_registry_query`, `stepped_and_continuous_params_are_typed`, `every_param_is_typed_by_the_registry_step`, `plugin_installs_the_instrument_params`. |
| screen-class ids can never be host params (D14); verbs and non-automatable signal entries excluded | ok | `crates/owb-params/src/table.rs` (`ParamClass::Screen` / `Verb` entries); `no_screen_or_verb_param_is_a_host_param`; `crates/owb-params/src/lib.rs` `Registry::host_params_instrument`. |
| MIDI notes/velocity/CC/bend → scan-loop rate + gate; free-rate default (D1) | ok | `crates/owb-instrument/src/midi.rs` (`rate_hz`, `bend_semitones`, `MidiState`, `MidiOut`), `lib.rs` `MIDI_INPUT = MidiConfig::MidiCCs` and the `context.next_event()` drain; tests `rate_hz_matches_the_note_formula`, `bend_maps_centre_and_full_swing_to_semitones`, `rate_clamps_at_note_and_bend_extremes`, `velocity_maps_linearly_to_deflection_gain`, `midi_input_is_midi_ccs_for_cc_and_bend`, `sync_to_display_defaults_to_free_rate`. |
| gate/note-off → silence (D2), sustain CC64, choke, CC120/123; mono legato (D3); glide | ok | `MidiState::{note_on, note_off, choke, cc, advance}`; tests `note_on_and_note_off_drive_the_gate`, `mono_legato_retargets_without_dropping_the_gate`, `glide_reaches_the_target_monotonically`, `glide_zero_samples_and_invalid_sample_rate_do_not_move`, `cc64_sustain_holds_the_gate`, `choke_clears_the_gate_even_under_sustain`, `cc1_trims_the_pitch_and_all_notes_off_clears_the_gate`, `invalid_numeric_inputs_do_not_poison_the_state`. |
| voice engine: 17 loop-length banks, band-limited resample, stroke-count alias guard, frame-locked snap, gate silence | ok | `crates/owb-instrument/src/voice.rs` (`BANK_COUNT = 17`, `Voice::new`, `set_rate`, `render`, `kernel`, `resample_loop`); tests `identity_resample_is_exact_when_len_equals_points`, `ladder_has_17_banks_log_spaced`, `loop_len_clamps_to_20_and_2000_hz`, `loop_len_never_below_stroke_count`, `silence_when_gated_off`, `phase_wraps_at_the_loop_length`, `frame_locked_snaps_the_rate_to_k_times_fps`, `resample_kernel_is_symmetric`, `render_is_deterministic`, `no_alloc_in_render`. |
| `inst.*` params wired: gain (linear), glide, keytrack, deflection, pitch_mode | ok | `params.rs` accessors (`gain_linear`, `glide_ms`, `keytrack`, `deflection_scale`, `sync_to_display`, `pitch_mode_syncs_to_display`), `lib.rs` `apply_inst_params` / `effective_gain`; tests `inst_gain_scales_the_output_by_the_registry_default`, `process_copies_inst_glide_into_the_midi_state`, `inst_keytrack_scales_the_deflection_gain`, `inst_deflection_scales_the_deflection_gain`, `inst_pitch_mode_maps_the_registry_step_to_sync_to_display`. |
| state (D4): embedded `.owb` document text + options, presets = saved states, round-trip across instances, malformed rejected | ok | `crates/owb-instrument/src/state.rs` (`InstrumentState`, `StateOptions`, `InstrumentDocument`, `STATE_FORMAT`, `STATE_FIELD`), `lib.rs` `InstrumentHostParams::{serialize_state, deserialize_state}`; tests `state_round_trips_a_project_fixture`, `malformed_state_is_rejected`, `preset_is_a_state_round_trip`, `options_survive_the_round_trip`, `document_load_rejects_garbage_and_keeps_previous`. |
| embedded document compiled to a loop source on `initialize` (host-reachable load, not silent) | ok | `crates/owb-instrument/src/loop_build.rs` `loop_source_from_document`, `lib.rs` `rebuild_voice`, `Plugin::initialize`; tests `clap_state_load_installs_a_loop_source_and_process_renders`, `plugin_initialize_installs_the_document_voice`, `rebuild_voice_without_document_is_silent`, `rebuild_voice_with_a_bad_document_clears_the_voice`, `loop_source_from_document_is_deterministic_and_non_empty`. Host-free evidence at the `Voice` seam, through a real `Plugin::initialize`, and by a raw-ABI CLAP host run (peak 0.405 with a loaded document, 0.000 without one). |
| CC-learn: arm/bind, bindings in state, unchanged-CC suppression, host-automation takeover | ok | `lib.rs` `begin_cc_learn`, `cancel_cc_learn`, `cc_learn_target`, `cc_bindings`, `cc_param_value`, `on_midi_cc`, `refresh_cc_takeover`; `state.rs` `CcBinding`, `validate_cc_bindings`; tests `cc_learn_binds_the_next_cc_and_persists_in_state`, `cc_bindings_survive_a_state_round_trip`, `malformed_cc_bindings_are_rejected`, `bound_cc_writes_the_parameter`, `cancel_cc_learn_ignores_the_next_cc`, `learn_replaces_an_older_binding_for_the_same_cc`, `host_takeover_wins_and_unchanged_cc_is_not_rewritten`. |
| CC write reaches the host parameter atomics (pinned nih-plug `set_normalized_value`) | not wired | Pin limitation: `ParamPtr::set_normalized_value` / `ParamMut` are `pub(crate)` in `de42101`; the write is carried by the plugin-side `cc_overrides` layer, so the host UI does not move and CC values are not in `PluginState.params` (only bindings persist). Documented under CC-learn above. |
| in-plugin click-to-bind control surface | not wired | The arm/bind API exists (`begin_cc_learn`); the editor UI is deferred (D9). |
| real-time: no alloc/lock/log in `process`; block-size invariance 64/128/512; block-quantised params | ok | `lib.rs` `OwbInstrument::process` and `SAMPLE_ACCURATE_AUTOMATION = false`; `tests.rs` `CountingAlloc` / `AllocMeasure`, tests `render_does_not_allocate`, `midi_advance_does_not_allocate`, `block_size_invariance_64_128_512`, `param_change_applies_on_the_next_block`. |
| standalone preview `owb scope <file.owb>` over HTTP MJPEG, driven by the live show runtime on the internal clock | ok | `crates/owb-cli/src/cmd/scope.rs` (`Args`, `parse_args`, `Preview::{new, next}`, `spawn_render`, `execute`, `serve`), `cmd/mod.rs` dispatch; tests `scope_defaults_are_30fps_512_and_8099`, `scope_preview_matches_the_show_runtime_and_is_deterministic`, `scope_oracle_look_encodes_a_gray_jpeg`, `scope_invalid_owb_is_exit_1_and_binds_nothing`, `scope_frame_jpg_is_200_image_jpeg`, `scope_index_page_has_stream_img_and_the_routes_404`, `scope_render_thread_publishes_a_frame_and_stops_at_the_bound`, `scope_seconds_run_exits_zero_after_rendering`, `scope_bad_arguments_exit_2`, `scope_seconds_past_the_frame_ceiling_is_a_usage_error`. |
| transport options: `FreeRun` default / `FollowHost` frame-locked freeze while the host transport is stopped; persisted in state | ok | `state.rs` `TransportMode`, `StateOptions.transport`; `lib.rs` `transport_mode`, `set_transport_mode`, `process` freeze match; `voice.rs` `set_frozen` / `is_frozen` / `phase`; tests `follow_host_freezes_the_voice_phase_while_stopped`, `freeze_keeps_the_emitted_signal_and_gain`, `free_run_mode_is_the_default_and_persists_in_state`, `state_with_unknown_transport_mode_is_rejected`, `state_without_transport_defaults_to_free_run`. |
| docs reference, CHANGELOG lines, CI wiring on Linux + Windows | ok | This page, `CHANGELOG.md` `[Unreleased]` instrument lines, `.github/workflows/ci.yml` workspace tests on ubuntu and windows. |
| workspace tests and fmt green with the instrument and `owb scope` included | gate run | CI runs `cargo fmt --all -- --check` and `cargo test --workspace` on both ubuntu and windows (`ci.yml`). Docs-only changes are skipped by the CI path filter, so this markdown alone does not trigger a run. |

## Hardware-only acceptance

Everything below needs a real machine, a real host or real hardware; none of it runs in CI
and none of it is claimed by the table above. These are the manual hardware checks:

- [ ] **Real CLAP host load** — `libowb_instrument.so` (Linux) / the Windows DLL renamed to
  `.clap` is scanned and loads as an instrument with no audio inputs, a stereo output and
  the 41 host parameters visible (`com.owb.owb-instrument`).
- [ ] **Audible output (ALSA / WASAPI)** — a note opens the gate and produces
  audible XY deflection at the expected pitch through the host's audio backend; note-off
  falls silent; `inst.gain` changes loudness without moving the picture size.
- [ ] **Real MIDI controller** — note on/off, velocity, pitch bend and CC from a physical
  controller drive rate/gate; CC-learn arms from the plugin and the next controller CC
  binds and persists across state save/reload.
- [ ] **DAW automation + host transport follow** — host parameter automation writes and
  takes over from CC values; host transport start/stop freezes and resumes the voice in
  `FollowHost` + frame-locked mode; plugin state (embedded `.owb`, options, bindings,
  transport mode) round-trips in a real host session.
- [ ] **Standalone preview in a browser** — `owb scope showcase.owb` serves the MJPEG page,
  `/frame.jpg` and the stream at `--fps`/`--res` on the LAN with `--bind 0.0.0.0`.

## Known limits

- The in-plugin editor window is deferred (D9): the host-free editor preview core
  (`PreviewSettings`, `ScopePreview`) is in `preview.rs` and persists in `StateOptions.preview`;
  the standalone `owb scope` preview is the preview surface today.
- CC-learn writes live in the plugin-side override layer until a public parameter setter
  exists in the pinned nih-plug; host UI does not show CC-written values.
- One `Voice` is one mono legato voice; polyphony is the additive hook documented in
  `voice.rs`, not yet implemented.
- `process` passes `DEFAULT_DISPLAY_FPS = 60.0` to `Voice::set_rate`; the host shell has no
  display-frame-rate parameter.
- The embedded-document loop install is covered host-free, through a real
  `Plugin::initialize` call and by a raw-ABI CLAP host run (peak 0.405 with a loaded
  document, 0.000 without one).
- **Host automation is effective for five host parameters only.** `apply_inst_params` reads
  `inst.glide`, `inst.keytrack`, `inst.deflection` and `inst.pitch_mode` in `process`, and
  `effective_gain` reads `inst.gain`; the other 36 host parameters are baked into the
  `Voice` bank ladder when the document is installed (`rebuild_voice`) and only change on
  the next `initialize` / state load. An automation lane on any other id (e.g. `xform.rz`,
  `motion.amp`, `cam.dist`, `cam.mode`) is inert in a DAW today — the one-pipeline rework
  (`docs/plugin-design.md` §5) is what makes all 41 live.
- **The instrument is not the timeline renderer.** The embedded document is compiled to its
  beat-0 frame (`loop_source_from_document` → `frame_at(0.0)`) and played at the
  MIDI-note rate: a DAW instrument bounce cannot be compared frame-for-frame with
  `owb project render` — that oracle applies to the Mix / timeline path only.
