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

## tap — audio ring → `Tap` → `AudioBridge` → `AudioEvent`

The live audio tap is split across two threads; `owb-react` runs on the visual thread only.

- **Audio thread (copy + push only).** `OwbShowPlug::process` hands the block to
  `process_with_transport_and_midi`; while the transport plays it calls
  `process_block(&self.ring, channels)`, whose `tap` pushes the first stereo pair
  interleaved as `[L0, R0, L1, R1, …]` with `Ring::push_interleaved` (a lone channel via
  `Ring::push_slice`; nothing pushes nothing). The output slices are untouched (bitwise
  pass-through), no allocation, lock, wait or log happens on this path, and no `owb_react`
  function is called from the audio callback. The ring is a bounded power-of-two sample
  ring (`Ring::default()` = `1 << 16` stereo frames = `1 << 17` samples, 131 072 samples,
  ~1.37 s at 48 kHz); when it is full, `push_interleaved` drops the newest whole stereo
  frames and counts the samples in `Ring::drops()` — the callback never waits. Dropped
  samples are simply missing from the stream the tap sees (frame boundaries after a gap
  shift); `drain` never panics on a dropped or partial stream and the tap still returns
  finite, clamped frames.
- **Visual thread (owned consumer).** `OwbShowPlug::tap_consumer(settings)` creates a
  `TapConsumer` at the plugin's `sample_rate` (set by `initialize`, 48 kHz fallback). It
  owns an `owb_react::Tap` (the same `Tap::new(sample_rate, settings)` the replay uses), an
  `owb_react::AudioBridge::new(BridgeSettings::default())` (hysteresis `0.0`) and a
  pre-sized scratch buffer of `samples_per_frame * 2` samples. `TapConsumer::drain(&ring,
  &mut frames)` pops that many samples per `Ring::pop_into` call and pushes each pop to
  `Tap::push_samples(.., 2)`, appending the completed `TapFrame`s; it returns the number of
  frames appended (0 for an empty ring). The channels argument is always 2; an odd pop count
  (only possible from a mono `push_slice` producer) has its lone tail sample **cleared**, not
  held, because carrying it would pair it with the next chunk's left channel and swap L/R.
  `TapConsumer::events(&frames, &mut out)` feeds each frame through the bridge, appending the
  five `AudioEvent`s per frame (`Onset/None` = clamped flux, then `Level` for full, low, mid,
  high); the caller then passes them to `ShowRuntime::on_audio` on the visual thread
  (`ShowHost` has no audio door yet — the CLI's replay path and the runtime both take
  `AudioEvent`s through `ShowRuntime::on_audio`). Allocations inside `Tap`, the event
  vectors and the bridge happen here, on the visual thread, never in `process`.
- **Same path as the replay.** `owb show --dry --tap <wav>` builds frames with
  `owb_react::replay_wav(&bytes, TapSettings::default())` — `read_wav` then one
  `Tap::new(rate, settings)` (file rate in `settings.sample_rate`) and one
  `push_samples(interleaved, channels)` — and then runs each frame through
  `AudioBridge::new(BridgeSettings::default())` → `ShowRuntime::on_audio(event,
  Quantise::NextBeat)`. The live `TapConsumer` calls the same `Tap::push_samples` on the
  same `Tap` and the same `AudioBridge::events`; the tap is streaming and chunk-invariant, so
  ring pop size and ring push chunking do not change a frame and the live ring drain matches
  `replay_wav` on the same PCM. Only the trailing partial analysis frame (< `frame_len`
  samples) is held by the tap and never emitted on either path.
- **Latency.** The tap emits one frame per `frame_len = round(fs / frame_rate)` samples
  (800 samples at 48 kHz / 60 fps = 16.7 ms), so a feature measured in a frame reaches the
  bridge **one visual frame** after the sample, plus the tap's documented ±1-frame onset
  quantisation; the bridge maps a frame synchronously and adds no latency of its own. When
  the action lands is the row's `quantise` (`scene` rows default to the next bar).

## Audio tap acceptance

