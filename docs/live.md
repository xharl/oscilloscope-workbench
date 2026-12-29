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
Rack), and the canvas is contain-fitted in the glass. Window output is the only surface today
— NDI, Spout and recording stay out of scope (D7 in `live-design.md`) and would be another
presenter/worker target with no renderer change.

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
  the endpoint). A local morph plan is cached in a separate slot keyed on `mode` plus both
  sides' geometry fingerprint and counted by `ProjectEngine::morph_plan_builds()`.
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
  tracks }` (the Rust field is `loop_`, serialised as `loop`). Presets:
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
- **Legacy motion** — `.osc` / `.owb` oscillations still carry `OscMotion { mode,
  period_beats, amp, phase }` with `MotionMode` `sway` / `spin` / `pulse` / `off`.
  `MotionSpec::from_legacy` maps `spin → spin_z` and the engine converts every
  `OscMotion` to a `MotionSpec` (`CompiledOsc.motion`); `sway` / `spin_z` / `pulse` keep
  the legacy formulas bit-for-bit through `transform_params`. A legacy `{"mode": ...}`
  document maps to the canonical `preset` on read.
- **Engine writes** — `apply_motion_to_plan` resolves every write id through
  `targets::target_for` into a `ParamTarget` and writes the node slot through
  `plan.set_params` (clamped by `owb_params::resolve`, defaults padded from the module
  descriptor); transform rows are emitted as absolute `Set` writes for all 12 `xform.*`
  ids from `transform_params`, so motion off restores the base transform. Writes are
  batched per node and skipped when unchanged. `motion.*` ids resolve to
  `ParamTarget::Motion` (scene-state fields, not graph params); the engine folds
  `motion.amp` / `motion.period_beats` / `motion.phase` into the scene's `OscMotion`,
  selects the `MOTION_PRESETS` bundle by rounded index for `motion.preset` and carries the
  resulting `MotionSpec` into the frame, while `motion.loop` stays a preview loop length
  (frames) with no effect on a scanned frame.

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
  write the oscillation's `OscMotion`. `motion.loop` and `motion.preset` are recognised
  ids but exit 2 here: the document `OscMotion` carries no loop or preset name.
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

## tap — WAV replay → `Tap` → `AudioBridge` → `AudioEvent`

The audio tap lives in `owb-react` and is plain data: no threads, no clock, no RNG, no I/O,
no `unsafe`. It is fed one way today — `owb show --dry --tap <wav>` replays a WAV through it
in lockstep — and the same state machine takes any stream of interleaved `f32` blocks.

- **`Tap`** (`crates/owb-react/src/tap.rs`): `Tap::new(sample_rate, settings)` then
  `push_samples(interleaved, channels)` per block (any chunking: the frame grid and the
  filter state are continuous across calls). One `TapFrame` per video frame
  (`frame_len = round(fs / frame_rate)` samples; 800 samples at 48 kHz / 60 fps): broadband
  level and peak, low/mid/high band RMS, positive band-energy flux, an onset flag, a tempo
  estimate and a beat phase. The tap emits one frame per `frame_len` samples, so a feature
  measured in a frame reaches the bridge **one visual frame** after the sample, plus the
  tap's documented ±1-frame onset quantisation; the bridge maps a frame synchronously and
  adds no latency of its own. When the action lands is the row's `quantise` (`scene` rows
  default to the next bar). Only the trailing partial analysis frame (< `frame_len`
  samples) is held and never emitted.
- **Replay.** `owb show --dry --tap <wav>` reads the WAV and builds frames with
  `owb_react::replay_wav(&bytes, TapSettings::default())` — `read_wav` then one
  `Tap::new(rate, settings)` (file rate in `settings.sample_rate`) and one
  `push_samples(interleaved, channels)` — and then runs each frame through
  `AudioBridge::new(BridgeSettings::default())` → `ShowRuntime::on_audio(event,
  Quantise::NextBeat)`. The tap is streaming and chunk-invariant, so the block size does
  not change a frame.
- **Bridge → events** (`crates/owb-react/src/bridge.rs`): `AudioBridge::events(&frames,
  &mut out)` appends the five `AudioEvent`s per frame (`Onset/None` = clamped flux, then
  `Level` for full, low, mid, high); `ShowRuntime::on_audio` matches them against the
  project's `TriggerOn::Audio` rows at the row's quantise. The flux is full-band, so a
  band-scoped onset row never fires from this tap (pinned by
  `band_scoped_onset_rows_never_fire_from_this_tap`; contract note "Per-band onset
  contract" in `bridge.rs`). Level rows cover the full band and the three bands, gated by
  the row threshold and the bridge's hysteresis dead-band.
- **Tap values as modulator sources** (`crates/owb-project/src/tap_mod.rs`):
  `TapFeature`, `TapModulator`, `modulated_value`, `validate_tap_modulators`;
  `ShowRuntime::{set_tap_modulators, latch_tap}` writes `Layer::Track` through
  `Session::set_track_param`, so a higher layer still wins and a released layer hands the
  id back. Tap frames are the lock boundary: a modulated parameter changes only when a new
  frame is latched, never mid-frame.

## Audio tap acceptance

Acceptance checklist for the audio tap (`owb-react` and `owb show --tap`). `ok` = the code
or a test backs it; `not wired` = the code does not do this yet (and a test locks the
current behaviour); `gate run` / `hardware run` = needs CI or a real audio device / a human.

| Criterion | Status | Evidence |
|---|---|---|
| `owb-react` crate: WAV replay + frame-rate features (broadband level, low/mid/high band energy, flux/onset, tempo+phase) | ok | `crates/owb-react/src/tap.rs` (`Tap`, `TapFrame`, `TapSettings`), `wav.rs` (`read_wav`), `lib.rs` (`replay_wav`); tests `silence_gives_zero_level_and_no_onset`, `click_train_at_120_bpm_estimates_tempo`, `band_split_separates_a_low_and_a_high_tone`, `replay_is_deterministic`. |
| the tap is plain data — no threads, clock, RNG, I/O or `unsafe`; blocks in any chunking give the same frames | ok | `crates/owb-react/src/lib.rs` module docs; `replay_is_bit_identical_across_chunking`. |
| determinism: same WAV → identical frame stream, documented onset/tempo tolerance | ok | `crates/owb-react/src/tests.rs` `replay_is_bit_identical_across_chunking`, `click_onset_frame_is_the_containing_frame`; the tolerance statement lives in the `tap.rs` module docs ("Determinism and tolerance"). |
| onset rows (`TriggerOn::Audio`, kind `Onset`, full band) fire against the row threshold | ok | `AudioBridge::events` in `crates/owb-react/src/bridge.rs` emits `AudioEvent { kind: Onset, band: None }` with the clamped flux; `bridge_feeds_a_trigger_engine_row`, `onset_event_carries_the_flux_and_no_band`. |
| band-scoped onset rows (`band: Some(Low)`, `Some(Mid)`, `Some(High)`) | not wired | The tap's flux is full-band, so the bridge emits `Onset` only with `band: None` and a band-scoped onset row never fires — `band_scoped_onset_rows_never_fire_from_this_tap`; contract note "Per-band onset contract" in `bridge.rs`. |
| level rows (full + low/mid/high) gated by the row threshold and the bridge's hysteresis dead-band | ok | `bridge_emits_five_events_per_frame_in_order`, `level_events_cover_full_band_and_the_three_bands`, `hysteresis_holds_the_previous_value_within_the_band`, `reset_clears_the_hysteresis_state`. |
| latency documented: one visual frame | ok | Latency section in `bridge.rs` module docs and the "Latency" bullet of §tap above: `frame_len = round(fs / frame_rate)` samples, the bridge adds zero. |
| tap values as modulator sources for registry params, locked at tap-frame boundaries | ok | `crates/owb-project/src/tap_mod.rs` (`TapFeature`, `TapModulator`, `modulated_value`, `validate_tap_modulators`), `ShowRuntime::{set_tap_modulators, latch_tap}` writing `Layer::Track` through `Session::set_track_param`; tests `latch_tap_writes_track_layer_and_param_value_reads_it`, `track_layer_yields_to_the_layers_above_it`, `clear_track_params_releases_the_modulated_ids`. |
| `owb show --dry --tap <wav>` drives audio rows and logs one tap line per frame in the JSONL control log | ok | `--tap` in `crates/owb-cli/src/cmd/show.rs`; `show_tap_wav_fires_audio_trigger_and_logs_each_frame` (the `onset/full` fire line plus 60 `source: "tap"` lines), `show_tap_without_audio_rows_exits_zero_and_only_adds_tap_lines`, `show_tap_bad_wav_is_a_usage_error_and_writes_nothing`. |
| CLI replay == library replay frame-for-frame | ok | `show_tap_stream_matches_replay_wav_frames`. |
| tap **live** input: a real audio device feeding the tap | hardware run | Not CI: the tap is fed by the offline WAV replay today (`owb show --tap`); a live device feed is not wired (the app's live threads do not call `Tap::push_samples`). |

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
