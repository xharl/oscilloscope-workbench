# Live surfaces — implemented reference

Implementation notes for the live program (`owb-project` / `owb-cli`). The design and the
open decisions live in [`live-design.md`](live-design.md); this page records what the code
does today.

## Stage output path (D7)

Stage is an extra target of the preview worker. The preview thread sends
`[u32 header_len][header JSON][RGBA8]` frames (`surface` `rack` or `project`, or the Stage
request built from the current surface); `preview-worker.js` registers one `OffscreenCanvas`
per target (`rack`, `project`, `stage`), draws newest-wins once per animation frame and posts
`{type:'drawn', frame, drawMs, targets}` back. The Stage surface is the plate ground
`#stageView` with the 590×602 `#stageTube`, the 512×512 `#stageScreen`/`#stageCanvas` and the
`#stageHud` / `#stageTag` / `#stageHint` / `#stageErr` overlays; entering Stage registers the
`stage` target (the request carries `['project','stage']` from SEQ or `['rack','stage']` from
Rack), and the canvas is contain-fitted in the glass.

**NDI output (issue #28)** is the one video route out of the app. The preview request carries
`stage: true` while the Stage view is up; after the webview send, the preview thread hands the
same RGBA8 frame (width, height, preview fps) to `owb_video_out::StageOut`, which sends it as
an NDI 6 frame (RGBA, rate = the preview fps) when the app was built with the `ndi` feature and
the Settings **OUTPUT** toggle is on. The crate has no video dependency with the feature off —
the call is a no-op and the transport is byte-identical — and the optional `grafton-ndi`
dependency loads the NDI runtime dynamically (no SDK at build time; Rust 1.88 for that feature
build). A missing runtime or refused sender is reported through `video_out_status` (`error`),
never fatal; the sender name is `videoOutName` (default `OWB Stage`). Output stops when the
Stage view exits (the snapshot's `stage` flag flips off). Spout and recording remain out of
scope.

## Morph and 3D geometry

### 3D transform and camera

- **`transform` node** — params are `[tx, ty, rot_deg, sx, sy, tz, rx, ry, sz, sh_xy,
  sh_xz, sh_yz]` (registry ids `xform.tx`, `xform.ty`, `xform.rz` for `rot_deg`,
  `xform.sx`, `xform.sy`, `xform.tz`, `xform.rx`, `xform.ry`, `xform.sz`, `xform.sh_xy`,
  `xform.sh_xz`, `xform.sh_yz`). The matrix is `T · Rz · Ry · Rx · Sh · S` on 3D points
  (`owb_geom::transform`); `sx`/`sy`/`sz` are signed −8…8, so a negative scale mirrors.
  The five legacy params keep their indices and render bit-identically.
- **`project` node** (`project`, Geo → Geo) — the camera. Params: `mode` (0 ortho,
  1 persp; `cam.mode`), `ortho_h` (`cam.ortho_h`), `fov` (`cam.fov`), `yaw` (`cam.yaw`),
  `pitch` (`cam.pitch`), `dist` (`cam.dist`), `target_x/y/z`, `use_raw`, `eye_x/y/z`,
  `up_x/y/z`. An identity camera (`ortho`, `ortho_h = 1`, zero yaw/pitch, `dist = 5`,
  zero target) reproduces `Camera::ortho_default()` bit for bit.
- **`Oscillation.camera`** (`Option<OscCamera>`) — the oscillation-level default camera
  with fields `mode` (`ortho` / `persp`), `ortho_h`, `fov`, `yaw`, `pitch`, `dist`,
  `target_x/y/z`, same ranges and defaults as the `project` node's `cam.*` params. The
  engine injects a `project` node before the scan only when the graph has **no `project`
  node** of its own and the camera is non-identity; a graph's own `project` node wins, and
  an absent or identity camera leaves the graph untouched.
- **`ParamTarget`** (`owb-project` `targets.rs`) is the one registry-id → node/slot map:
  `xform.*` uses the engine transform rule (`xform` node if it is a `transform`, else last
  `transform` in graph order); `warp.*` uses the first warp node; `cam.*`, `fit.*`,
  `scan.*`, `morph.t` resolve against the first node of their kind. Values are clamped
  through `owb_params::resolve`.

### Oscillation morph

`Oscillation.morph` is an optional `OscMorph` block:

| field | type | meaning |
|---|---|---|
| `mode` | `OscMorphMode`: `pair` / `auto` / `single` (default `auto`) | correspondence solver (`owb_geom::morph::MorphMode`) |
| `t` | `f64`, clamped to `0..=1` (default `0`) | static morph amount |
| `target` | `OscMorphTarget` tagged by `kind` | shape B |
| `sweep` | optional `OscMorphSweep { from, to, ease }` | built-in track driving `t` |
| `t_override` | runtime only, `#[serde(skip)]` | explicit override, never serialised |

- **`target`** is either
  - `{ "kind": "variant", "fit": { … }, "xform": { … }, "warp": { … }, "cam": { … } }` —
    a map of registry-id → value overrides per group (`fit.*`, `xform.*`, `warp.*`,
    `cam.*`); all four groups may be absent or empty (B equals A, a no-op morph). The
    `fit` / `xform` / `warp` groups rewrite a clone of the graph to build B; `cam` is not
    a graph write — the engine interpolates the project node's camera toward those values
    per frame by `t`, with exact base at `t <= 0` and exact target at `t >= 1`.
  - `{ "kind": "oscillation", "name": "<other>" }` — shape B is another oscillation's
    pre-camera geometry (with that oscillation's own motion at the local beat). The name
    must exist and must not be the oscillation itself (`Project::validate`).
- **Scenes keep sibling oscillations.** A scene's oscillation may carry a local morph whose
  target is another oscillation of the same project. Launching the scene compiles a
  sub-project that keeps the project's full oscillation table — siblings stay untouched and
  only the scene's own entry gets the scene's params, look and motion applied — while
  playing only the scene's single cue (scenes, triggers and other cues are cleared). A
  morph target naming no oscillation in the project still fails to compile, and a scene
  whose oscillation has no morph renders the same frames, sample for sample, as a
  single-oscillation sub-project. Tests (`crates/owb-project/src/show.rs`):
  `scene_launch_with_cross_oscillation_morph_target_renders`,
  `scene_engine_keeps_siblings_only_its_own_cue_and_applies_scene_state`,
  `scene_with_unknown_morph_target_still_errors`,
  `scene_without_morph_is_byte_identical_to_single_oscillation_sub_project`.
- **`sweep { from, to, ease }`** — `from` defaults to `0`, `to` to `1`, `ease` to `linear`
  (`linear` / `in` / `out` / `in_out`). With a sweep, `t_eff = lerp(from, to,
  ease(clamp(local_beat / span_beats, 0, 1)))`; `span_beats` is the playing cue's
  `length_beats` (a direct call without cue context falls back to the oscillation's first
  cue length, then `1.0`).
- **`t` precedence** (`OscMorph::t_at`): explicit runtime override `t_override` (clamped
  through the `morph.t` registry spec; set by `OscMorph::set_t_override` or CLI
  `--param morph.t=`) **>** `sweep` evaluated at local beat / span (the built-in track for
  `morph.t`) **>** static `t`. `t_override` is not a document field: it is never written
  and a `.osc` deserialises it to `None`.
- **Endpoints** — `t = 0` returns A's pre-camera geometry (the source frame, byte-identical
  to no morph); `t = 1` returns B's geometry exactly (`MorphPlan::eval(1)` is not used at
  the endpoint). A local morph's correspondence is cached in its own slot, keyed on `mode`
  plus both sides' topology and solved from the canonical pose (both sides at local beat 0);
  the plan geometry is re-fitted per pose — counted by
  `ProjectEngine::morph_plan_builds()`, the correspondence solves by
  `ProjectEngine::morph_correspondence_solves()` (issue #42).
- The correspondence itself is 3D: `owb_geom::morph::procrustes` takes the planar 2D
  closed form when both sides are coplanar (`z` constant, bit-identical goldens) and
  Horn's unit-quaternion 3D similarity otherwise, so a reflection is never fitted.
- A cross-cue `TransitionKind::Morph` still works as before and composes **after** each
  side's local morph: each side is read as its local-morphed pre-camera geometry,
  projected with its own camera, then interpolated.

### Engine order

The per-oscillation chain is **fit → transform → warp → local morph → camera → scan**.
`CompiledOsc` records `pre_cam_id`: the node feeding the scan's geometry **before** the
camera — when the scan's geometry node is a `project` node, `pre_cam_id` is the node
feeding that `project` node; otherwise it is the scan's geometry node. `pre_cam_id` is the
geometry the local morph interpolates and is evaluated with the side's motion at its local
beat. The camera is derived from the `project` node's resolved params (`camera_base`), and
a variant `cam` group interpolates only its overridden `cam.*` slots per frame.

### Motion

- **`MotionSpec`** (`owb_project::motion`) — `{ preset, period_beats, amp, phase, loop,
  tracks }` (the Rust field is `loop_`; `loop` is written only when it is `false` — the
  default `true` is omitted). It is the `.osc` `motion` block, the `.owb` scene `motion`
  override and the `Oscillation.motion` field (`OSC_FORMAT` unchanged — the field kept its
  name, its type is the spec). Presets:
  `off`, `sway`, `spin_x`, `spin_y`, `spin_z`, `tumble`, `orbit`, `bob`, `pulse`, `roll`,
  `flip_x`, `flip_y`, `wobble`, `custom`. `preset_tracks(preset, amp, period_beats,
  phase)` expands a preset into `MotionTrack` rows (all `TrackMode::Add`, `offset: 0`):
  - oscillating presets use a sine LFO; `sway` writes `xform.rz` 90°·amp, `xform.ty`
    0.18·amp, `xform.sy` 0.4·amp; `orbit` writes `xform.tx` / `xform.ty` 0.35 with a
    quarter-period phase offset; `pulse` writes `xform.sx` / `xform.sy` 0.4·amp;
  - one-turn ramps use a saw LFO as the wrapped phase fraction `frac(local_beat /
    period_beats + phase)`: `spin_x/y/z` 360° per period, `tumble` X + Z (Z phase + 0.25),
    `roll` Z 360° every 4 beats, `flip_x` / `flip_y` in `Set` mode with amount −2.0.
- **Tracks** reuse `owb_control::modulate`: `MotionTrack { target, source, amount, offset,
  period_beats, phase, mode }` with `TrackSource::{Lfo, Keyframes, Envelope}` and
  `TrackMode::{Add, Set}` (`Add`: `base + amount * source`; `Set`: `offset + amount *
  source`). Every value is a pure `f64` function of `local_beat` at position
  `local_beat / period_beats + phase` — no clock, no RNG. `eval_tracks` evaluates a list
  in order; `transform_params` returns the 12-slot transform vector; `parameter_writes`
  returns `(registry_id, value, mode)` rows.
- **Track serialisation** — a `TrackSource` is tagged by `kind`: `lfo` (`shape`, `rate_hz`,
  `depth`, `offset`, `phase`), `keyframes` (`points: [{ t, value, ease }]` — the sorted
  points read back through `Keyframes::points`, `ease` `linear`/`smooth`/`hold`), `envelope`
  (`attack_s`, `decay_s`, `amount`, `t0`). A keyframe track therefore round-trips exactly: a
  saved `.osc` re-opens as the curve it rendered (`osc_custom_motion_tracks_round_trip_…`
  pins parse → serialise byte-identity and the evaluated values).
- **Legacy motion** — a legacy document's `{"mode": "sway" | "spin" | "pulse" | "off"}`
  block maps to the canonical preset on read (`MotionSpec::from_legacy`: `spin → spin_z`);
  `OscMotion` / `MotionMode` remain as the legacy four-mode type behind the bit-identical
  `sway` / `spin_z` / `pulse` formulas in `transform_params`, and the app keeps the legacy
  four-mode spelling in `MotionInfo.mode`. New documents never write `mode`.
- **Engine writes** — `apply_motion_to_plan` resolves every write id through
  `targets::target_for` into a `ParamTarget` and writes the node slot through
  `plan.set_params` (clamped by `owb_params::resolve`, defaults padded from the module
  descriptor); transform rows are emitted as absolute `Set` writes for all 12 `xform.*`
  ids from `transform_params`, so motion off restores the base transform. Writes are
  batched per node and skipped when unchanged. `motion.*` ids resolve to
  `ParamTarget::Motion` (scene-state fields, not graph params); the engine folds
  `motion.amp` / `motion.period_beats` / `motion.phase` into the scene's `MotionSpec`,
  selects the `MOTION_PRESETS` bundle by rounded index for `motion.preset` and carries the
  resulting `MotionSpec` (preset or `custom` tracks) into the frame, while `motion.loop`
  stays a preview loop length (frames) with no effect on a scanned frame.
- **Custom tracks at the edges** — the Rack carries them in `RackRequest.motion_tracks`
  (read only when the resolved preset is `custom`; `rack_graph` Rule 3 evaluates them
  instead of a bundle), the preview/`RenderRequest` in `motion_tracks`, and the app's
  `motion_preset_tracks` command exposes `preset_tracks` for the GUI sheet's read-only
  preset list and its `Copy to custom`. On the preview/render engine the effective `custom`
  bundle is part of the animation key (`Engine::last_anim`, issue #67): an edited list
  rewinds and replays `0..frame` like a motion parameter change, so Apply on a held frame
  redraws it; built-in presets key `None` because their bundle is a pure function of the
  motion request fields.

### CLI `--param id=value`

`render`, `project render`, `osc render` and `show` accept repeatable
`--param <registry-id>=<value>` (and the inline `--param=<id>=<value>` form), applied in
the order given before the engine/session is built:

- Graph ids (`xform.*`, `warp.*`, `cam.*`, `fit.*`, `scan.*`, …) write through
  `owb_project::targets::write` on `project render` / `osc render` / `show`.
- `morph.t` on an oscillation carrying `Oscillation.morph` sets the clamped runtime
  `t_override` (no graph write; a morph-less oscillation falls through to the graph path).
  In `project render` / `show`, if any oscillation has a `morph`, every morph-bearing one
  gets the override and the others are skipped.
- `motion.amp`, `motion.period_beats`, `motion.phase` clamp to the registry ranges and
  write the oscillation's `MotionSpec`; `motion.preset` selects the `MOTION_PRESETS`
  preset by rounded index (`custom` keeps the document's own `tracks`). `motion.loop` is
  recognised but exits 2: it is a preview loop length, not a document field.
- `render` has no graph document and maps only its direct pipeline:
  `source.height`, `fit.margin`, `scan.order`, `scan.budget`, `scan.blank_samples`,
  `scan.blanking`, `scan.samples`; other ids exit 2 `not a render parameter`.
- Unknown ids, malformed pairs, non-numeric and non-finite values exit 2 with a message
  naming the id.
- Effective clamped values are echoed in the one-line run summary as `, param
  <id>=<value>` per override, in order. `show` also prepends each override to the JSONL
  control log as a `ControlEvent`-shaped line with `source: "cli"`, `address: "--param"`,
  `action: "param"`, `quantise: "now"`, `target: <id>` and `row =
  project.triggers.len() + index`.

## tap — live music input → `Tap` → `AudioBridge` → `AudioEvent` / `TapModulator`

The audio tap lives in `owb-react` and is plain data: no threads, no clock, no RNG, no I/O,
no `unsafe`. The live runs feed it the **live music input — channel B / the music bed,
pre-mix** — never the post-mix frame: a tap on the output would include the generated shape
and modulate itself.

- **`Tap`** (`crates/owb-react/src/tap.rs`): `Tap::new(sample_rate, settings)` then
  `push_samples(interleaved, channels)` per block (any chunking: the frame grid and the
  filter state are continuous across calls). One `TapFrame` per video frame
  (`frame_len = round(fs / frame_rate)` samples; 800 samples at 48 kHz / 60 fps): broadband
  level and peak, low/mid/high band RMS, positive band-energy flux **per band**
  (`low_flux`, `mid_flux`, `high_flux`) and their sum `flux`, an onset flag, a tempo
  estimate and a beat phase. The tap emits one frame per `frame_len` samples, so a feature
  measured in a frame reaches the bridge **one visual frame** after the sample, plus the
  tap's documented ±1-frame onset quantisation; the bridge maps a frame synchronously and
  adds no latency of its own. When the action lands is the row's `quantise` (`scene` rows
  default to the next bar). Only the trailing partial analysis frame (< `frame_len`
  samples) is held and never emitted.
- **Bridge → events** (`crates/owb-react/src/bridge.rs`): `AudioBridge::events(&frame)`
  returns the **eight** `AudioEvent`s of one frame in fixed order: `Onset` full band
  (`band: None`, clamped `flux`), the four `Level` events (full, low, mid, high, with the
  hysteresis dead-band), then the three band-scoped `Onset` events (`band: Some(Low|Mid|
  High)`, the clamped per-band flux). `Session::on_audio` / `ShowRuntime::on_audio` match
  them against the project's `TriggerOn::Audio` rows at the row's quantise: full-band and
  band-scoped onset rows both fire, level rows cover the full band and the three bands.
- **Tap values as modulator sources** (`crates/owb-project/src/tap_mod.rs`):
  `TapFeature`, `TapModulator`, `modulated_value`, `validate_tap_modulators`. The
  modulators live in the document so a designed mapping survives save/load: the project's
  `tap_modulators` in `.owb` (`Project::tap_modulators`) for the live show, and the
  oscillation's `tap_modulators` in `.osc` (`Oscillation::tap_modulators`) for the Rack.
  `Session::new` installs the document's list (`Session::{set_tap_modulators, tap_modulators,
  latch_tap}`; `ShowRuntime` delegates to the session); each tap frame is latched once into
  the parameter store's `Layer::Track` through `Session::set_track_param`, so a higher layer
  still wins and a released layer hands the id back. Tap frames are the lock boundary: a
  modulated parameter changes only when a new frame is latched, never mid-frame.
- **The picture follows the latch.** `Session::frame_now` folds the store's non-base layers
  (`layer::live_param_overrides`, resolved through `Base < Track < Automation < Trigger <
  Manual`) into the engine (`ProjectEngine::apply_param_overrides`): each id is written into
  the node slot its registry target names and released back to the authored value when the
  layer lets go (a modulated transform slot also updates `Transform::base` so motion's
  absolute `set` writes carry it). A trigger `param` row or a latched tap modulator
  therefore drives the scanned X/Y signal — not just the store's readouts — on the timeline
  and in a launched scene (`ShowRuntime::scene_frame`). In the Rack play thread the same
  idea applies over the request's registry values (`RackRunner::tap_values`), under the CC
  automation layer.
- **The live pump** (`crates/owb-react/src/pump.rs`): `TapPump` couples `Tap` + `AudioBridge`
  + `Session`. `TapPump::for_frames(fs, n)` sets `frame_rate = fs / n` so one tap frame is
  exactly one video frame; `push(session, slice, channels, quantise)` feeds one frame's
  music slice and, for every completed tap frame, latches the modulators once and delivers
  the eight events to `Session::on_audio`. `deliver` is the replay path (frames from
  `replay_wav`). Every live run calls it on its one clock, before the frame renders, on the
  pre-mix music input:
  - **CLI `owb project play --music <wav>`**: frame `k`'s bed slice `k·n .. k·n+n` is pushed
    before frame `k` renders (`dry` and device runs); the summary gains `, tap N frames, M
    audio fire(s)` and the header names the tap input. Without `--music` there is no live
    music input and the tap is idle.
  - **GUI live session** (`LiveRunner`): the same `TapPump` on `options.music` (the bed),
    pushed in `turn()` before `session.frame_now`.
  - **Rack play thread** (`RackRunner`): the channel-B source (a file bed slice or a
    capture-stream read) is tapped pre-mix; `RackRequest::tap_modulators` (the `.osc`'s
    list, carried by the webview) is latched into the request's registry values each tap
    frame, and the preview draws the play thread's frame while a bed with modulators plays.
  - **`owb show --dry --tap <wav>`**: the replay WAV is the music input; each tap frame is
    latched (`ShowRuntime::latch_tap`) before `ShowRuntime::frame_now` and its events go to
    `on_audio`. The tap never reads the rendered frame.
- **Determinism.** No threads, clock, RNG or I/O in the tap/pump: the same music blocks in
  the same order give the same frames, latched values and fired rows; a live run and a
  replay of the same music drive the same picture.

## Audio tap acceptance

Acceptance checklist for the audio tap (`owb-react`, the live runs and `owb show --tap`).
`ok` = the code or a test backs it; `not wired` = the code does not do this yet (and a test
locks the current behaviour); `gate run` / `hardware run` = needs CI or a real audio device /
a human.

| Criterion | Status | Evidence |
|---|---|---|
| `owb-react` crate: WAV replay + frame-rate features (broadband level, low/mid/high band energy, per-band flux/onset, tempo+phase) | ok | `crates/owb-react/src/tap.rs` (`Tap`, `TapFrame`, `TapSettings`), `wav.rs` (`read_wav`), `lib.rs` (`replay_wav`); tests `silence_gives_zero_level_and_no_onset`, `click_train_at_120_bpm_estimates_tempo`, `band_split_separates_a_low_and_a_high_tone`, `per_band_flux_tracks_each_band_separately`, `replay_is_deterministic`. |
| the tap is plain data — no threads, clock, RNG, I/O or `unsafe`; blocks in any chunking give the same frames | ok | `crates/owb-react/src/lib.rs` module docs; `replay_is_bit_identical_across_chunking`. |
| determinism: same WAV → identical frame stream, documented onset/tempo tolerance | ok | `crates/owb-react/src/tests.rs` `replay_is_bit_identical_across_chunking`, `click_onset_frame_is_the_containing_frame`; the tolerance statement lives in the `tap.rs` module docs ("Determinism and tolerance"). |
| onset rows (`TriggerOn::Audio`, kind `Onset`, full band) fire against the row threshold | ok | `AudioBridge::events` in `crates/owb-react/src/bridge.rs` emits `AudioEvent { kind: Onset, band: None }` with the clamped flux; `bridge_feeds_a_trigger_engine_row`, `onset_event_carries_the_flux_and_no_band`. |
| band-scoped onset rows (`band: Some(Low)`, `Some(Mid)`, `Some(High)`) fire from their own band's flux | ok | `TapFrame::{low,mid,high}_flux`; `AudioBridge::events` emits the three band-scoped `Onset` events after the full-band and level events; `band_scoped_onset_rows_fire_from_their_own_band_flux` (fixture and a real 2 kHz click), `per_band_flux_tracks_each_band_separately`; contract note "Per-band onset contract" in `bridge.rs`. |
| level rows (full + low/mid/high) gated by the row threshold and the bridge's hysteresis dead-band | ok | `bridge_emits_eight_events_per_frame_in_order`, `level_events_cover_full_band_and_the_three_bands`, `hysteresis_holds_the_previous_value_within_the_band`, `reset_clears_the_hysteresis_state`. |
| latency documented: one visual frame | ok | Latency section in `bridge.rs` module docs and the "Latency" bullet of §tap above: `frame_len = round(fs / frame_rate)` samples, the bridge adds zero. |
| tap values as modulator sources for registry params, locked at tap-frame boundaries | ok | `crates/owb-project/src/tap_mod.rs` (`TapFeature`, `TapModulator`, `modulated_value`, `validate_tap_modulators`), `Session::{set_tap_modulators, latch_tap}` writing `Layer::Track` through `Session::set_track_param`; tests `latch_tap_writes_track_layer_and_param_value_reads_it`, `track_layer_yields_to_the_layers_above_it`, `clear_track_params_releases_the_modulated_ids`, `session_installs_the_documents_tap_modulators_and_latches_them`. |
| tap modulators live in the document (`.owb` / `.osc`) and survive save/load | ok | `Project::tap_modulators` and `Oscillation::tap_modulators` (`skip_serializing_if = "Vec::is_empty"`, validated); `project_tap_modulators_round_trip_and_validate`, `osc_tap_modulators_round_trip_and_validate`, `rack_request_tap_modulators_round_trip_and_validate`; the webview carries the `.osc` list into `rack_graph` requests. |
| feature → parameter drives the rendered picture (latched `Layer::Track` reaches the scanned frame) | ok | `ProjectEngine::apply_param_overrides` + `Session::apply_param_store` / `live_param_overrides`; `param_overrides_write_the_plan_and_release_restores_the_authored_value`, `a_latched_tap_modulator_drives_the_rendered_frame_and_hands_it_back`, `a_param_trigger_row_drives_the_rendered_frame`. |
| the live run (CLI and GUI) pumps the tap from the live music input, one tap frame per video frame | ok | `owb_react::TapPump`; `owb project play --music` (`live.rs` `dry_run`/`live_run`); `LiveRunner::turn` (app); `RackRunner::pump_tap` (Rack channel B, file or capture); tests `live_dry_music_bed_drives_the_tap_modulators_and_audio_rows` (CLI), `pump::tests::push_latches_modulators_and_fires_the_bands_trigger_row_on_one_clock`, `pump::tests::for_frames_puts_one_tap_frame_on_each_video_frame`, app tests `tap_modulators_drive_the_played_frame_from_the_bed` / `live_runner_drives_the_tap_from_the_music_bed` (CI `app-linux`). |
| the Rack preview shows the tapped modulation | ok | `rack_play` latches `RackRequest::tap_modulators` into its registry values (`tap_values` under the CC layer), publishes the post-mix frame on the Rack's `FrameBus` (issue #36); the webview asks for `liveFrames` while the play thread runs (`app.js`). Test `tap_modulators_drive_the_played_frame_from_the_bed` (CI `app-linux`). |
| the project's `audio` trigger rows fire from the same tap stream (live runs and `owb show --tap`) | ok | `TapPump::push` → `Session::on_audio`; `owb show --tap` (`show.rs`); `live_dry_music_bed_drives_the_tap_modulators_and_audio_rows`, `show_tap_wav_fires_audio_trigger_and_logs_each_frame`, `show_tap_modulators_drive_the_picture_from_the_replay`. |
| `owb show --dry --tap <wav>` logs one tap line per frame in the JSONL control log | ok | `--tap` in `crates/owb-cli/src/cmd/show.rs`; `show_tap_wav_fires_audio_trigger_and_logs_each_frame` (the `onset/full` fire line plus 60 `source: "tap"` lines), `show_tap_without_audio_rows_exits_zero_and_only_adds_tap_lines`, `show_tap_bad_wav_is_a_usage_error_and_writes_nothing`. |
| CLI replay == library replay frame-for-frame | ok | `show_tap_stream_matches_replay_wav_frames`. |
| tap **live** input on real hardware (a device or loopback feeding the Rack channel B) | hardware run | Wired in all live runs (CLI `--music` bed, GUI live bed, Rack channel B file/capture); the CI tests are host-free (no audio device), so a human run with a real capture endpoint / loopback is still the acceptance step for a physical device. |

## Standalone preview: `owb scope`

`owb scope` is the standalone preview window: the command lives in
`crates/owb-cli/src/cmd/scope.rs` (dispatched from `cmd/mod.rs`); its module doc header
records the same call sequence described here:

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
- Routes: `GET /` (bezel page with `<img src="/stream.mjpg">`, the `f` / double-click
  fullscreen toggle and the `/frame.jpg` link), `GET /stream.mjpg`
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
- The HTTP server is the shared MJPEG server (`cmd/mjpeg.rs`): the same latest-frame slot,
  request parser, three routes and accept loop `owb view` uses.
- **Tests** (`scope.rs`): `scope_defaults_are_30fps_512_and_8099`,
  `scope_bad_arguments_exit_2`, `scope_seconds_past_the_frame_ceiling_is_a_usage_error`,
  `scope_preview_matches_the_show_runtime_and_is_deterministic`,
  `scope_oracle_look_encodes_a_gray_jpeg`,
  `scope_invalid_owb_is_exit_1_and_binds_nothing`,
  `scope_frame_jpg_is_200_image_jpeg`,
  `scope_index_page_has_stream_img_and_the_routes_404`,
  `scope_render_thread_publishes_a_frame_and_stops_at_the_bound`,
  `scope_seconds_run_exits_zero_after_rendering`.
