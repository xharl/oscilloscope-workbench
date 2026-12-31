# Changelog

All notable changes to Oscilloscope Workbench. Dates are UTC.

## [Unreleased]

### Changed

- **Preview transport: a play window of in-flight frames and an honest transport readout (issue
  #50)** — the preview thread now allows up to `PLAY_WINDOW` = 3 frames in flight while playing
  (`FlightWindow`, released by frame id through `preview_ack`; an ack that waits past the 750 ms
  timeout drops only that frame), so the ack round trip is off the
  `1/(render + transport + ack)` cadence path; a paused exact frame still waits for the window to
  drain and is sent one at a time. `FrameHeader` carries `sentAtMs` (the thread's epoch-ms send
  stamp), the client strip shows **XFER** (`transportMs`: header stamp → channel callback entry)
  and **HANDLE** (`handleMs`: the JS callback work that used to be labelled IPC), and the
  profile JSONL writes `transportMs` / `handleMs` (`gui_profile.py` reads those and still
  parses the legacy `ipcMs` / `sendMs` lines). Tests: `FlightWindow` unit tests in `preview.rs`
  (play window + paused drain, duplicate-id acks, ack expiry) and the `sentAtMs` header
  round-trip pin. `docs/gui.md`, `perf/README.md` updated.
- **Latency and glitch telemetry: underruns split by cause, status `latencyMs` everywhere, audio
  thread promoted to real-time where the platform allows (issue #49)** — `CpalSink` counted
  every callback silence sample in one `underrun_samples` counter, so device startup, the drain
  tail and real mid-stream xruns were indistinguishable. The callback now classifies its silence
  from the producer's state, read once per block: **startup** before the first successful `write`
  / `flush`, **drain** after the new `CpalSink::begin_drain()` (`owb play` and `owb project play`
  call it after the last write / flush, before their drain wait), and **xrun** while a primed
  producer was late. New `CpalSink::underruns() -> UnderrunCounts { startup, drain, xrun }`
  (`underrun_samples()` is their sum, kept for existing callers); the CLI summary lines print
  the three counts. `RackPlayStatus` and `LiveStatus` carry `underrunsStartup` /
  `underrunsDrain` / `underrunsXrun` next to `underruns`, and `LiveStatus` gains `latencyMs` (ring
  fill + the device lead from `OutputCallbackInfo`, computed like the Rack's `latencyMs`, #35).
  cpal is built with the `realtime` feature (Windows: MMCSS/`avrt` before the callback loop);
  on Linux — where cpal's own path needs the `realtime-dbus` feature and its C `libdbus` build
  dependency, which this repo does not take — the sink's first callback calls
  `pthread_setschedparam(SCHED_FIFO, 10)` on the device thread itself, granted where the
  process has `CAP_SYS_NICE` or an `RLIMIT_RTPRIO` allowance. A refused promotion
  (`ErrorKind::RealtimeDenied`, or the failed `SCHED_FIFO` call) is recorded in
  `CpalSink::realtime_denied()` / status `realtimeDenied` and **not** counted as a stream error
  (the stream still plays at normal priority). Tests:
  `silence_is_classified_startup_drain_or_xrun`,
  `underrun_counters_split_by_cause_and_sum`, `realtime_denied_error_is_not_a_stream_failure`,
  `realtime_priority_is_clamped_and_reported_not_panicking` and the device-gated
  `cpal_device_underruns_split_startup_and_drain` (skips without a device; the real number is
  laptop row HW20). `docs/gui.md`, `docs/rack-mixer.md`, `docs/laptop-test.md` updated.
- **Morph correspondence: exact assignment, composite cost, plan keyed on topology (issue
  #42)** — `owb-geom::morph`: `Auto`'s stroke matching is a minimum-cost assignment
  (Hungarian / shortest augmenting path) on a composite pairing cost — squared centroid
  distance over the scene scale, relative arc-length difference, relative RMS-extent
  difference and principal-axis disagreement — with "unmatched" **priced** (a dummy
  column/row per stroke at `COLLAPSE_COST` / `DROP_COST`), replacing greedy
  nearest-centroid matching (exact up to `na + nb = 256` strokes, greedy above; documented
  limit). The alignment search scores every candidate start offset by the residual left
  **after** its own Procrustes fit (exhaustive for `K ≤ 200`, else the coarse stride + refine
  scored the same way), with the raw residual as the tie-break so a rotation-invariant loop
  still draws the nearest seam. New public API: `MorphPlan::correspondence`,
  `MorphPlan::build_with`, `Correspondence::fits`. `owb-project`: the morph cache is two
  levels — the correspondence is keyed on the pair's **topology** (stroke count, ids,
  point counts, closed flags) and solved once from a canonical pose (each side at its own
  local beat 0, recorded moves dropped), the plan geometry is re-fitted per pose from it —
  so a morph with a swaying side keeps one correspondence for the whole window instead of
  re-running the search (and flipping seam/direction) every frame; `morph_plan_builds()`
  still counts plan geometry builds, new `morph_correspondence_solves()` counts the
  searches. **This is a deliberate frame-byte change** for `Auto` morphs: the exact
  assignment picks a different (cheaper) pairing where the greedy one was trapped, and a
  moving window's frames come from the canonical-pose correspondence — the pin digests in
  `owb-project` and `owb-geom` were re-captured knowingly. Endpoints (`a = 0`, `a = 1`) and
  every non-`Auto` path are byte-identical.
- **Stroke ordering: cyclic tour, reversal, Or-opt/3-opt, distance-sized gaps (issue #38)** —
  under `order = solve` (the default) the solver now prices the **closing** edge of the
  tour (last stroke back to the first: the frame is a loop), may **reverse** an open stroke
  (entered at either end; closed strokes stay forward), and improves the tour with
  candidate-list 2-opt, Or-opt (segment relocation) and 3-opt (pure + reversal variants, all
  7 reconnections) followed by 16 deterministic ILS double-bridge kicks and a final polish.
  Candidate lists come from an XY grid (same tour, bounded work for 5 000 strokes: scatter
  ~0.5 s release, text ~0.2 s at 5 000 strokes — see `perf/RESULTS.md`). Transition gaps
  are no longer the constant `blank_samples`: each of the k transitions gets
  `max(blank_samples, ceil(d_i · net0 / (F · L)))` samples (F = `RETRACE_FACTOR` = 4,
  L = total XY stroke length, capped at `(N − 2k)/k`), so long jumps are drawn as long
  dim retraces and short ones keep the floor; `ScanPlan` exposes `reversed()` and
  `gaps()` instead of a scalar `gap()` (`ScanParams` unchanged, no new dependency).
  **This is a deliberate frame-byte change** for `solve` (documented here and in the commit
  message; the pin digests in `owb-project` and the tap-modulator frame expectation in
  `owb-cli` were re-captured knowingly); `order = preserve` (G-code trajectories) and all
  non-`solve` params are byte-identical, as are `fs`/`slew_limit`/`prefilter_hz`/`blanking`
  for a given plan. New `perf/benches/order.rs` (500 / 1 000 / 5 000-stroke scatter + text
  fixtures) and `perf/examples/order_fixtures.rs`, dated section in `perf/RESULTS.md`;
  `features.rs` `order_solve` now solves a 1 000-stroke fixture instead of the 5-stroke
  `OWB` text. `docs/architecture.md` §7 and `README.md` updated.

### Added

- **Stage NDI output behind an optional build feature (issue #28)** — `Stage` can now route its
  frame to NDI (cross-platform, NDI 6) while the Stage view is up. New workspace crate
  `owb-video-out` owns the frame sink: with its `ndi` feature off (the default) it has no video
  dependency and `send_rgba` is a no-op, so the base build's preview transport and Stage are
  byte-identical to before; with `ndi` on, `grafton-ndi` (optional dep, runtime loaded
  dynamically — no NDI SDK at build time; Rust 1.88 for that feature build) sends the preview
  thread's RGBA frame as an NDI frame at the preview fps. The app crate gains the `ndi` feature
  (`cargo build --features ndi`), `settings.json` gains `videoOut` / `videoOutName` (default
  off, `OWB Stage`; the name is sanitized in app and backend), Settings gains an **OUTPUT**
  section (toggle, source name, note from the new `video_out_status` command — 57 commands
  total), and `PreviewRequest` gains `stage: bool` (set while the Stage view is up) so the
  preview thread forwards the frame right after the webview send; exiting Stage pushes the
  flag off so a running preview stops outputting. A missing NDI runtime, refused sender, short
  buffer or bad frame size is recorded in `video_out_status.error` instead of failing the app,
  and a failed attach is retried only on the next settings change. Tested: 8 unit tests in
  `owb-video-out` (both feature states, run in CI as `cargo test -p owb-video-out --features
  ndi`), settings round-trip/old-file/normalize tests, `video_out` handle tests; the app crate
  cross-checks with and without `--features ndi`. `docs/gui.md`, `docs/live.md`,
  `docs/live-design.md` (D7) and `README.md` updated. Spout remains out of scope.

- **OSC `/owb/param/<group>/<name>` writes in the live session and the Rack preview (issue #33)**
  — `owb-control::osc` already parsed the registry route into a `Param` event; now it is
  consumed. `Session::on_osc` (and `ShowRuntime`/the GUI live session) routes a write onto the
  new `Session::set_automation_param` (`TriggerEngine::set_automation_param`), which writes the
  parameter store's `Layer::Automation` row — clamped through the registry spec by `to_param`
  and folded into the engine by the next `frame_now`. The GUI's OSC drain counts applied writes
  in the new `LiveStatus.oscParams` (also in `oscMessages`/`lastMessage`) and ignored ones
  (unknown id, non-numeric/wrong-arity argument, query form — never fatal) in
  `LiveStatus.oscIgnored`, and mirrors each clamped value into the app's controller runtime
  (`CcRuntime::set_live_param`) — the same override map a MIDI CC binding fills — so the Rack
  preview graph rebuild, the Rack play thread and the preview header `cc` echo follow it (and
  the knob arc moves without a CC binding). The live override is live control only: cleared
  when the run stops, never written to the `.owb`. `docs/gui.md` (OSC bullet, `live_status`
  row, echo paragraph), `docs/project.md` §11 and `docs/live-design.md` updated.

- **Custom motion tracks: the Motion Tracks sheet (issue #26)** — `custom` animation is now
  editable in the GUI. Rack panel C gains a `Tracks…` key (`#rackMotionTracks`) that opens the
  Motion Tracks sheet (`#motionDialog`): a track list, a per-track editor (target, KEYFRAMES /
  LFO / ENVELOPE source, ADD / SET, amount / offset / period / phase, a curve LCD drawn with the
  engine's own modulator math, draggable keyframe diamonds, click-the-lane to add / `⌫` to
  remove, ease rocker, LFO shape rocker, envelope fields) and the `motion.tracks[i]` JSON as the
  document stores it. Opened on a preset the list is that preset's read-only bundle from the new
  `motion_preset_tracks` command (56 commands total) and `Copy to custom` materialises it.
  Underneath, the `.osc` `motion` block and the `.owb` scene `motion` override are `MotionSpec`
  (`preset`, `period_beats`, `amp`, `phase`, `tracks`; `loop` written only when `false`), a
  legacy `{"mode": …}` block still parses (`spin → spin_z`), `TrackSource::Keyframes` serialises
  its sorted points through `Keyframes::points` so a keyframe track round-trips,
  `RackRequest.motion_tracks` / `RenderRequest.motion_tracks` carry `custom` tracks into
  `rack_graph`, the preview and the render, and `--param motion.preset=<index>` selects a preset
  on the CLI (`motion.loop` still exits 2). Verified in headless Chromium against `app/web` with
  the mock Tauri bridge (boot → open the sheet → Add track → click the lane for a key → edit the
  amount → Apply: the Rack request carries `motionTracks` with the edited keys and
  `motion.preset` 13, no console errors, all three columns fit 1440×880).
- **Live control recording and jack-bay scene firing (issue #24)** — the two live-path gaps
  named by `docs/architecture.md` §16.4 decision #23 (resolved: **explicit arm / record /
  disarm**). The app's live transport is now an `owb_project::ShowRuntime` (session + scene
  runtime, the engine `owb show` runs), so a `scene` trigger row — from a controller, an OSC
  `/owb/session/scene/<name>` verb or the workbench's own jack bay — actually launches the
  scene and its crossfade; before, the run was a bare `Session` with no scene hook and the
  request went nowhere. New `Session::fire_row(row, quantise)` (and `ShowRuntime::fire_row` /
  `ShowRuntime::scene`) fires a row by hand on the caller's quantise, the rail a live MIDI/OSC
  event takes. New commands `live_arm`, `live_record`, `live_fire`, `live_take` (55 commands
  total); the desk's buttons reach the frame loop as `LiveCommand::{Arm, Record, Fire}`,
  drained once per turn; `LiveStatus` gains `armed`, `recording`, `takeMoves`, `lastFire`,
  `scene`. Recording is explicit: armed, each turn records one `AutoMove { sample, id, value }`
  per changed trigger-written parameter, stamped on the 96 kHz show grid
  (`owb_project::automation_sample`) so the take replays where it was performed; an id the desk
  never wrote is not recorded. Disarming publishes the take (`live_take`), and the SEQ's take
  row writes it into the `.owb` through the ordinary save path (`project_save` with one
  `automationSet` op — sorted, validated, atomic). The document gains an optional `automation`
  track (`Project::automation`, `automation_at`, `replace_automation`; no key when empty, so an
  older `.owb` is byte-identical), and `ProjectEngine::frame_at` applies it per frame after the
  motion track so a recorded move beats a motion write of the same id — a project without a
  take renders bit-identically. UI: `ARM` (`#seqTrigArm`) in the Triggers panel, clickable
  scene jacks (`.pl-trg.is-fire.is-armed`), `REC` (`#wbRecKey`), the take row
  (`#wbTakeRead` / `#wbTakeKeep` / `#wbTakeDiscard`) and the status echo (`rec N moves`,
  `bay armed`, `scene <name>`, `lastFire`). Known limits: the take holds `param` moves only
  (scene switches and cue jumps are not written as automation), and the arm gates only the UI's
  own button — a mapped CC/note still fires its row.
- **The live audio tap (issue #25)** — the audio-reactive modulation path now has live
  drivers. `owb-react::TapFrame` carries per-band positive flux (`low_flux` / `mid_flux` /
  `high_flux`, `flux` stays their sum), and `AudioBridge::events` emits **eight**
  `AudioEvent`s per frame: the full-band onset, the four level readings, then the three
  band-scoped onsets — so band-scoped `audio` trigger rows fire from their own band's flux
  and the full-band row keeps firing on the sum. New `owb-react::TapPump` couples `Tap` +
  `AudioBridge` + `Session` on one clock: `TapPump::for_frames(fs, n)` puts one tap frame on
  each video frame, `push(session, slice, 2, quantise)` latches the document's modulators
  once per tap frame (`Session::latch_tap`, `Layer::Track`) and offers the frame's events to
  `Session::on_audio`. Tap modulators live in the document — `Project::tap_modulators`
  (`.owb`) and `Oscillation::tap_modulators` (`.osc`), validated, skipped when empty so old
  documents round-trip byte-identically — and the latched `Layer::Track` values now drive
  the rendered picture: `Session::frame_now` folds the store's non-base layers into the engine
  (`ProjectEngine::apply_param_overrides`, which writes the target node slot, keeps
  `Transform::base` in step for motion and restores the authored value when a layer is
  released), in the timeline and in a launched scene. The live runs pump the tap from the
  **live music input, pre-mix**: `owb project play --music` (`.owb` bed slice `k·n..k·n+n`
  pushed before frame `k` renders; summary gains `, tap N frames, M audio fire(s)`), the GUI
  live session (`LiveRunner::turn`), the Rack play thread (`RackRequest::tap_modulators`
  latched over its registry values under the CC layer, from a file bed or a capture-stream
  read; the preview draws the play thread's frame while a bed with modulators plays), and
  `owb show --dry --tap <wav>` (each tap frame latched before `ShowRuntime::frame_now`).
  Tests: `per_band_flux_tracks_each_band_separately`,
  `band_scoped_onset_rows_fire_from_their_own_band_flux`,
  `bridge_emits_eight_events_per_frame_in_order`, `pump::tests::*`,
  `a_latched_tap_modulator_drives_the_rendered_frame_and_hands_it_back`,
  `a_param_trigger_row_drives_the_rendered_frame`,
  `project_tap_modulators_round_trip_and_validate`,
  `osc_tap_modulators_round_trip_and_validate`,
  `rack_request_tap_modulators_round_trip_and_validate`,
  `live_dry_music_bed_drives_the_tap_modulators_and_audio_rows`,
  `show_tap_modulators_drive_the_picture_from_the_replay`; app-side
  `tap_modulators_drive_the_played_frame_from_the_bed`,
  `live_runner_drives_the_tap_from_the_music_bed` (CI `app-linux`). `docs/live.md` §tap and
  the audio tap acceptance table are updated (no `not wired` rows left).
- **SEQ cue thumbnails in the deck rail (issue #22)** — every cue module's glass tile
  (`.sd-m-glass`) now carries a real rendered frame instead of the dark placeholder: the cue's
  first **settled** frame at the render raster, rendered single-exposure through the full CRT
  composite (the cue's look, the project's first-cue profile) by the new `project_thumbnail`
  command, and byte-identical to `owb project render --out --beat <startBeat + transitionBeats>`
  at the same `--res`. The settled beat (`Project::cue_settled_beat`, mirroring the CLI's
  `plan.beat_of(plan.frame_of(...))`) is `startBeat` for a `cut` cue and the first frame past
  the transition window for a `blend` / `morph` cue — a cue's literal first frame is the
  outgoing cue at amount 0. The render runs on the engine worker on a throwaway tube (the
  preview tube, the phosphor history and the PNG-export slots are swapped out and restored; the
  engine transport is pinned to the document's bpm for the render, so a `project_transport`
  preview override neither leaks in nor is lost). The frontend caches thumbnails by a
  fingerprint of everything the frame depends on (raster, document tempo, sample budget and
  path, the first cue's profile, the cue, its oscillation, its scene), renders only the visible
  nine-cue page, one request at a time, and defers while the SEQ transport plays, a live run
  owns the transport or a cue/deck edit is unsaved — a cue edit invalidates its own tile and
  every tile whose cue it changed (a LEN edit moves the following cues' start beats). No new
  SEQ control.
- **Rack mixer stream input (issue #11)** — channel B can be a live audio input: new
  `owb-audio::capture` (`CaptureSource::open(device, fs)`: cpal input stream → ~40 ms stereo
  ring at the device rate, 1 ch duplicated / 2 ch straight / >2 ch first two, integer formats
  normalised, non-finite → 0, stereo-linked resampler to the stream rate when the device
  does not run at 96 kHz, `read()` zero-fills shortfalls and counts underrun, a full ring
  drops whole frames and reports overrun, `status()` for the readout; `input_devices()`
  lists capture endpoints plus WASAPI/macOS loopback endpoints; no new dependency, no
  hardware in the unit tests — a scripted `CaptureProducer` drives the same conversion and
  ring path). The Rack play thread accepts `source = stream` (a missing saved device falls
  back to the default input with the D7 note in `status.mix.deviceNote`; offline renders
  still refuse a stream), the `audio_inputs` command feeds the G MIXER `STREAM` row
  (`#rackMixDevice`, `#rackMixDeviceRefresh`, `#rackMixStreamStat`), and the playing preview
  draws the play thread's last mixed frame (`LiveFrameSlot` → `PreviewRequest.liveFrames` →
  `Engine::preview_live_frame`) while the paused preview stays channel A only.
- **SEQ ↔ Rack: the selected cue's oscillation is the Rack's instrument.** Switching to the
  Rack from SEQ loads the selected cue's oscillation there — its source (text or file), every
  registry value its graph carries (`graph_read_params`, the inverse of `rack_graph` through
  `owb_project::rack::graph_values`: `targets::read` plus `warp.kind` from the warp node's kind),
  its profile / look / motion / mix and its MIDI CC bindings — as the Rack's own param-built
  instrument, so every knob edits it. Rack edits (knobs, source, mixer) mark the binding dirty;
  switching back to SEQ writes the Rack state back into the **bound graph in place**
  (`graph_patch_params` → `owb_project::rack::patch_rack_graph`, issue #9): the source node, the
  warp node's kind and every slot the graph carries are rewritten through `targets::write` and
  the nodes the Rack's chain never builds (`hatch`, `resample`, `select-group`, `morph`) keep
  their slots and edges; a fresh Rack graph (`buildOscillation`) is only the fallback when there
  is no bound graph to patch. One `{op:'oscSet', oscillation}` batch replaces the oscillation in
  place — `Project::set_oscillation`, which validates like `oscAdd` and refuses an unknown name,
  so the cue keeps pointing at it and the deck re-renders the edit. Opening a `.osc` or a bare
  graph JSON on the Rack drops the binding.
- **SEQ opens on an untitled empty `.owb` document** (`project_new`) — the deck no longer
  greys the cue field out when no file is open: SEQ calls `project_new`, which installs an
  in-memory draft (`path` empty, `name: "untitled"`, bpm 120, no cues, no oscillations), so
  `+ OSC` / `IMPORT .osc` add the first oscillation and its cue, `+ CUE` appends another, the
  edits land in memory (`project_save { path: "" }` — `cueAdd` takes `after: null` to append
  to the empty list), and SAVE picks a path and writes the first `.owb`. An empty project is
  still never written: `to_project_json` validates strictly, so SAVE on a cue-less draft
  answers "nothing to save yet". The draft rule is `Project::validate_draft` (every
  `Project::validate` check except "needs at least one cue"; `commit` uses it only while the
  project has no cue yet), `ProjectEngine::new_draft` compiles an empty project, and
  `frame_at` refuses it with a message instead of indexing `cues[0]`. Cue-dependent SEQ
  controls (kind, ease, beats, len, scene/look knobs, delete/move, Play, step, Go live) stay
  disabled until the draft has a cue; the CRT reads `EMPTY PROJECT` and `#wbHint` points at
  `+ OSC` / `IMPORT .osc`.

### Changed

- **One frame bus: the picture is the audio thread's post-mix block (issue #36)** — the Rack
  play thread and the live show thread were each one producer of the graph/document while the
  preview re-evaluated the same surface for the picture (a second tube that could disagree). New
  `owb_project::FrameBus` (`FrameBlock { seq, frame, n, xy, gains, beat }`): the audio thread
  publishes the block it feeds the DAC — post-mix `xy`, the frame index, the gains echo and the
  beat — the sink stays the exact (blocking) consumer, the preview and the Stage read it
  latest-wins (`latest()` + a monotonic `seq` cursor, so a tick with no new block sends nothing),
  and an append consumer reads every block in order (`next_after`/`wait_next`, a
  `BUS_HISTORY`-block window whose `seq` gap names what it missed). `RackRunner` publishes on
  `RackPlayHandle`'s bus for every frame; `LiveRunner::turn` publishes the frame it hands the
  sink (a silence frame when the transport has no beat) on the show's bus, which `LiveHandle`
  shares with the preview. `Engine::preview_live_frame` now deposits the block in the Rack's own
  `sim` (the `live_sim`/`live_rgb` second tube is gone) and `Engine::project_live_frame` deposits
  the show's block in the document's own tube instead of `frame_at` + a second bed read; both
  return the block's gains echo, beat and frame index. The webview sets `liveFrames` while the
  Rack play thread runs (`state.rackPlay.running`) or a live run is active, and the 15 Hz
  `live_status` poll only moves the readouts. Tests: 7 `frame_bus` unit tests (latest-wins,
  sequential order, ring gap, blocking wait, non-blocking publish, seq across `clear`),
  `live_preview_frame_draws_the_block_through_the_rack_tube` (block drawn, echo carried, paused
  frame at the block's index is already current — no reset, no replay),
  `live_runner_publishes_the_post_mix_block_on_the_bus`, the Rack bus test, and the stream/tap
  tests updated to read the block. `docs/architecture.md` §3, `docs/gui.md` and `docs/live.md`
  updated.

- **Docs aligned with the live-tap, take and motion work; README trimmed** — `docs/gui.md` now
  documents the Rack's audio-tap path (the play thread taps channel B pre-mix, latches
  `Oscillation.tap_modulators` once per tap frame, and the preview draws the play thread's
  frames when a file bed with modulators plays), the live run's tap (the `--music` bed pumped
  through `TapPump` before `frame_now`), and the full wire shapes (`RackRequest.tapModulators`,
  `PreviewRequest.loopPlay`/`liveFrames`, `ProjectDoc.scenes` and the oscillator fields,
  `LiveStatus.dry`/`music`/`mixShape`/`mixMusic`, `RenderRequest.cc*`). The Rack preset list now
  names the 14 `MOTION_PRESETS`, `IMPORT .osc` is no longer described as unwired, and the
  CI/suite numbers are the `test` job's 1,548 and the GUI crate's 148 at `65716fa`.
  `docs/project.md` documents the `.osc` `MotionSpec` (preset list, `tracks` wire shape, legacy
  `mode`), `tap_modulators` (oscillation and project level), `camera`, `morph` (nested `target`,
  sweep eases), the SEQ deck thumbnails / jack-bay arm / take recorder in the UI contract,
  `ShowRuntime::fire_row`/`scene` and the tap delegation, and `owb show`'s `--tap` and `--param`;
  its "out of scope" line no longer claims recording and audio output are unimplemented.
  `docs/rack-mixer.md`'s rev-4 line and §10 no longer say slice 3 is unscheduled (issue #11
  landed it). The README is trimmed (449 → 307 lines): the duplicated crate table folded into
  the feature list, the GUI/CLI prose cut back to the docs, and the known limits corrected —
  the audio tap is live-fed and band-scoped onsets fire, `STREAM` capture is in, `rack-mixer`
  slice 3 is in.
- **The replay window is a setting (issue #22)** — Settings → PLAYBACK gains **Replay tail**
  (0–600 frames, default 96, persisted as `replayTailFrames`): the cap on the Rack's fast-seek
  replay window, which still comes from the tube's time constants (`ceil(ln 48 · τ · fps)`, 12
  frames at the default look); `0` never sends `fastSeek`, so every edit replays exactly from
  frame 0. **Exact settle** (0–2000 ms, default 300, `replaySettleMs`) is the idle delay before
  the exact frame replaces the fast-seek frame. The default values reproduce the previous
  behaviour byte for byte; the cap reaches the engine through a `ReplayPolicy` worker job applied
  at boot (`settings.json`) and on Save. `docs/gui.md` states the resulting policy.
- **One shared HTTP/JPEG preview server for `owb view` and `owb scope` (issue #19)** — the
  duplicated latest-frame slot, request parser, three routes (`/`, `/stream.mjpg`,
  `/frame.jpg`), accept loop and JPEG encoder now live once in `crates/owb-cli/src/cmd/mjpeg.rs`
  (`mjpeg::Shared<P: PreviewSite>`, `serve`, `handle_conn`, `stream_multipart`, `sleep_until`,
  `encode_jpeg`); `scope.rs`/`view.rs` keep their pages, encoder wrappers and thread-name
  prefixes (`owb-scope` / `owb-view`). No behaviour change; no test touched (the CLI tests pass
  unchanged).
- **`docs/gui.md` Known limits refreshed against the shipped build (issue #10)** — the
  "No installers" bullet is gone (replaced by the unsigned-installers bullet: NSIS setup
  `.exe`, `.deb`, `.AppImage` ship from `release.yml` on tags; SmartScreen warns, no code
  signing), the B11 hardware row, Stage bullet and screenshots paragraph now describe the
  shipped build. The six `docs/images/owb-gui-*.png` captures (and the README hero) were
  recaptured with a **real engine frame** — `owb render --text OWB --frames 3` (1024², sha256
  `59e83eb2…`), Lanczos-downscaled to the 512² preview raster — instead of the mock bridge's
  synthetic gradient. `docs/release.md`'s stale "no installers" note was corrected to match
  `release.yml` and `tauri.conf.json` (`bundle.active: true`).

### Removed

- **Dormant CLAP plugin crates retired (issue #18)** — deleted `owb-instrument` (6,779 lines,
  68 tests), `owb-show-plug` (5,495 / 62), `owb-mix-plug` (2,380 / 26) and `owb-plug` (1,153 /
  18) from the workspace: no remaining crate depended on them, and their `nih_plug` (git rev
  `41d4866f…`) and `clap-sys` entries are gone from `Cargo.lock` (workspace tests 1,497 → 1,323
  passed, 0 failed). `docs/instrument.md` and `docs/plugin-design.md` are deleted; the
  `owb scope` section moved to `docs/live.md` §Standalone preview; `docs/live.md`,
  `docs/live-design.md`, `docs/mix.md`, `docs/gui.md`, `docs/architecture.md`, `docs/project.md`,
  `docs/rack-mixer.md`, `docs/ui-redesign.md`, `docs/windows.md`, `docs/laptop-test.md`,
  `README.md` and `ROADMAP.md` no longer describe a plugin (retirement notes only). The desktop
  app (Rack / Sequencer / Stage) and the CLI (`owb show`, `owb scope`, the `owb-react` audio tap)
  are the live surfaces; DAW control is MIDI CC, OSC and MIDI clock. The note → scan-loop-rate
  mapping and the plugin-side ring consumer are not salvaged.

### Fixed

- **A MIDI-clock live run on the Settings MIDI-IN port got clock/transport only (issue #70)** —
  when Settings → MIDI IN owned the port a `clock: "midi"` live run shared it through
  `SharedClockPump`, but `spawn_cc_reader` only queued `Clock | Start | Continue | Stop`:
  CC/note messages went to the Rack CC tap only, so a trigger row (`cc 27 -> motion.amp`,
  a `scene` note) never fired and the take stayed empty. The reader now queues every message
  a live `Session::on_midi` acts on — clock/transport, note-on/off and control change — via
  `live_input_message` / `forward_live_input` (queue still bounded at 512, oldest dropped),
  and `SharedClockPump` clears the pre-run backlog when a run attaches so stale input is not
  replayed into the new run. Tests:
  `issue_70_forward_live_input_keeps_clock_notes_and_cc` (filtering + 512 bound) and
  `issue_70_shared_pump_delivers_clock_cc_and_note_to_the_live_session` (shared pump follows
  48 clock ticks to beat 2.0, delivers CC 24 and note 70 to `Session::on_midi`, both `param`
  rows fire and the armed take records both moves; RED-checked by restoring the old
  clock-only filter — both fail). `docs/gui.md` MIDI IN paragraph updated.
- **Releasing REC read `live_take` before the run processed the disarm (issue #71)** — the
  `live_record` command posted `LiveCommand::Record(false)` and returned the snapshot *at the
  time of the call* (still `recording: true`), so the GUI's immediate `live_take` read an empty
  slot, showed `TAKE: NO CONTROL MOVES WERE RECORDED`, hid the take row and lost KEEP until the
  next arm/release cycle. `LiveHandle::command` now follows the command with an internal
  `LiveCommand::Sync` on the same FIFO channel: the run drains it in the same turn after
  applying the command (for a disarm, after `publish_take`), replies with that post-command
  `LiveStatus` (2 s timeout), so `live_record(false)` returns `recording: false` and the take
  is already published for the following `live_take`. Tests:
  `issue_71_live_record_reply_is_the_post_command_status` (fake transport holds the disarm
  30 ms; pre-fix immediate reply fails on `recording: true`) and
  `issue_71_runner_sync_replies_after_the_disarm` (real drain path publishes the take before
  the reply). `docs/gui.md` API table and take-recorder paragraph updated.
- **A cue thumbnail reply that landed during playback painted the tile mid-transport (issue #72)**
  — `pumpSeqThumbs` checked `playing`/live before starting a request but never re-checked after
  the `await`, so a request launched just before Space returned during playback and called
  `seqThumbApplyDom`. The reply is still stored in the cache, but the pump now returns without
  painting while `wbp().playing || liveActive()`, and `seqThumbApplyCached` re-applies the
  visible page's cached entries from the idle pump when the transport stops — so the tile turns
  up after stop without a second request. Verified in headless Chromium against `app/web` with
  the mock Tauri bridge (8/8 checks): a held `project_thumbnail` reply resolved during playback
  leaves the tile dark, stop paints it from the cache with no new cue-0 request, and the page
  fills to 9/9; the same probe on pre-fix `app/web/app.js` fails the dark-tile check (7/8).
  `docs/gui.md` updated.
- **An armed scene jack stayed dead after GO LIVE until ARM was toggled again (issue #69)** —
  `renderSeqJackBay` applies `.is-armed`, `role=button`, `tabindex` and the Enter/Space handler
  only when `trigArm && liveActive()`, and `updateWbLiveUi` never re-rendered the bay, so
  ARM-then-GO-LIVE left the jack with the state it had while the run was off (a mouse click still
  reached `live_fire` since #73, but the armed look, button role and keyboard path were missing).
  `updateWbLiveUi` now tracks the last live-run state the bay was rendered for (`bayLive`) and
  re-renders the bay only on the start/stop transition, not on every 15 Hz status poll. Verified
  in headless Chromium against `app/web` with the mock Tauri bridge: ARM→GO LIVE arms the scene
  jack immediately (class/role/tabindex/click/Enter), stop removes them, live→ARM also arms, and
  a MutationObserver sees zero bay rebuilds over 600 ms of polling; the pre-fix `app/web/app.js`
  fails the two armed-attribute/keyboard checks. `docs/gui.md` updated.
- **Exported MP4s are tagged limited-range BT.709 and the lookup tables are platform-pinned
  (issue #46)** — `pipeline::VideoPipe` streamed full-range RGB24/gray into
  `libx264 -pix_fmt yuv420p` with no colour metadata, so swscale converted with its default
  BT.601 matrix and `ffprobe` on the output read `color_space` / `color_primaries` /
  `color_transfer = unknown`: every player guessed, and a saturated P31 green is where a
  601/709 mismatch shows. The pipe now converts explicitly
  (`-vf scale=out_color_matrix=bt709:out_range=tv,format=yuv420p`), tags the stream
  (`-x264-params colorprim=bt709:transfer=bt709:colormatrix=bt709`, `-color_range tv`) and
  keeps the container byte-reproducible (`-fflags +bitexact`, `-flags:v +bitexact`,
  `-map_metadata -1`, a pinned `-threads 4` — x264's default derives from the host's core
  count and changes the bitstream). The gray oracle raster keeps its previous full→limited
  mapping; the photoreal RGB path is the one whose matrix changes (601 → 709). The tone-map
  and sRGB encode tables were built from libm `exp`/`pow`, which may differ by an ulp across
  platforms at an 8-bit rounding boundary; they now come from `owb-sim::detmath` (Cody–Waite
  `exp`, atanh-series `ln`, `pow = exp(y·ln x)` over IEEE basic arithmetic only) and are
  pinned by an FNV-1a 64 hash of their bytes (`issue_46_tonemap_lut_is_byte_pinned`,
  `issue_46_srgb_lut_is_byte_pinned`) — both tables are bit-identical to the previous
  libm-built tables on Linux. `docs/architecture.md` §10.7 updated.
- **A knob edit on the Rack rewrote the bound oscillation's stored look and materialised a
  mixer block (issue #66)** — the SEQ → Rack → SEQ write-back rebuilt the oscillation through
  `buildOscillation`, which hard-coded `look.slow_tau_ms: 50` (the `OscLook` default — the field
  has no registry id, so the authored value never reached the Rack) and always emitted
  `mix: {...}` (`Oscillation.mix` is `Option`). One touch of `fit.margin` on `hatch-plate` in
  `showcase.owb` therefore rewrote `look.slow_tau_ms` 40.0 → 50.0 and added
  `{"source":"none","law":"smooth","gain_a":0.0,"gain_b":0.0,"xfade":0.0,"mute":false}` to an
  oscillation that had no mixer. The Rack now records the parts of the loaded document it does
  not model (`state.rackOrigin`: the slow tail, whether a `mix` block existed, and the mixer
  state at load — `noteRackOrigin`, set by `bindRackToSeqOsc` and `openOsc`, cleared when the
  Rack becomes a fresh instrument) and `buildOscillation` writes the slow tail back from it; a
  `mix` block is emitted only when the oscillation already had one or the Rack's mixer changed
  since the load (`mixerKey`). A save-after-knob-edit round trip keeps `40.0` and no `mix` key,
  and a mixer the user sets in the Rack still saves. Verified in headless Chromium against
  `app/web` with the mock Tauri bridge (open the showcase → cue 9 `hatch-plate` → Rack →
  `fit.margin` 0.08 → 0.22 → SEQ: the `oscSet` payload carries `look.slow_tau_ms` 40 and no
  `mix` key).
- **Motion Tracks Apply redraws a held frame (issue #67)** — the engine's animation key
  (`Engine::last_anim`) carried the motion request fields (`preset, amp, period_beats, phase,
  bpm`) but not the `custom` track bundle, and `sim_key` does not carry it either, so
  `Apply to oscillation` on a paused frame hit `already_current` and recomposited the cached
  beam: the track was live in `rack_graph` but the picture did not change until the frame
  stepped. `apply_animation` now returns the effective `custom` bundle it evaluated and
  `render_frame` keys on it beside the motion fields (present only for the `custom` preset,
  so built-in presets keep the same key) — which rewinds the simulator and replays `0..frame`
  like any motion parameter change. Regression test
  `applying_a_custom_motion_track_redraws_the_held_frame` (frame 0 differs after a t=0
  `xform.rz` keyframe track is applied; unchanged tracks still reuse the cached frame).
  `docs/gui.md`, `docs/live.md` updated.
- **STREAM capture dropped thousands of frames at start-up (issue #68)** — on a 48 kHz
  stereo input read at the 96 kHz stream rate the capture reported `overruns 2880` and
  `underruns 2912` in ~2 s with `bufferedMs` 23. Two causes reproduced in a scripted model
  of the pre-fix path, both in `owb-audio::capture`: (1) `CaptureSource::open` started the
  cpal stream immediately, and ~100 ms of run set-up before the first `read` overflowed
  the 40 ms ring (4800 − 1920 = **2880** dropped frames) while the drained ring left a
  **23.00 ms** converted backlog (both match the reported numbers exactly); (2) the
  `StereoResampler` look-ahead made the first rate-matched read **32** frames short when
  the ring was not pre-rolled, counted as an underrun. The pre-roll backlog also did not
  hold: the play loop renders its first two frames back-to-back, and the model puts the
  converted buffer at 0 ms on the following paced read — no cushion for callback jitter,
  so late 10 ms device blocks become counted underruns. Now `open` builds the stream
  stopped and the first `read` (`start`) plays it; the resampler is primed with one kernel
  half-width of silence; and a live stream primes its buffer (start-up silence, not counted
  as underrun) until one frame plus one device callback block is buffered (1 s timeout).
  Tests: `rate_matched_48k_stream_at_96k_has_no_dropouts`,
  `startup_priming_absorbs_the_callback_block_beat` (7/10/20 ms blocks, both phases),
  `priming_times_out_to_counted_underruns`. `docs/rack-mixer.md` §2.3 updated.
- **A device-rate fallback resampled the finished frame instead of building at the device's rate
  (issue #39)** — the Rack's live play thread asked `CpalSink` for the request's `fs` (96 kHz)
  and, on a device with no 2-channel configuration at that rate, the sink converted the built
  frame on the producer side (`StereoResampler`, a 24 kHz anti-alias for a 48 kHz device), so the
  frame that reached the DAC was not the frame the 96 kHz budget was computed for: the scan, its
  sample budget and any rate-derived filter had all been built for 96 kHz. `CpalSink::negotiate_rate`
  (with the host-free `resolve_rate`) now answers the same question `open` would — the exact
  rate, or the fallback rate `open` picks — without opening a stream, and `rack_play_start` asks
  it **before** it builds anything: a fallback rate retargets the request to the device's rate
  with the frame rate preserved (`N = round(fs_device / fps)` — 1600 → 800 at 48 kHz for 60 fps,
  a pinned `scan.samples` rescaled like the `samples` fallback) and the sink then opens at that
  exact rate, no converter in the path. `status.requestedFs` / `status.rateFallback` (and the
  audio line's `· 48 kHz device (96 kHz requested)`) report the fallback, every
  `rack_play_update` snapshot is retargeted to the negotiated rate, and an `open` that would
  still resample after negotiation is refused instead of played. The producer-side resampler is
  now out of the live Rack path: a caller whose frames are already fixed at another rate (a WAV
  through `owb play`) keeps it. Tests: `resolve_rate` (96 kHz
  request on a 48 kHz-only device), the retarget (96 kHz / 1600 → 48 kHz / 800, same fps, pinned
  budget rescaled), and a runner pinned to 48 kHz building device-rate frames and reporting the
  fallback. `docs/gui.md`, `docs/rack-mixer.md`, `docs/windows.md` updated.
- **Live Rack audio was paced by a wall clock, not by the DAC (issue #35)** — the play thread
  held its producer `LEAD_S = 0.1` (a 100 ms cushion) ahead of the device and the sink kept its
  library-default ring (682.7 ms of stereo at 48/96 kHz), so a knob change was adopted up to
  ~100 ms ahead of the output while `rack_play_status.bufferedMs` reported a fill nothing used.
  The live sink is now sized from the frame (`rack_ring_ms`: 4 frames, floored at 4096 frames —
  66.7 ms at 60 fps / 96 kHz) and the loop paces on the ring **fill** (`fill_target_slots`:
  2 frames, or one device callback block when larger), so `bufferedMs` reads 1–2 frames and a
  control change is audible within one or two frames. `RackPlayStatus.latencyMs` (audio line
  `· <ms> ms`) reports ring fill + the device's own lead, which `CpalSink` now records from the
  previously discarded `OutputCallbackInfo` (`playback − callback`) along with the callback's
  block size (`block_frames()`); the callback telemetry and the ring-sizing policy
  (`ring_slots`, `default_ring_slots`) are unit-tested, and the "half a second" ring comments are
  corrected to 682.7 / 743.0 ms. `owb play`, `owb project play` and the SEQ live transport keep
  their ring-paced / lead-paced models unchanged (#49 owns the fuller latency telemetry).
- **SEQ's nameplate LCD and `RACK │ SEQ` rocker sat a keycap off the Rack's, and the live
  config drop-downs clipped their option text** — the Rack header key cluster is
  `rocker · OPEN · SAVE · RENDER · STAGE · RESET · DEV` (7 slots) while SEQ had 6 (no
  `RESET`), and the LCD slot is centred in the space left between the brand and that cluster:
  one keycap narrower moved the LCD ~30 px and the rocker one keycap left on SEQ. SEQ now
  carries an invisible `RESET` slot (`#seqResetSlot`, `visibility: hidden`, not focusable) so
  both clusters are the same width and the LCD and rocker line up across surfaces. On the live
  config selects (`#wbClock`, `#wbMidiPort`, `#wbQuantise`, `#wbDevice`) the `9.5px/1` type
  made the open list's rows 9.5 px tall and clipped the glyphs' lower half; the controls get a
  `1.35` line box and the option rows `11.5px/1.6` (`app/web/show.css`).
- **Rack preview froze while modulating a 3D-transform (or any signal-class) knob during
  playback** — `fastSeek` was suppressed while the transport ran (`fastSeek: !playing && …` in
  `buildPreviewSnapshot`, `app/web/app.js`), so every drag tick rebuilt the Rack graph and the
  engine took the exact path: the graph recompiled, the simulator reset and frames 0…k were
  replayed (~1.7–2 ms per frame at 512² — a 100–240 ms stall per tick at loop frames 60–119).
  The audible `rack_play` thread renders its own loop, which is why the audio stayed clean
  while the picture froze. Signal-class drags now always carry `fastSeek: true` — the backend
  replays only the phosphor's visible tail (12 frames at the default look) — and the 300 ms
  idle converge to an exact replay is deferred while the transport runs (an exact replay from
  frame 0 mid-playback would stall the loop); Space-stop and Export PNG still send the exact
  `fastSeek: false` frame. `docs/gui.md` (*Edit classes and fast seek*) updated.
- **Paused look edits took ~48 ms against a 20 ms budget** — `writeParam` put every `look.*`
  edit (exposure, bloom, halation, persistence) behind a 30 ms coalescing window and a
  `requestAnimationFrame` flush, so an edit that was already committed (pointer release, LCD
  entry, keyboard step) waited out the drag window before the exact frame was requested. The
  30 ms window now applies only while the knob is under the pointer (`editState.knobDrag`), a
  committed edit schedules the exact frame immediately, and `noteParamCommit` flushes the
  queued `set_param` instead of waiting for the next animation frame (#8). Headless harness:
  paused exposure edit → frame 37.7 ms median before → 15.1 ms median after (n=48, p95
  19.9 ms); steady-state DOM cost unchanged (0 layouts / 0 recalcs per second). `docs/gui.md`,
  `perf/RESULTS.md` (2026-12-29 section) and `docs/laptop-test.md` updated.
- **The scan's post-processing no longer repairs the picture after the fact (issue #43)** —
  three defects in `owb-scan`, all where a filter re-made the frame instead of preserving it:
  - *Closed strokes lost their final arc.* `resample_stroke` sampled a closed stroke at
    `s = j/count · L`, so the last sample sat one step short of the start and the following
    transition jumped to the *next* stroke's start — the loop's last arc (`Lᵢ/nᵢ`) was never
    emitted. A stroke's block now spans its whole length with both ends included
    (`s = j/(count−1) · L`), so a closed stroke's last sample lands on its own start and the
    loop closes inside the block. A closed stroke starved to two samples (the allocation
    floor) splits the loop at `L/2` instead, since two points cannot both cover a loop and
    return to the start. Pinned by `scan_closed_stroke_closes_the_loop` (401 samples on a unit
    square: corners hit, last sample at the start, drawn length = the perimeter 4) and
    `scan_closed_stroke_draws_its_final_arc_at_low_budget` (five samples cover the whole
    perimeter; two samples do not collapse).
  - *The prefilter was not circular.* `prefilter` ran a forward and a backward one-pole as if
    the buffer were an open line, seeded on its first/last sample, although a frame is a
    closed loop: sample 0 and the seam sat in the start-up transient while the interior was
    at steady state. Both passes now start from the loop's **periodic steady state**, computed
    in closed form (`s = a · Σ bⁿ⁻¹⁻ⁱ xᵢ / (1 − bⁿ)`, Horner + `expm1`), so the seam is
    filtered like the interior and the result is invariant under rotating the frame. Pinned by
    `prefilter_is_circular_and_exact_over_the_seam` (100 whole cycles: every sample, sample 0
    and the wrap included, matches the analytic `|H|²` gain to 1e-9) and
    `prefilter_treats_the_frame_as_a_cycle` (rotate-then-filter = filter-then-rotate).
    DC stays at 1.0 to within 1e-12.
  - *The slew limiter rescaled the whole frame at the seam.* `slew_limit_closed` ranked the
    closing step as just another over-long step and, when the seam exceeded
    `p.slew_limit`, scaled the entire frame about its sample centroid by `max_step / seam`. A
    local seam violation — typically a closing transition the gap budget under-samples — was
    therefore a global amplitude change that breathed as the closing jump changed (a 1.0-unit
    closing jump at `max_step = 0.01` shrank the whole figure 100×). The limiter now closes
    the seam **only out of the slack the two steps touching it already have** (each endpoint
    moves by at most `max_step · (1 − 1e-4) − step`, so no adjacent step can be lengthened
    past the bound) and is all-or-nothing: a loop that cannot afford the repair is returned
    exactly as the open-path pass left it, never rescaled. A closing transition the gap
    cannot pay for (`jump / (gap + 1) > max_step`) keeps its over-long seam, which
    `probe::measure` / `seam::probe` report — sizing the gap by jump distance is #38. This
    supersedes #15's "always bound the closing step": the frame's size is not spent on it.
    Pinned by `slew_limit_closed_never_rescales_the_frame_for_the_seam` (bit-identical to the
    open-path result), `slew_limit_closed_closes_the_seam_from_local_slack` (seam closed, no
    new violation, only the two seam endpoints moved) and
    `issue_43_slew_limit_keeps_the_figure_and_reports_the_seam`. `docs/architecture.md` §7
    steps 4 and 7 updated.

## [v0.3.0-beta.1] - 2026-12-28

### Added

- **Installers** — `release.yml` now bundles and publishes `owb-<ver>-windows-x86_64-setup.exe`
  (Tauri NSIS: per-user install, no administrator prompt, Start Menu shortcut, uninstaller,
  WebView2 bootstrapper only when the runtime is missing), `owb-<ver>-linux-x86_64.deb`
  (WebKitGTK/GTK dependencies declared) and `owb-<ver>-linux-x86_64.AppImage`, each with a
  `.sha256`, beside the unchanged portable `.zip`/`.tar.gz` archives. `bundle.active` is `true`
  in `app/src-tauri/tauri.conf.json`; the workflow installs `@tauri-apps/cli@2.13.1` (matched to
  the `tauri` crate) and gained a `workflow_dispatch` trigger that builds and uploads the
  artifacts without publishing a release. Binaries are still unsigned (SmartScreen *More info →
  Run anyway*). README install section rewritten around the installers.
- **TEK-2400 plate interface** — the desktop GUI is rebuilt on one instrument-plate design
  (`app/web/plate.css`, `plate.js`, `rack.css`, `show.css`, `stage.css`, `dialogs.css`):
  shared tokens and a base reset, a nameplate carrying the surface rocker `RACK │ SEQ` and the
  `OPEN` / `SAVE` / `RENDER` / `STAGE` / `RESET` / `DEV` keys, an editable LCD, registry-built
  plate knobs and rockers, panel legends, a 26 px status strip per surface, and sheets on the
  same plate. There is no top bar and no bottom status bar; the old `styles.css`, the legacy
  toolbar/status-bar DOM, `#btnProjectView`, `#devToggle`, `#footVersion`, `#footMsg` and the
  header gear are gone (dead markup, CSS, JS and constants removed; selector audit 321 ids,
  0 duplicate, 0 missing; `node --check` clean). The `?` key map and the `D` drawer keep every
  shortcut; `S` is the Settings key.
- **Rack on the plate** — panels A SOURCE (`TEXT │ FILE`, LCD glyph edit, import picker/drop),
  B SHAPE (fit/transform rows + the `▸ 3D TRANSFORM` disclosure with the 12-parameter transform,
  warp and camera rows), C MOTION (presets with amp/period/phase, loop key), D SCAN, E SCREEN ·
  LOOK (preview only; look rows, Scope/Oracle, profile, Reset Look defaults), F OUTPUT/flow
  facts, G MIXER and the CRT with OSD, transport and status strip. Every knob drags, takes
  arrow/PageUp/PageDown/Home/End keys and exact LCD entry; `RESET` calls `reset_params`;
  `LOOK DEFAULTS` resets the look ids only.
- **Rack mixer and audible play** — `G MIXER` edits the document `mix` block (`mix.gain_a`,
  `mix.gain_b`, `mix.xfade`, `mix.law` linear/equal-power/smooth), channel B source
  `OFF │ FILE` with a stereo WAV bed picker, the monitor mute (`M` key / `MUTE`), and an audio
  status line. `Space`/Play starts both the preview and the audible `rack_play_start` thread
  (cpal sink or dry null sink; 5 ms `RampedGains` per-sample ramp on gain/mute changes;
  `rack_play_update` coalesces snapshots, `rack_play_mute` ramps mute, `rack_play_stop` joins,
  `rack_play_status` reports underruns and the mix echo). `.osc` documents gain the `mix` block
  (absent = off, old documents round-trip byte-identical); `RackRequest` carries `mix` into
  `render_rack` and the play thread; `owb project render --music` and the CLI keep their rules.
  The `STREAM` source is not offered until capture is built.
- **MIDI CC control** — engine: a lock-free `CcTap` (16 × 128 latest values, per-slot sequence
  numbers, `MidiPump` draining), `Oscillation.cc_bindings` (serde default, old documents
  byte-identical), `validate_cc_bindings` (signal-class ids only, CC 20–23 reserved for the
  mixer, no duplicate CC), and `apply_cc_overrides` mapping 0–127 onto each spec's min..max.
  App: `midi_ports`, `midi_learn`, `midi_learn_status`, `midi_bindings`, a Settings **MIDI IN**
  section (enable, port, refresh; persisted as `midiInEnabled` / `midiInPort`), right-click
  learn on Rack signal knobs (LEARN sub-mark, `CC n` mark, unbind, reserved/non-signal refusal,
  `Esc` cancel), the `CC BINDINGS` drawer section, per-frame `cc` echo in the preview header
  with fast-seek while CCs arrive and one exact replay 300 ms after the last, and CC overrides
  on the audible Rack thread through the same 5 ms ramp.
- **Sequencer (SEQ) surface** — the `.owb` workbench on the plate: cue field with cue
  add/remove/reorder plus kind (cut/blend/morph), ease, beats and length edits sent as one
  coalesced validated `project_save` op batch (snapping back with the engine message on a
  refusal); scene signal overrides for `fit.margin`, `warp.amount`, `motion.amp`,
  `motion.period_beats` (creating `<oscillation>-scene` on first edit); scene Look rows stored
  in the document, or preview-only per-cue Look overrides when the cue names no scene; the
  jacket/trigger sheet with action rows and read-only pass-through rows saved verbatim; live
  config (dry, internal/MIDI clock, MIDI port refresh, OSC port, quantise, output device,
  music-bed disclosure, live readout); guarded Go live / Stop (`G`); nine-module proportional
  sequence deck with ruler/scrubber/carriage, paging, cue jump keys `3`–`9`, BPM 20–300, loop
  (`L`) and quantise cycle; a dedicated SEQ CRT/OSD and status strip.
- **Stage surface** — full-viewport dark ground with a 590×602 bezel, 512×512 phosphor glass
  and a contain-fitted canvas driven as a third preview-worker target (`rack`, `project`,
  `stage`); HUD with live dot, scene → cue, beat/bar, quantise, fps and MUTED marker that
  auto-fades after 5 s (`H` toggles); `F` toggles fullscreen through the new `set_fullscreen`
  command (webview window `main`, fallback `requestFullscreen`); `Esc` returns to the previous
  surface; failed renders keep the last frame and show the error badge.
- **Render sheet** — the full-definition render dialog rebuilt on the plate with its eight
  sections and 36 ids: source `SEQ timeline (.owb)` / `Rack loop`, output `Audio + video
  (WAV + MP4)` / `Audio only (WAV)` (AV disabled with a note when `render_capabilities` says
  `ffmpeg` is missing), raster 512²/1024²/2048²/4096², frame rate 30/60/120 fps (stream rate =
  fps × samples/frame), read-only MIXER line, Rack LOOP repeats 1–8 with readout and
  motion-off note, destination picker with derived `.wav`/`.mp4` list, progress bar/stage/
  elapsed/ETA/state tag/result/outputs, Render/Cancel/Close. One job at a time on its own
  thread; `render_start`/`render_status`/`render_cancel`; a cancel or failure removes partial
  outputs. The render itself is the shared `owb-cli` lib API (`render_project_file` and
  `render_rack`) so the GUI matches `owb project render` and the Rack preview frame for frame.
- **Settings sheet, key map, drawer** — Settings restyled with AUDIO (device + refresh + note),
  MIDI IN, PLAYBACK (raster 256/384/448/512/640/768, fps 1–60), SCREEN (look rows, blanking,
  Scope/Oracle, profile, Reset Look defaults) and VERSION, with Save/Reset/status persisted in
  `settings.json` (`get_settings`/`save_settings`; normalizes raster 128–1024 and fps 1–60,
  writes atomically, loads an old 1024 as 768); `?` key map lists Rack / SEQ / Stage columns;
  the drawer keeps its sections plus `CC BINDINGS`.
- **Preview worker and edit classes** — `app/web/preview-worker.js` owns one `OffscreenCanvas`
  per target and draws newest-wins once per animation frame, acknowledging frames
  (`preview_ack`); preview frames travel as `[u32 header_len][header JSON][RGBA8]` through
  `preview_start`/`preview_update` (Rust names `cc_preview_start`/`cc_preview_update`, wire
  names unchanged, Rack header wrapped with the CC echo). Signal-class edits use fast-seek with
  the `MOD · SEEK` tag; look/screen edits coalesce 30 ms and composite one exact frame; export
  and pause never use fast-seek; `Export PNG` (`E`) pins the shown frame index.
- **Perf and docs** — `perf/gui_profile.py` points at the plate ids (Rack boot, source LCD edit,
  shape/3D, motion, mixer, play, settings, render, CC learn, SEQ cue field, stage);
  `perf/RESULTS.md` gains the plate budget section (frame period p50/p95 16.7/17.1 ms, 59.90
  sent / 60.15 drawn fps, 262 144 B/frame, 0 layout recalc, 3.44 % TaskDuration, fast-seek drag
  medians 19.1/18.9/20.6 ms, paused look edit 47.5 ms over budget, CC probe n/a without hardware).
  `docs/gui.md`, `docs/laptop-test.md`, `README.md`, `docs/ui-redesign.md`, `docs/mix.md`,
  `docs/project.md`, `docs/live.md`, `docs/windows.md`, `docs/rack-mixer.md` updated; six new
  screenshots at 1440×880 (`owb-gui-rack/sequencer/stage/render/settings/drawer.png`) replace the
  old UI set and mockups.

- **SEQ `+ OSC` / `IMPORT .osc`** — the SEQ cue field can put a new oscillation into the open
  `.owb`: `+ OSC` (`#seqOscAdd`) snapshots the Rack's current instrument, `IMPORT .osc`
  (`#seqOscImport`) takes an `.osc` file through the new `pick_file` kind `osc` → `osc_open`.
  Both send one `project_save` batch — `{op:'oscAdd', oscillation}` then
  `{op:'cueAdd', after:<selected>, oscillation:<name>, lengthBeats:4, transition:cut}` — and
  select the new cue. New `ProjectEdit::OscAdd` (`oscAdd`) → `Project::add_oscillation` /
  `unique_oscillation_name` in `owb-project`'s `cue_edit` (a duplicate or blank name, an
  unknown profile, an invalid look/motion/mix is refused and nothing changes); the app also
  compiles the graph against the catalog and checks its imports before the write. Names are
  made unique `base`, `base-2`, `base-3`… (`uniqueOscName`).
### Changed

- **GUI tweak pass** (laptop-build review): the plate reclaims its dead border — inset 12→5 px,
  padding 16/18→9/12/8, nameplate 58→46 px — and the three Rack columns no longer scroll from
  1440×880 down to 1366×768 (panel rhythm tightens at ≤800 px height; the CRT glass shrinks
  with the window instead of pushing a scrollbar: `width: min(512px, 100%, 100vh − 302px)`).
  The black `OWB 2400` nameplate tag is gone: both surfaces read `OWB` /
  `OSCILLOSCOPE WORKBENCH`. The SEQ status strip drops the boxed `MIX` readout (it moved to
  the drawer's `SEQ · CUE FACTS` `Mix` row, `#wbCueMix`, fed by `seqMixSummary`) — both strips
  are now the same four cells from `plate.css` at 26 px with no per-surface type overrides; the
  SEQ LCD uses its full 520 px slot (`max-width` unclamped from the shared 446 px). Plate
  switches (`plate.js`) drag across a 14 px detent with pointer capture, take the wheel, cycle
  on click and have wider hit areas; the knob skirt is a smooth 4-lobe conic sheen instead of
  a 1 px knurl (the speckle at 27–34 px caps).

- **Show is now Sequencer (SEQ)** throughout the GUI and docs: the `Rack │ SEQ` rocker, SEQ
  surface, stage and drawer copy. The command handler exposes 46 commands: the original 29 names
  unchanged plus 17 additive ones (`osc_open`, `osc_save`, `preview_start`, `preview_update`,
  `preview_stop`, `preview_ack`, `rack_play_start`, `rack_play_update`, `rack_play_mute`,
  `rack_play_stop`, `rack_play_status`, `midi_ports`, `midi_learn`, `midi_learn_status`,
  `midi_bindings`, `set_fullscreen`, `project_transport`).
- `AppSettings` gains `midiInEnabled` / `midiInPort`; `save_settings` applies the MIDI input
  open/close to the CC runtime.
- The Rack graph is built per request by `rack_graph` from the registry values (source →
  reflect → fit → 12-param transform → warp → camera → scan) with `motion.*` evaluated at the
  frame's beat; there is no morph node in the Rack. `RackRequest` carries an optional `mix`.
- Preview defaults: raster list up to 768², fps range 1–60 (Settings); Settings load clamps old
  values. Rack status strip shows `READY · LOOP ON · 120 FR` and the file/tempo cells; SEQ
  status strip carries cues/beats/loop, file, dirty `•`, MIX chip and muted badge.
- The developer drawer now has twelve sections (adding `CC BINDINGS`); the trigger sheet and
  key map are plate sheets; error surfaces are the shared banner plus Rack chip/strip and Stage
  badge.
- `perf/gui_profile.py` step ids and paused-edit selectors follow the plate (`#rackGlyphSlot`,
  `[data-param="look.exposure"] .pl-knob`, `#settingsDialog`, sequence deck/cue field ids).

### Fixed

- **Plate layout and chrome fixes** (tweak pass): the status LED's ring and glow are no longer
  clipped by `.pl-status-msg` (`overflow` moved to `.pl-status-text`; only the message text
  ellipsizes); `START`/`END` value slots are vertically centred in their boxes
  (`.pl-slot { align-items: center }`); the SEQ LCD no longer ellipsizes `BEAT n / total` and
  the cue line; the Rack columns fit without scrollbars at 1366×768 and above.

- **SEQ `AFTER THIS CUE` list still clipped by the deck (B05 follow-up, `main` at `3641d7b`)** —
  `.sd-cue` is a grid item with `min-height: auto`: its content grew the 340 px `.sd-upper` row
  to 398 px, so `#seqAfterList` (already `overflow-y: auto`) was cut by `#seqDeck` and never
  scrolled at 1440, 1280 or 1120 px wide. `min-height: 0` on `.sd-cue` keeps the deck at
  340 px and the list scrolls (68 px box / 126 px content, 4 rows + `… N more cues` + loop).
- **Rack LCD exact entry kept the old parser (knob contract, `main` at `3641d7b`)** — the Rack
  registry knobs went `commitParamText` → `parseParamText` (`app/web/app.js`) with a non-anchored
  regex and a snap grid anchored at `min`, so `12abc` / `0.11abc` were accepted as 12 / 0.11 and
  a value on a min≠default grid snapped wrong; the fixed `parseNumber` in `plate.js` only served
  the SEQ knobs. `OWBPlate.parseNumber` is exported now and used by `parseParamText`, the
  editor opens from the bare number (never the `0°` plate format) and the snap grid is anchored
  at the spec default, clamped after the snap (`docs/gui.md` "Knob contract").
- **GUI defect pass — laptop reports at `c936338` (49 findings, B01–B49)** — fixed in five
  commits merged to `main` (PR #1, `ad1a212`). Layout and contrast: Rack grid tracks
  `minmax(300px,340px) minmax(0,1fr) minmax(300px,330px)`, columns scroll, the SEQ upper deck
  drops to a scrolling after-list at ≤1320 px, the centre CRT scales instead of clipping,
  `show.css` fonts raised to 9 px, the 3D disclosure body is capped and in-flow at ≤800 px
  height, the LCD row ellipsizes and the status strip no longer overflows. Readouts: the
  playing header now drives the beat/OSD/cue readouts (~15 Hz), the bar readout clamps at the
  last beat and the Stage HUD uses the document meter; a new engine-only `project_transport
  { bpm, looping }` command puts BPM/LOOP edits on an open preview without writing the file.
  Widgets: `parseNumber` end-anchored (trailing junk refused, single comma accepted), knob snap
  anchored at the default with clamp after snap, Home/End to the ends, LCD entry grows its input
  and restores focus to the sheet/control it came from, rocker rollback on a refused
  `onChange`, knob exact entry on `Enter` / value-slot click and horizontal drag. Keyboard and
  focus: the Trigger Map sheet owns the keyboard, `?` opens Key Map from the base layer only,
  the four modal sheets take focus and trap Tab (restoring the opener on close), range sliders
  no longer swallow shortcuts, Space/Enter on a focused LCD opens the editor only, and a
  surface-switching rocker focuses the new surface's rocker. State layer: opening a `.osc`/
  graph JSON stops the audible play thread and clears an accepted discard; concurrent
  bpm/loop/trigger edits survive an in-flight cue-edit reply; cancel/refusal of MIDI learn
  restores the LCD and a silent cancel still disarms the backend arm; SEQ knobs ignore
  right-click; SAVE refuses `.osc` too; the transition BEATS knob grows its max for longer
  loaded transitions; a custom graph refuses audible Play and the Rack render with an explicit
  message; a failed `live_stop` clears the local running flag; the live run locks Prev/Next,
  arrows/Home/digit jumps, `L` and rail clicks; trigger `+ROW` is inert without a project;
  `showError` also writes the drawer Session Log (deduped).
- **Rack advanced blanking row** — opening the screen disclosure referenced a non-existent
  constant; it now points at `RACK_ADVANCED_SCREEN_IDS`, so `scan.blanking` is wired instead of
  throwing during Rack init.
- **`owb-project` cross-cue morph indexed `cue_osc` twice** (`ProjectEngine::frame_at`): the
  morph branch passed resolved oscillation indices into `morph_frame`, which indexes
  `cue_osc[incoming_cue]` again — wrong side when the oscillation list is not in cue order, and
  an out-of-bounds panic when an oscillation index exceeded the cue count. Tests:
  `morph_is_resolved_by_cue_not_by_oscillation_order`,
  `morph_with_more_oscillations_than_cues_does_not_panic`,
  `a_timeline_with_unsorted_oscillations_matches_the_sorted_one`.
- **`owb project play --dry` sampled frame k at the frame start** (`k·bpf`) instead of the
  documented centre `(k + 0.5)·bpf` the offline render and mix plugin use; the dry clock now
  takes half a step before frame 0 so `--dry --music` frame k equals `project render --music`
  frame k (test `dry_frame_k_is_rendered_at_the_frame_centre`).
- **`CpalSink` resampler flush** emitted the last converted chunk twice instead of the
  converter's tail; `write` now clears the scratch after queuing (tests
  `write_clears_the_scratch_and_flush_emits_the_converters_tail`,
  `slots_for_is_an_upper_bound_on_the_converted_frame`).
- **`owb-mix-plug` deterministic offline bounce**: on a ring miss the callback renders
  `frame_at((k + 0.5)·bpf)` inline through a `FrameSource` instead of repeating the last frame;
  `rt::grid_beat` is the one grid rule shared by producer and inline path, so ring frames and
  rendered frames are bit-identical (tests `a_missed_frame_is_rendered_at_the_frame_centre_not_repeated`,
  `the_frame_source_does_not_change_the_output`, `grid_beat_is_the_offline_render_beat`).
- Docs corrected: `docs/instrument.md` Known limits (host automation is effective for the five
  live `inst.*` params only; the instrument plays the beat-0 frame loop, not the timeline),
  `docs/live.md` Known limits (the Show plugin has no in-DAW observable and qtractor feeds MIDI
  only to MIDI-track chains), `docs/gui.md` dry mode; `docs/mix.md`, `docs/project.md`,
  `docs/live.md` stale "not wired yet" statements removed (motion rows, scene signal, cue
  edits, Stage worker path).
- The Rack's `Advanced` screen row, motion rows state gating and the drawer/graph/session
  refresh-on-open behaviour are kept; dead controls that only rendered disabled with a
  `not wired yet` note were removed (Export menu WAV/MP4 items, legacy Warp block, disabled
  Animation select, Rack Morph group, duplicate preview raster/fps selects, Raw camera section,
  redundant Settings footer Close), rather than left disabled.

### Removed

- `app/web/styles.css` (1,253 lines) and the top-bar/status-bar DOM, dead JS helpers and dead
  constants it served.
- The old live-showcase demo directory under `examples/` (its `.owb`, `.osc`, assets, bed and
  event scripts); its old-document fixture is kept as `examples/legacy-opener.osc` for the
  round-trip tests, and the two render tests now point at
  `tests/data/showcase/showcase.owb` (1600 samples/frame; the `30 fps × 1600 = 48 kHz`
  assertion is unchanged).
- Old UI screenshots and design mockups in `docs/images/` (`mockup-*.png`,
  `owb-gui-rack-1120.png`, `owb-gui-show*.png`, `owb-gui-windows.png`,
  `owb-gui-live-windows.png`, `owb-social.png`); every remaining image is referenced by a doc.

### Performance

- **Plate preview** (headless Chromium, mock bridge, 1440×880; `perf/RESULTS.md` §GUI plate):
  frame period p50/p95 **16.7 / 17.1 ms** (max 19.3), **59.90 sent / 60.15 drawn fps**,
  transport/IPC 0.088/0.088/0.2 ms, draw 0.097/0.10/0.2 ms, 262 144 B/frame, 0 layout/style
  recalcs, TaskDuration 3.44 %. Signal-class drags (`fit.margin`, 24 samples, fast-seek) medians
  19.1/18.9/20.6 ms, max 35.3 ms. Paused exposure edit is **47.5 ms**, over the 20 ms budget
  (30 ms look coalescing + exact frame); paused rotate edit 28.0 ms (fast-seek).
- **Animated Rack playback** — `RenderRequest` carries optional motion fields
  (`motionPreset`/`motionAmp`/`motionPeriodBeats`/`motionPhase`/`bpm`) and
  `Engine::apply_animation` evaluates the registry motion tracks at the frame's beat, writing
  the transform node params in place; playing a preset no longer rebuilds the graph, recompiles
  the plan and replays 0..frame every tick (Orbit frames 77–119: 739 ms backend / 712 ms
  advance at 0.92 fps → 9.4 ms / 0 ms at 10.0 fps, byte-identical to the baked graph for six
  presets × three frames).
- **Less work per frame / per edit** — the session log rebuilds only while its section is open,
  the Graph JSON textarea pretty-prints only while open, slider drags keep one `set_param` in
  flight per parameter, paused renders request the debug trace only while the debug section is
  open, and the preview worker decouples pixel draw from DOM/overlay work.

### Tests

- `cargo test --workspace`: **1,482 passed, 0 failed** at the last full gate, plus 191
  link-feature tests; `owb selftest` ALL PASS (9/9); `cargo metadata --locked` clean. The GUI
  crate's own suite (`app/src-tauri`, 126 test functions at this tree) runs in the `windows`
  and `app-linux` CI jobs.
- Static: `node --check` on `app/web/app.js`, `plate.js`, `preview-worker.js`; selector audit
  321 ids / 0 duplicate / 0 missing; 349 functions / 0 dead; `perf/gui_profile.py --self-test`
  exits 0.
- Headless harness (mock bridge): six 1440×880 captures, boot/SEQ/Stage/Render/Settings/drawer
  probes, render job DONE with WAV+MP4 names, help/settings/stage/SEQ trigger/SEQ save flows,
  zero console errors. The laptop run sheet (`docs/laptop-test.md`) carries the hardware checks
  that need audio, MIDI, ffmpeg, fullscreen and 125 % scaling.

## [v0.2.0-beta.1] - 2026-12-26

First public beta release: `owb` CLI, `owb-gui` desktop app, `owb-instrument` and
`owb-show-plug` CLAP plugins, and the pre-release app fixes from the audit below.

### Fixed (desktop app, pre-release audit)

- **Show trigger map preserved on save**: the trigger table keeps each row's original JSON
  and only overlays the fields it can edit; rows it cannot edit (`scene`/`param` actions,
  `osc`/`audio` sources, `cc` thresholds, `quantise`) are shown read-only and saved
  verbatim instead of being rewritten to `note 0 -> next`.
- **Custom graphs without an `xform` node render**: the Rack animation no longer requires
  a node literally named `xform`; a graph with any other transform name (or none) renders
  and `xform.*` edits on it are harmless.
- **Open dialogs follow the format**: the Rack's Open offers graph JSON (`.json`,
  `.owbproj`), the Show's Open offers `.owb`; picking an `.owb` from the Rack opens it as a
  Show document instead of failing as graph JSON.
- **Atomic saves**: `.owb`, graph JSON and PNG exports write to a sibling temp file and
  rename over the target, so a failed or interrupted write never truncates an existing
  file.
- **Rack preview state**: the Rack graph memo key includes the source text (no more
  preview one edit behind), and a `rack_graph` error stays visible instead of being
  hidden by the previous frame.
- **Panic recovery keeps your work**: a render-worker panic resets only the render caches;
  the open project and the parameter values survive.
- **Rack Reset with a custom graph**: manual transform edits made after a Reset are no
  longer discarded on the next compile.
- **Export PNG on Show/Stage** writes the visible project frame (the project frame is
  recorded as the last rendered image alongside the Rack frame).
- **Live transport state**: a timed-out or dead live start publishes a stopped status (no
  stuck LIVE pill), distinguishes the timeout from an exited thread, and Go live saves
  pending Show edits first.
- **Render error recovery**: an error during replay/evaluation clears the replay key so
  the next successful render does not double-expose frames.
- **Parameter and settings robustness**: `set_param` is atomic on failure, a corrupt
  `settings.json` is kept as `settings.json.bak` instead of being overwritten, the project
  document reports its clamped render resolution, `save_project` validates import nodes,
  the preview downsampler no longer double-counts boundary rows for non-integer ratios,
  `ProfileInfo` uses `phosphorTauMs`, and save dialogs append the requested extension.
- **Scene Look edits** target the cue being rendered (the playhead's cue while playing),
  not the row selected in the cue list.
- **Unsaved Show edits**: the context label marks unsaved changes (`•`), replacing the
  document asks for confirmation, and space on a focused button activates the button.
- **Error surface**: the error banner is visible over Rack, Show and Stage; Show, live and
  parameter failures report there instead of only in the status line.
- **Registry and settings as one source of truth**: `look.kind`, `profile.kind`,
  `render.raster` and `render.preview_fps` are registry parameters that the static
  selectors and the Settings dialog read and write, the legacy Warp controls are synced
  from them, and Settings raster/fps reach Show and Stage.
- **Show/Stage UI**: Stage entered from the Rack shows the Rack frame (or a hint when
  there is nothing to draw), cue lengths are editable and saved, the Height slider uses
  the registry bounds, `1`/`2` switch surfaces and `G` toggles Go live in the Show, BPM is
  clamped to 20..300, and the cue morph marker / dead styling hooks are cleaned up.
- **Tests**: the GUI crate's suite grew from 55 to 76 tests covering the items above
  (`project_trigger`, `resolve_trigger`, `load_project`/`save_project`, trigger-row
  round-trips, atomic writes, panic recovery, Rack Reset, Show export and more).

### Added


- **Parameter registry (`owb-params`)**: one table and one resolver for every
  numeric parameter of the stack. New leaf crate `owb-params` holds a 58-entry table (43
  `signal`, 9 `screen`, 6 `verb` ids) with `ParamClass` (a signal param feeds the XY audio, a
  screen param only the simulated display, `verb` the `owb-show` host actions `show.scene` /
  `show.next` / `prev` / `go` / `hold` / `resume`), derived `ParamKind`
  continuous/stepped, validation (id grammar, unique ids, ranges, 0-based stepped
  index lists, no automatable screen entry) and the shared clamp/default `resolve`. Layered
  precedence lives in `ParamStore` (`Layer::{Base, Track, Automation, Trigger, Manual}`, dense
  per-layer rows, highest present layer wins, `release` resumes the one below, `snapshot` for
  scenes). CC-learn (`CcBinding` / `CcLearn` / `apply_cc`) maps a 7-bit CC onto a registry
  param and writes `Layer::Automation`. `owb-control` parses `/owb/param/<group>/<name>`
  (`to_param`, clamped through the spec, routed as the existing `EventKind::Param`).
  `owb-graph` module `ParamSpec`s now carry a class and map to registry ids
  (`owb_graph::modules::PARAM_REGISTRY_IDS`, pinned by a parity test). The Tauri app exposes
  `param_registry()` (all 58 serialized specs), `get_params()` and a clamping
  `set_param(id, value)`, and the Rack builds its SIGNAL (Shape / Motion / Morph / Scan) and
  SCREEN (Look) controls from that registry instead of hard-coded ranges; rows whose consumer
  has not landed yet (3D transform, camera, motion presets, morph) render disabled.
- **Show model (`owb-project`, `owb-control`): scenes, triggers and the
  headless show runtime. `.owb` gains optional `scenes` (name, oscillation, registry-id
  `params`, look, motion), cue `scene` references (a cue may name a scene, an oscillation
  or both) and the extended trigger table: sources `note`, `cc`, `cc`+`value` threshold,
  `osc` address and `audio { kind, band, threshold }`; actions `next`/`prev`/`goto`/
  `hold`/`resume` plus `scene` and `param` (set / momentary `range` / toggle, optional
  `curve`); per-row `quantise` (`now`/`next_beat`/`next_bar`) with table defaults
  (`scene` → `next_bar`, `param` → `now`). All additions are `#[serde(default)]` and
  backwards compatible: old `.owb` files parse and round-trip unchanged. `SceneState` /
  `SceneRuntime` resolve a scene (params clamped through `owb_params::resolve`) and
  switch scenes with a sample-domain crossfade (generation counter, per-scene local
  beat); `TriggerEngine` compiles the table once, dispatches first-match rows to one
  `Fire` per event (params write through `Layer::Trigger`), hands `scene` rows to a
  `SceneHook` and keeps the deterministic `ControlEvent` log; `ShowRuntime` wraps
  `Session` + scene state with `ShowClock::{Internal, Midi, Host}`, quantised scene
  launches, `frame_now`/`position` and JSONL control-log output. CLI `owb show <file.owb>
  --dry --clock internal|midi` renders a headless show to WAV/PNG/JSONL (scripted MIDI
  note events via `--events`, deterministic synthetic MIDI clock, exit codes 0/2/1).
  `owb-control`'s OSC decoder parses `/owb/session/next|prev|hold|resume` and
  `/owb/session/scene/<name>` and `Session::on_osc` routes them to the same trigger
  engine, rejecting an unknown scene with a structured error.
- **`owb-control` `link` feature (issue #40)**: `LinkPeer` — a peer in an Ableton Link session
  (join/leave, session tempo and beat, start/stop, peer count), implementing `SharedClock`, over
  `ablink` 0.1.0, an unofficial pure-Rust implementation of the Link protocol (MIT licence, two
  small dependencies: `if-addrs`, `socket2`). Optional dependency: the default build is
  unchanged; the CLI and GUI transports do not switch to a Link clock yet.
- **3D `transform` node**: `transform` params extended to `[tx, ty, rot_deg, sx, sy, tz, rx, ry, sz, sh_xy, sh_xz, sh_yz]` with registry ids `xform.*`, matrix `T · Rz · Ry · Rx · Sh · S`, signed −8…8 scales (negative scale mirrors) and a new `owb_geom::transform::shear`; the five legacy params render bit-identically.
- **`project` (camera) node**: new `project` graph module (Geo → Geo) with params `mode` (ortho/persp), `ortho_h`, `fov`, `yaw`, `pitch`, `dist`, `target_x/y/z`, `use_raw`, `eye_x/y/z`, `up_x/y/z` (`cam.*` registry ids), orbit-to-eye helper and raw-vector override; the identity camera (`ortho`, `ortho_h = 1`) matches no node bit-for-bit.
- **Oscillation default camera**: optional `Oscillation.camera` (`OscCamera { mode, ortho_h, fov, yaw, pitch, dist, target_x/y/z }`); the engine injects a `project` node before the scan when the graph has no `project` node of its own and the camera is non-identity, while a graph's own camera wins.
- **`ParamTarget` registry map**: `owb_project::targets` maps registry ids (`xform.*`, `warp.*`, `cam.*`, `fit.*`, `scan.*`, `morph.t`, `motion.*`) to node/param slots (`target_for`, `write`, `read`) with `owb_params::resolve` clamping and deterministic node selection.
- **3D Procrustes**: `owb_geom::morph` now solves a 3D similarity with Horn's unit-quaternion method (proper rotation only, deterministic Jacobi eigensolve) while keeping the planar 2D fast path bit-identical for coplanar inputs.
- **Oscillation-local morph**: `Oscillation.morph` morphs one oscillation's pre-camera geometry toward `target` `{ kind: "variant", fit/xform/warp/cam map overrides }` or `{ kind: "oscillation", name }`, with `mode` (`pair`/`auto`/`single`), static `t`, optional `sweep { from, to, ease }` and per-frame camera interpolation for the `cam` group; `t = 0` is the source frame, `t = 1` equals the target exactly, and the local correspondence plan is cached.
- **`morph.t` precedence**: `morph.t` registry entry (signal, continuous, 0…1) with runtime-only non-serialised `t_override` clamped through the registry; effective `t` is override > sweep (evaluated at local beat / cue span, the built-in track) > static `t`.
- **Motion presets and tracks**: `MotionSpec { preset, period_beats, amp, phase, loop, tracks }` with the preset table (`off`, `sway`, `spin_x`, `spin_y`, `spin_z`, `tumble`, `orbit`, `bob`, `pulse`, `roll`, `flip_x`, `flip_y`, `wobble`, `custom`) expanded to `MotionTrack` rows over `owb_control::modulate` (`Lfo`, `Keyframes`, `Envelope`; `Add`/`Set`); legacy `OscMotion` modes `sway`/`spin`/`pulse`/`off` remain valid and are bit-identical via `MotionSpec::from_legacy`.
- **Engine motion integration**: `CompiledOsc.motion` is a `MotionSpec`, and `apply_motion_to_plan` writes evaluated track values through `ParamTarget` (clamped, batched per node, skipped when unchanged), including all 12 `xform.*` transform rows; `motion.*` ids stay scene-state fields; a motion bench compares static and swaying scenes.
- **CLI `--param id=value`**: repeatable override on `render`, `project render`, `osc render` and `show` for `xform.*`, `warp.*`, `cam.*`, `fit.*`, `scan.*`, `morph.t`, `motion.*` (direct-pipeline ids on `render`), clamped through the registry, echoed in the run summary as `param id=value`, unknown ids and bad values exit 2; `show` logs each override as a `param` control line.
- **Docs**: new `docs/live.md` reference for the morph, motion, camera and `--param` behaviour.
- **Audio tap crate**: new `owb-react` crate for the visual-thread audio analysis — `Tap` / `TapSettings` → `TapFrame` (`level`, `peak`, `low`/`mid`/`high`, `flux`, `onset`, `tempo_bpm`, `phase_01`) at `round(fs / frame_rate)` samples per frame, plus a minimal WAV reader (`read_wav`: PCM 16/24/32 and float 32, mono/stereo) and `replay_wav`; two one-pole low-passes split the bands, onsets use a running-mean-flux ratio with an `ONSET_FLOOR` and a 2-frame refractory, tempo is the median onset interval.
- **Deterministic tap stream**: the tap is a pure function of the sample stream (no threads, clock or RNG) — the same WAV or chunked `push_samples` calls give bit-identical frames, mono/stereo of the same signal match, non-finite samples sanitise to zero, and the module docs state the onset (±1 frame) and tempo (±4 bpm) tolerance.
- **Audio trigger bridge**: `owb_react::AudioBridge` (`BridgeSettings::hysteresis`) maps each `TapFrame` to five `AudioEvent`s in fixed order — `Onset` full-band (clamped flux) then `Level` for full/low/mid/high with a per-channel hysteresis dead-band — feeding `TriggerEngine::on_audio` for `TriggerOn::Audio` rows; band-scoped onset rows stay inert because the tap's flux is full-band (documented contract note), and the latency is one visual frame.
- **Tap modulators**: `owb_project::tap_mod` (`TapFeature`, `TapModulator`, `modulated_value`, `validate_tap_modulators`) with `ShowRuntime::{set_tap_modulators, latch_tap}` writing `Layer::Track` values through `Session::set_track_param` / `clear_track_params`, so a tap frame drives registry params clamped to their spec range (yielding to automation/trigger/manual layers) and the latch is locked at frame boundaries.
- **CLI `owb show --dry --tap <wav>`**: replays a WAV through the tap in lockstep with the show — each tap frame's `AudioBridge` events are delivered to `ShowRuntime::on_audio`, every delivered frame adds a `{"source":"tap",…}` line to the `--control` JSONL log, the summary gains `, tap N frames`, and a missing/malformed WAV exits 2 with no output written.
- **Plugin ring consumer and tap docs**: `owb_show_plug::TapConsumer` (`new`, `drain`, `events`, `tap`) and `OwbShowPlug::tap_consumer(settings)` drain the audio ring through the same `Tap::push_samples` and `AudioBridge` as the replay (lone odd sample cleared, drops never panic), and `docs/live.md` gains the `## tap` section.
- **Audio tap acceptance checklist**: `docs/live.md` gains the `## Audio tap acceptance` checklist (ok / not wired / hardware run, with the band-scoped-onset and live-loop gaps and the real-device run called out) and the real-time acceptance paragraph; the tap lines are recorded here.
- **CLAP instrument shell**: new `owb-instrument` crate exposing the 41 `class == Signal && automatable` registry entries (34 continuous + 7 stepped selectors) as host parameters in registry order, with screen, verb and non-automatable ids excluded (D14).
- **MIDI to rate and gate**: `MidiState` turns notes, velocity, pitch bend and CC (CC1 trim, CC64 sustain, CC120/123) into the scan-loop rate (`440·2^((n−69)/12)`, 20…2000 Hz), gate and deflection gain, with free-rate default (D1), mono legato (D3), note-off/choke silence (D2) and exponential glide.
- **Voice engine**: `Voice` resamples a compiled closed loop into 17 log-spaced loop-length banks with an 8-tap Blackman-windowed sinc, snaps the rate to `k·fps` in frame-locked mode, guards the geometry stroke count and renders left = X / right = Y with gate silence.
- **`inst.*` host parameters**: `inst.gain` (linear 0…1), `inst.glide` (ms), `inst.keytrack`, `inst.deflection` (0…2) and the `inst.pitch_mode` (`free` / `frame_locked`) selector are wired from the registry into `MidiState` and the output trim.
- **Instrument state (D4)**: `InstrumentState` carries the embedded `.owb` document text plus options (preset name, frame-locked mirror) under the `"instrument"` state field; presets are saved states and malformed payloads are rejected with the previous state kept.
- **Plugin CC-learn**: arm/cancel/query learn API binds the next CC to one of the 41 host parameters, persists bindings in state options, suppresses unchanged CCs and lets a host automation write take the parameter back on the next block.
- **Real-time contract**: `process` is allocation-, lock- and log-free; block-size invariance at 64/128/512 and block-quantised parameter switches (`SAMPLE_ACCURATE_AUTOMATION = false`) are pinned by counting-allocator tests.
- **Standalone live preview**: `owb scope <file.owb> [--fps] [--res] [--port] [--bind] [--seconds] [--look]` serves the show runtime's deterministic internal-clock frames as HTTP MJPEG (`/`, `/stream.mjpg`, `/frame.jpg`).
- **Transport options**: `TransportMode` persists free-run (default) vs follow-host, which freezes the voice loop phase while the host transport is stopped in frame-locked pitch mode.
- **Instrument acceptance checklist**: this CHANGELOG records the instrument lines and `docs/instrument.md` documents the crate, the 41 host parameters, MIDI, CC-learn, voice, state, transport, real-time rules, `owb scope`, CI coverage and the instrument acceptance and hardware-only checklists.
- **CLAP show plugin shell**: new `owb-show-plug` crate (`com.owb.owb-show`) is a stereo CLAP effect with bitwise identical pass-through and a lock-free SPSC sample ring (`Ring::{push_interleaved, push_slice, pop_into, drops}`) that the audio thread only copies into, dropping the newest whole stereo pairs when the visual side is behind.
- **Host transport → show clock**: `ShowClock::{from_transport, from_transport_continuing, free_run, beat_at, advance}` and `TransportView` turn the host's playing flag, tempo, `pos_beats` and time signature into a sample-accurate beat, published lock-free through `SharedClock`; absent position free-runs from the running beat and a stopped transport holds it.
- **Show runtime in the plugin**: `ShowHost` loads the `.owb` from plugin state (the raw document text under the `owb` field, malformed state rejected), runs the host-clock `ShowRuntime`, is fed the block-start clock from `process` and launches scenes quantised to the next bar; `OwbShowPlug::process_with_transport` drives it host-free.
- **Show host parameters**: `ShowParams` installs exactly the six registry `show.*` ids — the stepped `show.scene` selector and the momentary `show.next`/`show.prev`/`show.go`/`show.hold`/`show.resume` — as `IntParam`s (`HOST_PARAM_COUNT = 6`), with a test asserting the id set equals `registry().host_params_show()`.
- **Plugin MIDI and OSC**: `MIDI_INPUT = MidiConfig::MidiCCs`; `process` drains `context.next_event()` (NoteOn/NoteOff/MidiCC → channel-0 `MidiMsg`) into `ShowHost::handle_midi` under the same non-blocking `try_lock` as the transport feed, and `ShowHost::handle_osc` gives host-less runs the same trigger table and session verbs.
- **Editor preview core**: `owb_show_plug::preview` adds `PreviewSettings` (`raster`/`fps`, persisted in state under `preview`), `ScopePreview` (deterministic RGB rasterizer) and `ShowPreview` (drains the ring through `TapConsumer`, draws the scope and feeds the show clock); the embedded Stage editor window stays deferred (D7/D9, `Plugin::editor()` returns `None`) and `owb scope` remains the standalone preview.
- **Show plugin state**: plugin state carries the `.owb` text, the six `show.*` parameter snapshots, `TapState` (tap settings under `tap`, with defaults and validation) and the preview settings, pinned by a golden JSON and a deterministic round trip; any malformed field rejects the whole state.
- **Show plugin real-time acceptance**: `rt_loopback_audio_callback_independent_of_show` drives 4000 blocks of 512 stereo frames through `process_block` with no show and with the showcase `.owb` loaded while a visual thread drains the ring and drives `ShowHost`, asserting bitwise pass-through, counted ring drops and no blocked callback; the measured block times are recorded in `perf/RESULTS.md`.
- **Show plugin acceptance checklist**: `docs/live.md` gains the `## Show plugin acceptance` checklist (ok / not wired / gate run / hardware run, including the deferred embedded editor window and the real-host run) and this CHANGELOG records the show plugin lines.
- **Rack graph builder (`owb-project::rack`)**: `rack_graph(RackRequest)` builds the Rack's single-oscillation graph in the workspace from the registry values — `source → reflect → fit → xform → warp → project → scan`, the twelve-param 3D transform stack, the `warp-*` kind from `warp.kind`, the camera node and motion presets expanded to tracks and evaluated at the frame's beat (`beat = frame · (n / fs) · (bpm / 60)`) — with `owb_project::targets::write` filling every slot (clamped through the registry), ids without a target (`look.*`, `motion.*`, `inst.*`, `morph.*`, hatch/resample/select) ignored, and all-default values reproducing the old 2D path bit for bit.
- **App commands and settings (`owb-gui`)**: Tauri commands `rack_graph` (graph JSON for a Rack request), `reset_params` (every registry id back to its default, live transform to identity) and `get_settings`/`save_settings` for the app settings JSON (`audioOutputDevice`, `previewRes` 128…1024, `previewFps` 1…60), written atomically to `<app config dir>/settings.json` with a missing, malformed or unknown-field file loading as the normalized defaults.
- **App Rack wiring (`owb-gui`)**: the Rack builds its graph per request from the registry values through `rack_graph`, with the `▸ 3D transform` disclosure and the motion rows enabled, a Rack `Reset` button, a `⚙ Settings` dialog with the audio output device selector (filled from `live_devices`), preview raster (256/512/1024) and playback fps (1–30), and `RenderRequest.seed_params` sent `true` only for a loaded document so a motion-animated Rack graph never overwrites the parameter store.

### Changed

- **GUI shell**: 40 px top bar (`Rack │ Show` mode switch, one context label, `Open`/`Save`/`Export ▾` menu, status pill), 26 px status bar (`#footMsg`, context value, version), `?` keyboard overlay, `D` developer drawer skeleton and designed boot/loading/running/live/error states.
- **GUI Rack**: registry-driven SIGNAL (Source · Shape + `▸ 3D transform` · Motion · Morph · Scan) / SCREEN preview-only (Look) rail with `▸ Advanced` (legacy Warp/Animation, profile, raster, preview fps, look type, tube reset), one 44 px transport, one scope with OSD + status line; caption chips, pane labels and stage toolbar removed.
- **GUI Show**: cue list with edit/`◇` morph affordances, preview + beat readout line, `SCENE` panel built from the same registry row builder (Look rows preview-only), `▸ Edit scene` / `▸ Triggers` / `▸ Advanced`, one `Go live` / `Stop` control with a status line.
- **GUI Stage**: full-bleed canvas with a 12 px auto-fading HUD, Stage-only keys (`Esc F G H Space ←/→ 1–9 D ?`), error corner badge that keeps the last good frame.
- **Developer drawer**: 12 collapsible `devSec*` sections (timings, budget, client strip, metrics, pipeline, profile card, session log, reading guide, debug trace, graph JSON, raw camera, Show facts); nothing developer-only is visible while `D` is closed.
- **UI cleanup and docs**: dead ids and orphan CSS removed (`btnProjectViewLabel`, `rackGroupSource`, `paneScope`, `screenEmpty`; 29 orphan selectors, 7 unused custom properties), `?` overlay Show `G` row corrected, `docs/gui.md` rewritten for the three-surface UI and the UI CHANGELOG lines added.
- **Rack Offset-Y (`owb-gui`)**: the app no longer hand-builds a legacy transform array — the graph comes from `owb_project::rack`, so `xform.ty` translates the shape without changing its extents (pinned by `xform_ty_translates_without_changing_the_shape` and the `owb-graph` `xform_ty_params_is_a_pure_translation` test).

### Fixed

- **Instrument audible on load (issue #112)**: the CLAP instrument compiles its embedded `.owb` document into a `LoopSource` (`loop_source_from_document` in `crates/owb-instrument/src/loop_build.rs`: beat-0 `frame_at(0.0)`, `stroke_count = frame.n`, rejects malformed/empty/non-finite frames) and installs it via `OwbInstrument::rebuild_voice` from `Plugin::initialize` at the host sample rate; the pinned CLAP wrapper calls `initialize` again after every state load (`set_state_inner`) and on sample-rate changes, so a loaded project is audible instead of silent (host-free tests at the `Voice` seam and through a real `Plugin::initialize`, plus a raw-ABI CLAP host run: peak 0.405 with a loaded document and 0.000 without one).
- **Scene launch keeps sibling oscillations (issue #115)**: `build_scene_engine` (`crates/owb-project/src/show.rs`) now compiles the scene sub-project with the project's full oscillation table (only the scene's oscillation is params-applied, siblings stay untouched) while playing the scene's single cue, so a scene's local morph whose target is another oscillation of the project resolves; an unknown target still errors and morph-less scenes render byte-identically (`scene_launch_with_cross_oscillation_morph_target_renders`, `scene_engine_keeps_siblings_only_its_own_cue_and_applies_scene_state`, `scene_with_unknown_morph_target_still_errors`, `scene_without_morph_is_byte_identical_to_single_oscillation_sub_project`).
- **CLAP state robustness and resync (`nih_plug` pin)**: both CLAP plugins are now pinned to the `xharl/nih-plug` fork at `41d4866f` (upstream `de421011` + two wrapper fixes): `ext_state_load` reads the state in 64 KiB chunks instead of preallocating the untrusted 8-byte length prefix (clap-validator `state-invalid-random` aborted the host with a capacity overflow), and `set_state_inner` schedules `rescan(CLAP_PARAM_RESCAN_VALUES)` so hosts re-read the parameter values a state load changed (`state-reproducibility-{basic,binary,buffered}`). Re-validated with `clap-validator 0.4.1`: `libowb_instrument.so` 36 success / 8 skipped / 0 failed / 0 crashed, `libowb_show_plug.so` 36 / 7 / 0 / 0 (one `process-audio-denormals` warning).
- **Mirrored file imports in the Rack (`owb-project::rack`)**: every `owb-import` source hands **y-up** geometry while the frame is screen-space **y-down**, so `rack_graph` now inserts the `reflect` node (`y → -y`) for `import-*` sources too — before, only text sources had it — and an imported PNG/SVG/DXF/G-code/mesh/CSV renders upright instead of vertically mirrored (`file_source_is_reflected_upright`).

## [v0.1.0-beta.1] - 2026-12-25

First beta release: Linux and Windows binaries (`owb` CLI + `owb-gui` desktop app).

### Added

- **CLI `owb`**: `render`, `sim`, `run`, `bench`, `view` (live browser preview),
  `play` (audio device), `convert` (SVG/DXF/G-code/mesh/raster/CSV/parametric/text),
  `osc render`, `project render`, `project play` (internal or MIDI clock, `--dry`),
  `selftest`.
- **Desktop GUI `owb-gui`** (Tauri v2, static web UI over a Rust engine): photoreal CRT scope
  and oracle views, canvas debug trace, signal-rack controls, five tube profiles, deterministic
  transport, PNG export, live telemetry, and the **project workbench** screen (`.owb` cue list,
  beat scrub, internal-clock playback, cue inspector, trigger-map editor).
- **Simulator** (`owb-sim`): analog chain (quantization, ZOH/sinc, AC coupling, skew, gain,
  amp bandwidth, noise), beam/phosphor energy model, P31 photoreal CRT look (bloom, halation,
  graticule, vignette, curvature), 9-case self-calibration suite, five profiles.
- **Graph layer** (`owb-graph`): typed DAG of modules (text, fit, scan, transform, resample,
  merge, morph, reflect, import-*, warp-*, hatch, select-group) with memoised evaluation.
- **Project layer** (`owb-project`): `.osc`/`.owb` documents, `ProjectEngine` (cut/blend/morph
  transitions, beat-driven motion), `Session` (trigger map, quantise, hold/resume,
  `/owb/session/*` OSC verbs), `MidiClockFollower`.
- **Control & audio**: tempo map, internal clock, MIDI parser/ControlMap, OSC codec, SMF
  import/export, modulators; frame ring + cpal output sink (ALSA / WASAPI).
- **CLAP instrument crate** (`owb-plug`) built around the same renderer.
- Release workflow (`.github/workflows/release.yml`): tagged pushes build Linux and Windows
  binaries and attach them to a GitHub release.

### Performance (this cycle)

- GUI preview transport: binary RGB IPC (`render_raw`), one `ImageData` per size, lean preview
  responses (no base64, no stats/debug payload), paused-only debug canvas, change-only DOM
  writes, cached debug canvas rect; look-only changes (exposure/bloom/halo) no longer rebuild
  the simulator; graph edits while paused reuse simulator allocations and an opt-in stale-tail
  seek (`fastSeek`).
- Simulator: cached CRT tables (`CrtTables`/`render_with_into`), shared tone-map LUT, reused
  scratch planes (`CrtScratch`), one cross-stage worker scope per module
  (`ScopeSim::render_rgb`: 261 → 22 allocations per frame at 512² since the audit), shared
  `ScanPlan`/morph-plan caches (`eval` trig hoisted).
- CLI: single `VideoPipe`/arg-parser implementation, one `ScanPlan` per frame loop.

### Tests

- `cargo test --workspace`: 891 tests; GUI crate: 21 tests in CI (`windows-latest`).
- `owb selftest`: 9/9; CRT accuracy gate: 1 LSB @ 512², 2 LSB @ 1024².

### Known limits (beta)

- GUI live wiring for audio-device playback, MIDI clock input and OSC session control is not
  implemented yet (use `owb play` / `owb project play` from the CLI).
- The Linux `owb-gui` binary needs WebKitGTK 4.1 / GTK 3 at runtime (`libwebkit2gtk-4.1-0`,
  `libgtk-3-0` etc.); the Windows `owb-gui.exe` needs the WebView2 runtime (present on
  Windows 10/11 by default).
- Windows binaries are unsigned; Linux archive is unsigned tarball + sha256.
- No installers yet (plain binaries); no Ableton Link backend; real-scope calibration needs
  hardware.