Acceptance checklist for the audio tap (`owb-react`, the `owb-show-plug` ring consumer and
`owb show --tap`). `ok` = the code or a test backs it; `not wired` = the code does not do this
yet (and a test locks the current behaviour); `gate run` / `hardware run` = needs CI or a real
audio device / a human.

| Criterion | Status | Evidence |
|---|---|---|
| `owb-react` crate: WAV replay + frame-rate features (broadband level, low/mid/high band energy, flux/onset, tempo+phase) | ok | `crates/owb-react/src/tap.rs` (`Tap`, `TapFrame`, `TapSettings`), `wav.rs` (`read_wav`), `lib.rs` (`replay_wav`); tests `silence_gives_zero_level_and_no_onset`, `click_train_at_120_bpm_estimates_tempo`, `band_split_separates_a_low_and_a_high_tone`, `replay_is_deterministic`. |
| tap runs on the visual thread only, never in the audio callback | ok | `OwbShowPlug::process_block` / `tap` only push samples into the `Ring`; the `owb_react` types are reached only through `TapConsumer` (`crates/owb-show-plug/src/consumer.rs`, created by `OwbShowPlug::tap_consumer`). |
| determinism: same WAV → identical frame stream, documented onset/tempo tolerance | ok | `crates/owb-react/src/tests.rs` `replay_is_bit_identical_across_chunking`, `click_onset_frame_is_the_containing_frame`; the tolerance statement lives in the `tap.rs` module docs ("Determinism and tolerance"). |
| onset rows (`TriggerOn::Audio`, kind `Onset`, full band) fire against the row threshold | ok | `AudioBridge::events` in `crates/owb-react/src/bridge.rs` emits `AudioEvent { kind: Onset, band: None }` with the clamped flux; `bridge_feeds_a_trigger_engine_row`, `onset_event_carries_the_flux_and_no_band`. |
| band-scoped onset rows (`band: Some(Low)`, `Some(Mid)`, `Some(High)`) | not wired | The tap's flux is full-band, so the bridge emits `Onset` only with `band: None` and a band-scoped onset row never fires — `band_scoped_onset_rows_never_fire_from_this_tap`; contract note "Per-band onset contract" in `bridge.rs`. |
| level rows (full + low/mid/high) gated by the row threshold and the bridge's hysteresis dead-band | ok | `bridge_emits_five_events_per_frame_in_order`, `level_events_cover_full_band_and_the_three_bands`, `hysteresis_holds_the_previous_value_within_the_band`, `reset_clears_the_hysteresis_state`. |
| latency documented: one visual frame | ok | Latency section in `bridge.rs` module docs and the "Latency" bullet of §tap above: `frame_len = round(fs / frame_rate)` samples, the bridge adds zero. |
| tap values as modulator sources for registry params, locked at tap-frame boundaries | ok | `crates/owb-project/src/tap_mod.rs` (`TapFeature`, `TapModulator`, `modulated_value`, `validate_tap_modulators`), `ShowRuntime::{set_tap_modulators, latch_tap}` writing `Layer::Track` through `Session::set_track_param`; tests `latch_tap_writes_track_layer_and_param_value_reads_it`, `track_layer_yields_to_the_layers_above_it`, `clear_track_params_releases_the_modulated_ids`. |
| `owb show --dry --tap <wav>` drives audio rows and logs one tap line per frame in the JSONL control log | ok | `--tap` in `crates/owb-cli/src/cmd/show.rs`; `show_tap_wav_fires_audio_trigger_and_logs_each_frame` (the `onset/full` fire line plus 60 `source: "tap"` lines), `show_tap_without_audio_rows_exits_zero_and_only_adds_tap_lines`, `show_tap_bad_wav_is_a_usage_error_and_writes_nothing`. |
| live path == replay path frame-for-frame | ok | CLI replay vs library replay: `show_tap_stream_matches_replay_wav_frames`; ring drain vs `replay_wav` on the same PCM: `ring_drained_through_tap_consumer_matches_replay_of_the_same_pcm`, `drain_is_independent_of_ring_push_chunking`. |
| plugin ring → `TapConsumer` → `AudioBridge` → `AudioEvent` (same path as the `--tap` replay) | ok | `TapConsumer::{new, drain, events}` in `crates/owb-show-plug/src/consumer.rs`, `OwbShowPlug::tap_consumer`; `lone_ring_sample_is_cleared_not_carried`, `events_from_drained_frames_match_the_bridge`, `ring_drops_do_not_panic_or_change_frame_shape`, `plugin_tap_consumer_uses_the_plugin_sample_rate`. |
| `docs/live.md` §tap | ok | The `## tap` section above. |
| a live visual-thread loop drives `TapConsumer::drain`/`events` (and a `ShowHost` audio door) | not wired | `ShowHost` has no audio door yet and no live window calls `TapConsumer`; the caller passes the events to `ShowRuntime::on_audio` (see §tap). |
| tap **live** input: a real audio device feeding the tap | hardware run | Not CI: verified by a manual hardware run (a real audio device / host session); CI covers only the device-free replay and ring paths listed above. |

## Real-time acceptance

The audio callback is measured against a running show by the loopback harness
`rt_loopback_audio_callback_independent_of_show` in `crates/owb-show-plug/src/tests.rs`: a
tight loop of `process_block` calls with the heaviest bundled show loaded while a second
thread drains the ring through `TapConsumer` and drives `ShowHost::feed_transport` at a fake
60 fps beat schedule plus `handle_midi`, with a no-show baseline in the same test; it asserts
bit-identical pass-through, a completed audio loop while the visual thread is still running
and ring drop counts consistent with pushed/popped samples, and prints one `RT-LOOPBACK {json}`
line per run. Run it with `cargo test -p owb-show-plug rt_loopback -- --nocapture`. The
measured numbers live in `perf/RESULTS.md` §"Show plugin real-time loopback".

## Show plugin acceptance

Acceptance checklist for the show plugin (`owb-show-plug`). `ok` = the code or a test backs it;
`not wired` = the code does not do this yet (a test or the code pins the current behaviour);
`gate run` = verified by the project's CI run, not by a docs-only change; `hardware run` = needs
a real CLAP host, audio device or MIDI controller.

| Criterion | Status | Evidence |
|---|---|---|
| `owb-show-plug` crate: CLAP stereo effect shell, bitwise identical audio in → out pass-through | ok | `crates/owb-show-plug/src/lib.rs` (`OwbShowPlug`, `pass_through`, `process_block`; `NAME = "OWB Show"`, `CLAP_ID = "com.owb.owb-show"`, stereo effect); tests `pass_through_is_bitwise_identical`, `ring_receives_the_same_samples`, `plugin_surface_is_a_stereo_effect`. |
| audio thread only copies into a lock-free SPSC ring; the visual side consumes at its own pace and samples are dropped when it is behind | ok | `crates/owb-show-plug/src/ring.rs` (`Ring::{push_interleaved, push_slice, pop_into, drops}`, safe Rust over `AtomicU32` slots, release/acquire counters); tests `no_allocation_drops_or_blocks`, `ring_overflow_drops_are_counted`, `ring_interleaved_push_keeps_frames_whole`, `ring_pop_leaves_the_remainder_queued`. The only lock in `process` is the non-blocking `try_lock` on the show host — a contended block skips the show update and never waits; pass-through and ring push stay lock-free. |
| audio-callback cost does not scale with show complexity | ok | `rt_loopback_audio_callback_independent_of_show` (below) runs the callback with no show and with `showcase.owb` loaded; the measured per-block times and the assertion guards are in `perf/RESULTS.md` §"Show plugin real-time loopback". |
| host transport → show clock: playing, tempo, `pos_beats`, time signature become a sample-accurate beat, published lock-free | ok | `crates/owb-show-plug/src/clock.rs` (`ShowClock::{from_transport, from_transport_continuing, free_run, beat_at, advance}`, `TransportView`, `SharedClock`); `OwbShowPlug::process_with_transport`; tests `plugin_process_passes_through_with_clock_active`, `plugin_clock_free_runs_snaps_and_stops_the_tap`, `shared_clock_defaults_and_publishes`. |
| synthetic-host tests for the clock contract | ok | `crates/owb-show-plug/src/tests.rs`: `from_transport_uses_host_position_and_tempo`, `from_transport_falls_back_to_the_show_bpm`, `pos_beats_absent_free_runs_from_the_running_beat`, `beat_at_is_sample_accurate`, `tempo_change_applies_next_block`, `not_playing_holds_the_beat`, `bad_tempo_or_sample_rate_falls_back`. |
| `.owb` load from plugin state (embedded/extracted text under the `owb` state field, malformed state rejected) | ok | `crates/owb-show-plug/src/show.rs` (`ShowHost::{load_owb, owb_json}`), `params.rs` (`STATE_OWB_KEY = "owb"`, `ShowParams::{serialize_state, deserialize_state}`); tests `load_owb_parses_a_fixture_and_rejects_garbage`, `state_round_trip`. |
| `ShowRuntime` on the host clock, fed the block's transport, with quantised scene launch | ok | `ShowHost::{feed_transport, request_scene}` (next-bar quantise through the runtime's `on_osc` scene verb); tests `feed_transport_with_no_show_is_a_noop`, `feed_transport_starts_and_stops_on_playing_edges`, `quantised_launch_waits_for_the_boundary`, `pass_through_stays_bitwise_identical_with_a_show_loaded`. |
| host params are exactly `show.scene` (stepped) plus the momentary `show.next` / `show.prev` / `show.go` / `show.hold` / `show.resume`; no other parameter id exists | ok | `crates/owb-show-plug/src/params.rs` (`ShowParams`, `HOST_PARAM_COUNT = 6`, `SHOW_PARAM_IDS`, all six `IntParam` built from `registry().host_params_show()` specs, `param_map`); tests `host_params_equal_the_registry_query`, `no_screen_or_foreign_param_is_a_host_param`, `host_params_match_the_registry_specs`, `plugin_surface_is_a_stereo_effect`. |
| the momentary verb params and the `show.scene` selector drive the show runtime from `process` | not wired | `process` does not read the six params yet (documented in `crates/owb-show-plug/src/lib.rs`); the accessors exist (`ShowParams::scene_selector`, `ShowParams::momentary`, test `show_param_accessors_read_the_verb_values`) and the runtime is driven by host transport, state restore, MIDI and OSC instead. |
| host MIDI in through the `.owb` trigger table (note/cc) → the same trigger engine | ok | `MIDI_INPUT = MidiConfig::MidiCCs`; `process` drains `context.next_event()` (NoteOn/NoteOff/MidiCC → channel-0 `MidiMsg`) into `ShowHost::handle_midi` under the transport feed's non-blocking `try_lock`; tests `midi_note_trigger_row_launches_its_scene`, `midi_cc_trigger_row_launches_its_scene`, `midi_note_with_no_row_changes_nothing`, `host_midi_value_scaling_maps_unit_range_to_0_127`. |
| OSC path for host-less runs | ok | `ShowHost::handle_osc` (`crates/owb-show-plug/src/show.rs`) takes the same trigger table and `/owb/session/*` verbs at next-bar quantise; tests `osc_session_next_advances_at_the_bar_line`, `osc_trigger_row_fires_and_wrong_address_is_rejected`; the CLI host-less show is `owb show --dry` (`crates/owb-cli/src/cmd/show.rs`). |
| preview raster/fps from settings, persisted in plugin state | ok | `crates/owb-show-plug/src/preview.rs` (`PreviewSettings { raster, fps }`, `validate`, bounds 32…1024 / 1…240 fps), `params.rs` (`STATE_PREVIEW_KEY = "preview"`, `ShowParams::{preview_settings, set_preview_settings}`); test `preview_settings_defaults_validation_and_state_round_trip`. |
| host-free editor-thread preview core: ring → scope raster on the visual thread, no audio-thread coupling | ok | `ScopePreview::{draw_interleaved, frame_rgb, clear, set_settings}` and `ShowPreview::{new, step, frame_rgb}` in `preview.rs`; tests `scope_preview_maps_centre_and_corners`, `scope_preview_is_deterministic_bit_for_bit`, `scope_preview_set_settings_resizes_and_rejects_bad`, `show_preview_drains_the_ring_and_draws`, `show_preview_with_empty_ring_draws_nothing`, `show_preview_bad_settings_is_err`. |
| editor window = Stage embedded via raw-window-handle | not wired | Deferred (D7/D9): `Plugin::editor()` returns `None` (`crates/owb-show-plug/src/lib.rs`), the crate carries no GUI toolkit, and `ShowPreview` is the editor-thread core a future `Editor` wraps (the ring → `TapConsumer` → `ScopePreview`, preview settings in state). The full Stage web UI stays in `app/web`. |
| standalone preview of the show (the Stage-like window, outside a host) | ok | `owb scope <file.owb>` (`crates/owb-cli/src/cmd/scope.rs`) serves the show runtime's frames as HTTP MJPEG; tests `scope_preview_matches_the_show_runtime_and_is_deterministic`, `scope_frame_jpg_is_200_image_jpeg`, `scope_index_page_has_stream_img_and_the_routes_404` (`docs/instrument.md` §Standalone preview). |
| state save/restore: `.owb` + tap settings, golden determinism | ok | `params.rs` (`TapState`, `STATE_TAP_KEY = "tap"`, `DEFAULT_TAP_*`, `ShowParams::{tap_state, set_tap_state}`); tests `state_round_trip`, `tap_state_defaults_when_absent_from_state`, `tap_state_round_trips_through_state_fields`, `tap_state_golden_json`, `state_serialization_is_deterministic`, `malformed_tap_state_rejects_the_whole_state`. State also carries the six `show.*` param snapshots and the `preview` field; a malformed field rejects the whole state and leaves the previous one untouched. |
| real-time acceptance: loopback harness measures the audio callback with the heaviest bundled show while visuals render; asserts bitwise pass-through, no blocked callbacks, counted visual drops, audio path independent | ok | `rt_loopback_audio_callback_independent_of_show` in `crates/owb-show-plug/src/tests.rs` (no-show baseline and `tests/data/showcase/showcase.owb`, 4000 × 512 stereo frames, a `TapConsumer`/`ShowHost` visual thread, ring drops counted whole-pair and reconciled against pushes); §Real-time acceptance above; run `cargo test -p owb-show-plug rt_loopback -- --nocapture`. |
| numbers in the perf notes | ok | `perf/RESULTS.md` §"Show plugin real-time loopback" (measurement method and the recorded `RT-LOOPBACK` fields). |
| `docs/live.md` Show plugin acceptance checklist, CHANGELOG lines, CI coverage | ok | This section and the show plugin lines in `CHANGELOG.md` `[Unreleased]`; `owb-show-plug` is a workspace member, so `cargo test --workspace` in `.github/workflows/ci.yml` builds and tests it on ubuntu and windows (docs-only changes are skipped by the CI path filter). |
| workspace tests and fmt green with `owb-show-plug` included | gate run | CI runs `cargo fmt --all -- --check` and `cargo test --workspace` on both ubuntu and windows (`ci.yml`). A docs-only change does not trigger a run. |
| real host: the plugin loads in a CLAP host/DAW as a stereo effect, the host transport drives the show clock, host MIDI reaches the trigger table and audio passes through a real device | hardware run | Needs a real CLAP host, audio device and controller; the same paths are asserted host-free above (`plugin_clock_free_runs_snaps_and_stops_the_tap`, `pass_through_stays_bitwise_identical_with_a_show_loaded`, `midi_note_trigger_row_launches_its_scene`, `feed_transport_starts_and_stops_on_playing_edges`). |

## Known limits (DAW integration run, 2026-12-27)

- **No in-DAW observable for the Show plugin.** `Plugin::editor()` is `None` (D7/D9), the
  `show.*` params are not read by `process` (the "not wired" row above), and the audio is a
  bitwise pass-through — a DAW shows the plugin only as a null insert. In-DAW verification
  of the show runtime stays blocked until the editor window / the unified plugin
  (`docs/plugin-design.md`); the host-free preview core and `owb scope` are the observable
  today.
- **qtractor sends a track's MIDI only to the plugin chain of a MIDI track.** An OWB Show
  insert on an audio track never receives the trigger clip; a MIDI-track chain is the only
  in-DAW route to `ShowHost::handle_midi`.
