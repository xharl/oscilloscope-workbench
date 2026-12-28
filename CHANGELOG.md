# Changelog

All notable changes to Oscilloscope Workbench. Dates are UTC.

## [Unreleased]

### Added

- **Audible Rack play and mute** (`owb-rack-play`, `docs/rack-mixer.md` §3–§4):
  - `rack_play_start { request, options }` / `rack_play_update { request }` /
    `rack_play_mute { muted }` / `rack_play_stop` / `rack_play_status` — the Rack's live
    twin of `render_rack`: a paced `owb-rack-play` thread renders the frame loop
    (`rack_graph` at frame `k` → evaluate → mix → stereo samples), mixes channel B (a
    stereo WAV bed) with `owb_project::rack::mix_gains` through the 5 ms `RampedGains`
    ramp and writes to `CpalSink` (its SPSC ring and stereo-linked rate-fallback
    resampler) or to `NullSink` when `options.dry`. `options` is
    `{ device?, dry?, fromFrame? }`; a refusal (bad bed, unknown device, a `stream`
    source, a graph that does not compile) is the `Err` of `rack_play_start` and nothing
    runs.
  - `RackPlayStatus { running, muted, dry, device, fs, n, fps, frame, frames, bufferedMs,
    dropouts, underruns, error, mix }` with
    `mix = { source, gainA, gainB, xfade, law, file, device, bufferedMs, underruns,
    overruns }`. `rack_play_update` swaps the request snapshot at the next frame boundary
    (a gain/fader/law change only retargets the ramp; a source/values change recompiles
    the graph there); `rack_play_mute` ramps the gain target to zero (and back) over 5 ms
    while the frame counter keeps rising; `mix.mute` on the start request seeds the live
    mute flag (a saved muted oscillation starts muted).
  - Rack transport: `Space` / Play opens the configured output (`audioOutputDevice`,
    default output otherwise) and starts the play thread beside the preview; the frame
    counter and the playing preview follow `rack_play_status` (~15 Hz); `M` / `MUTE`
    toggles `rack_play_mute` (the `MUTED` badge and the flat centre preview trace follow
    `state.mix.mute`, which stays the document's saved mute); the audio-state line under
    the CRT reads `audio: default output · 60 fps` / `muted` / `preview only — <error>`;
    a refused start leaves the preview running; a Settings output-device change restarts
    the thread on the new device; leaving the Rack for SEQ or closing the window stops
    it.

- **MIDI CC control path (engine)** (`owb-control::midi_live`, `owb-project::cc`):
  - `CcTap` — a lock-free, allocation-free CC tap: an `[AtomicU16; 2048]` latest-value
    table (16 channels × 128 CC numbers, `u16::MAX` = never seen) plus a global sequence
    counter and per-slot sequence numbers. `absorb(&MidiMsg)` records only
    `ControlChange`; `absorb_messages(&[MidiMsg])` and `drain_from(&mut impl MidiPump)`
    feed a drained `MidirSource` / `ByteSource`; `latest(channel, cc)`, `latest_any(cc)`
    (most recent channel wins), `sequence()` and `last_sequence(channel, cc)` sample it
    from the render/audio tick with no lock.
  - `Oscillation.cc_bindings: Vec<CcBinding>` (`CcBinding { cc, param_id }`, the same
    flat snake_case schema as the instrument's CC-learn entry, `deny_unknown_fields`) in
    `.osc` and inline `.owb` oscillations; `#[serde(default, skip_serializing_if =
    "Vec::is_empty")]` so old documents round-trip byte-identical. Validation refuses
    `cc > 127`, CC 20–23 (reserved for the mixer), non-signal ids (screen/look ids are
    preview-only; `show.*` verbs are actions), unknown ids and duplicate `cc` in one
    oscillation.
  - `owb_project::apply_cc_overrides(values, bindings, tap) -> Vec<String>` maps each
    binding's latest 7-bit value (any channel 0–15) linearly onto the registry spec's
    `min..=max` (stepped ids round to the nearest index), resolves through
    `owb_params::resolve`, writes `values` and reports only the ids that changed; no
    bindings leaves `values` untouched.
  - `docs/project.md` §1–§2.

- **MIDI CC control in the Rack** (app + `app/web`):
  - `midi_ports` lists the host MIDI input ports (`MidirSource::ports()`; `[]` when none),
    and the Settings dialog gains a `MIDI IN` section (enable checkbox + input picker +
    Refresh) persisted in `settings.json` as `midiInEnabled` / `midiInPort`. Saving opens
    (or closes) one app-owned MIDI-IN reader thread that drains the port into a lock-free
    `CcTap`; a port that cannot be opened is reported in the settings note and
    `midi_learn_status`, never a failed save. The Rack preview and the audible play
    thread share that one tap (the device is opened once).
  - `midi_learn { id }` / `midi_learn_status` / `midi_bindings { bindings }`: the runtime
    holds the open document's `cc_bindings`; a learn arms a signal-class id, binds the
    next control change (validation: reserved CC 20–23, non-signal id, duplicate CC),
    and reports the outcome once. `midi_bindings` reads or replaces the validated list —
    right-click learn/unbind, `osc_open` and `osc_save` all use it.
  - The preview render tick and the Rack-play frame boundary apply
    `apply_cc_overrides` to the request's registry values before the graph / mixer gains
    are built (the preview rebuilds the Rack graph from the overridden values, the play
    thread reuses its 5 ms gain ramp); the preview frame header carries the `cc` echo
    (`[{ id, value }]` for bound ids whose resolved value changed) and the CC-driven
    mixer `gains` echo, and a paused preview is re-asked while CCs keep moving.
  - Right-click a continuous knob to arm MIDI learn: the value slot shows `LEARN …`, the
    LCD shows `<id> · move a CC`, the next CC binds; `Esc` or a second right-click
    cancels, a reserved CC or a screen-class id is refused with the validation message in
    the status strip. A bound knob shows a `CC n` sub-mark; right-clicking it unbinds
    (`Unbind MIDI`); the knob's arc and value follow the header echo without writing the
    registry back (fast-seek while CCs arrive, exact replay after 300 ms quiet); the `D`
    drawer lists `CC BINDINGS` (`CC n → id`) read-only.
  - `osc_save` / `osc_open` carry `cc_bindings`.

- **Cue and scene edits, scene overrides in the engine** (`owb-project`):
  - `Project` edit API (module `cue_edit`): `add_cue`, `remove_cue` (never the last cue; a
    removal that would dangle a trigger is refused), `move_cue`, `set_cue_length`,
    `set_cue_transition`, `set_cue_oscillation`, `set_cue_scene`, `ensure_scene`,
    `unique_scene_name`, `set_scene_params`, `set_scene_param`, `set_scene_motion`,
    `set_scene_look`, `remove_scene` (refused while a cue or a `scene` trigger uses it).
    Every edit validates a candidate copy through `Project::validate` and swaps it in only
    on success, so an invalid edit changes nothing and its error names the cue, scene or
    id; untouched fields (triggers, settings, oscillations, mixer blocks) round-trip
    byte-identically.
  - Cue scene overrides reach the frame: `ProjectEngine::frame_at` compiles one variant per
    (oscillation, scene) pair whose graph carries the scene's node `params` (registry id →
    `targets::target_for` → `targets::write`, clamped through the registry) and whose motion
    is `Scene.motion` with any `motion.*` entries of `params` applied (`motion.preset`
    selects the `MOTION_PRESETS` entry by rounded index, `motion.loop` is inert). Each side
    of a transition applies its own scene at its own local beat; a cue naming only a scene
    borrows the scene's oscillation; a cue without a scene or with an empty/screen-only
    scene reuses the base compiled plan and renders byte-identically.
    `Project::appearance_at(beat) -> (Option<&OscLook>, &str)` exposes the screen-class
    scene look and the resolved oscillation for the cue that owns the beat.
    `SceneState::motion` carries the refined `OscMotion` and `SceneState::motion_spec()`
    the full engine `MotionSpec` (preset bundles included).
  - `docs/project.md` §3 step 6–7, §6.1, §6.3, §7.

- **Preview frame transport** (`app/src-tauri/src/preview.rs`, `app/web/preview-worker.js`,
  `app/web/app.js`): the live preview is pushed from a paced Rust thread instead of polled.
  New Tauri commands `preview_start` / `preview_update` / `preview_stop` / `preview_ack` (the
  existing commands are unchanged). Frames travel over a `Channel<InvokeResponseBody>` as
  `InvokeResponseBody::Raw` payloads `[u32 LE header_len][header JSON][RGBA8 pixels]`
  (alpha 255) carrying frame index, beat, achieved fps, rasters, byte count, the mixer gain
  echo (`gains` / `mute`), the `cc` echo list and the render timings. One frame in flight
  (acknowledged by the page, released after a 750 ms timeout so a lost ack cannot stall the
  preview). One deadline grid at `render.preview_fps`: an overrun drops ticks instead of
  catching up, and a paused snapshot renders one frame on demand when `preview_update`
  arrives. `preview_start` reuses `RenderRequest` / `ProjectRenderRequest`; the Rack graph
  is held static with `motion.preset` off so the engine's motion tracks run per frame without
  recompiling the plan or replaying the simulator. `render_raw` and `project_render` keep
  their RGB8 payloads for export and tests.
  The front end transfers each received `ArrayBuffer` to `preview-worker.js`, which wraps
  the pixels in an `ImageData` view (no copy, no pixel loop) and paints the OffscreenCanvas
  coalesced to one draw per animation frame (newest frame wins); the main thread parses the
  header only and writes no DOM during playback. Stage canvases are extra draw targets of
  the same worker; without `OffscreenCanvas`/Worker the page falls back to a main-thread
  `putImageData`. `profile_note` rows now carry `sendMs`, a nested `header`
  (`fps`, `frame`, `imageBytes`, `previewRes`, `simRes`, `backendMs`, `drawMs`), the mixer
  echo and the beat, which `perf/gui_profile.py` already parses.
- **GUI plate layer**: `app/web/plate.css` and `app/web/plate.js` — the light anodized-aluminium
  token stylesheet (Archivo + JetBrains Mono bundled as woff2 with OFL texts) and plain-DOM
  component factories (knob, stepped switch, rocker, keycap, LCD, panel, strip, screen inset,
  CRT, status strip), with a static component demo at `tools/plate-demo/index.html`.
- **Rack on the plate + edit classes** (`app/web/index.html`, `app/web/app.js`,
  `app/web/rack.css`, `app/src-tauri/src/params.rs`, `app/src-tauri/src/lib.rs`): the Rack is
  rebuilt as the 1440-wide instrument plate — 58 px nameplate (badge/wordmark/model, LCD,
  `RACK │ SEQ` rocker, OPEN/SAVE/RENDER/STAGE/RESET keys, PWR LED), left panels A Source /
  B Shape (40 px knobs + `3D TRANSFORM` disclosure) / C Motion, the 512² CRT in its bezel
  with chin legends, transport (`Space`, `←`/`→`, `Home`), frame line, `LOOP`/`MUTE` keys and
  printed flow strip, right panels D Scan (52 px knobs), E Screen·Look slate inset with the
  `LOOK DEFAULTS` key and printed facts, F Output, and the 30 px status strip. Every control
  is still registry-driven (`set_param`; writes coalesced to one flush per animation frame),
  the Rack error is a red chip on the affected panel head + status text (no modal), and
  look edits are kept out of the signal path. `EditClass::of` classifies every registry id
  (L screen/look, T tube/raster, S signal, V verb) and `RenderRequest::with_edit_policy`
  pins the replay rule: `fast_seek` only for a moving signal drag/CC edit, one exact replay
  after 300 ms idle, on Space-stop and before PNG export (`MOD · SEEK` while a fast-seek
  frame is live).

- **SEQ deck on the plate + cue/scene edits** (`app/web/index.html`, `app/web/app.js`,
  `app/web/show.css`, `app/src-tauri/src/lib.rs`): the old Show workbench is rebuilt as the
  SEQ deck on the plate primitives — the 1440-wide sequencer surface with the SEQ nameplate
  (LCD, `RACK │ SEQ` rocker, OPEN/SAVE/RENDER/STAGE keys), 264 px CRT with chin OSD and
  frame/tube-foot strip, cue edit field (`KIND` / `EASE` switches, `BEATS` / `LEN` knobs,
  start/end slots, after-this-cue list, `+ CUE` / reorder / delete), `SCENE SIGNAL` knobs
  (fit / warp / motion / period), `SCREEN · LOOK` slate inset (exposure / bloom / halation /
  persistence, preview-only), trigger jack bay + trigger-map sheet (read-only pass-through
  rows kept verbatim), Go live / Stop with the live config panel (dry, clock, MIDI port +
  refresh, OSC port, quantise, device, music bed disclosure, live readout), and the
  nine-module sequence deck: proportional rail, sliding carriage, printed ruler + beat
  scrubber, beat/bar/cue readouts, BPM knob, LOOP and Q keys, and bank paging when the
  document has more than nine cues. `project_save` grows an `ops` list (cue add/remove/
  move/length/transition/oscillation/scene and scene ensure/remove/param/look/motion,
  applied in order through the validating cue editor before the old flat fields) while
  keeping the old `bpm` / `looping` / `cueLengthBeats` / `triggers` fields; `ProjectDoc`
  now carries `scenes`, per-cue `scene` / `resolvedOscillation` / `transitionStoredBeats`
  and per-oscillation `mix`. Cue edits are coalesced per animation frame, serialized to
  one save at a time, and a refused edit leaves the file untouched and snaps the widgets
  back with the engine's message. `docs/gui.md` Surface B describes the SEQ deck.

- **Rack mixer panel and `.osc` documents** (`app/web/index.html`, `app/web/app.js`,
  `app/web/rack.css`, `app/src-tauri/src/lib.rs`): the `G MIXER` panel at the foot of the Rack's
  left column — channel-B source rocker (`OFF │ FILE`), WAV bed picker/clear
  (`pick_file { kind: "music" }`), `A gain` / `B gain` (dB, `off` at −60), `Crossfade` with its
  law read-out (`A 0.844 · B 0.156`) and the `Law` stepped switch (`linear` / `equal_power` /
  `smooth`); the B rows are disabled with `no channel B source` when off and a `MUTED` badge
  shows in the status strip. The mixer block rides `RackRequest.mix`; every Rack preview and
  render request carries `music` / `mixShape` / `mixMusic` so the tube draws the post-mix frame
  (mute sends zero pairs for the flat centre trace) alongside the four `mix.*` values. Rack
  `SAVE` defaults to `.osc` (name = file stem,
  graph at frame 0 or the loaded graph, profile/look/motion from the registry ids, `mix` block;
  a `.json` name still writes bare graph JSON) and Rack `OPEN` reads `.osc` (restoring the
  graph, mixer and registry values) or `.json` (graph only); new `osc_open` / `osc_save`
  commands. The Render sheet drops the Show-only `MUSIC BED` block and shows a read-only
  `MIXER` line (`B: bed.wav (file) · law smooth · A 0.0 dB · B −1.9 dB · xfade 0.25`, `B: off`,
  or `mix: per oscillation (document)` on a timeline job, plus `mute on — output silent`); a
  Rack job carries the live request.
- **Rack mixer core** (`owb-params`, `owb-dsp::mix`): registry rows `mix.gain_a` / `mix.gain_b` (dB, −60…+12, default 0), `mix.xfade` (0…1, default 0) and `mix.law` (`linear` / `equal_power` / `smooth`, default `smooth`); `owb_dsp::mix::{FaderLaw, fader, db_to_gain, rack_gains}` — the selectable crossfade law, the −60 dB off-detent dB→gain rule and the `MixGains` bundle (channel B absent ⇒ music gains 0, mute ⇒ all four gains 0).
- **Rack mixer — document block, offline Rack render and the engine** (`owb-project`,
  `owb-cli`):
  - `Oscillation.mix` (`owb_project::osc::OscMix`: `source` `none`/`file`/`stream`,
    `path`, `device`, `law` `linear`/`equal_power`/`smooth`, `gain_a`/`gain_b` in dB
    −60…+12, `xfade` 0…1, `mute`) in `.osc` and inline `.owb` oscillations; absent = the
    mixer off with the defaults and no `mix` key written, so existing documents round-trip
    byte-identical. Validation names the oscillation (gains, `xfade`, `file` needs a
    non-empty `path`); `prepare_project` resolves and checks the bed path (a missing or
    non-stereo bed is a load error naming the oscillation).
  - `RackRequest.mix: Option<RackMix>` (`source`, `path`, `device`, `mute`; absent = none,
    mute false, old payloads unchanged) and `owb_project::rack::mix_gains(values, has_b)` —
    resolves `mix.gain_a` / `mix.gain_b` / `mix.xfade` / `mix.law` through their registry
    specs and builds the `MixGains` through `owb_dsp::mix::rack_gains` (registry defaults
    ⇒ `MixGains::SHAPE_ONLY`, the identity contract).
  - `owb_cli::api::render_rack` applies the mixer per frame before the tube: channel B is
    the stereo WAV bed slice `k·n..k·n+n` for `source = file`, the gains are constant
    (offline parity) through `mix_into`, `mute` zeroes the output, and the video is
    encoded from the post-mix frame. `stream` is refused offline (`rack render: a stream
    cannot be rendered — choose a file or turn channel B off`); a bad bed is a `rack: mix
    file …` error.
  - `ProjectEngine::frame_at` applies each oscillation's file mix before the tube (bed
    cached by path at the profile's rate; blend/morph transitions combine the mixed
    sides); `source = stream` is rendered as channel A only and noted once per project;
    `mute` zeroes the mixed frame and prints the one-line note. `owb osc render`,
    `owb project render` (WAV, video and PNG), `owb project play`, `owb show` and the GUI
    Show/preview paths share this one engine rule; the Show's `--music` timeline bed sums
    on top of it.
- **Shape × music mixer — offline parity** (`owb-dsp::mix`, `owb project render --music`):
  - `owb_dsp::mix::{MixGains, mix_into, RampedGains}` — the mixer sums the stereo music pair
    into the shape XY pair per channel: `X = shape_x·shape[0] + music_l·music[0]`,
    `Y = shape_y·shape[1] + music_r·music[1]` (`shape` = [X, Y], `music` = [left → X,
    right → Y], no channel swap). Non-finite samples and gains read as 0; a short music
    slice leaves the shape alone on the rest while still applying its gain. `RampedGains`
    is the per-sample linear gain ramp for live automation (0-length = instant step).
  - `owb project render --music <file.wav> [--mix-shape <g|gx,gy>] [--mix-music <g|gl,gr>]`:
    the bed is read once, converted to the render's `--fs` (stereo-linked
    `StereoResampler`, bypassed when the rates match) and sliced by frame index
    (`k·n .. k·n+n`). The WAV, the MP4 and the `--out` PNG all carry the post-mix signal
    (the preview draws the mixed frame); a bed shorter than the render plays zero music
    past its end; per-channel gains are range-checked (`|g| <= 8`), `--mix-music` without
    `--music` is a usage error, and the summary line reports the bed and the gains.
  - `wav::read_stereo` (interleaved stereo f32 + rate) extracted from `read_wav`.

- **`owb-mix-plug` — the mixer as a CLAP effect** (`com.owb.owb-mix`, stereo effect, 2 in →
  2 out, no MIDI):
  - One stereo input — the music signal — summed with the `.owb` shape timeline into the
    stereo output through `owb_dsp::mix`: `X = shape_x·mix.shape_x + in_l·mix.music_l`,
    `Y = shape_y·mix.shape_y + in_r·mix.music_r`.
  - Host parameters `mix.shape_x`, `mix.shape_y`, `mix.music_l`, `mix.music_r` (±8, default
    1,1), ramped per sample (5 ms at the host rate — `RampedGains`), so DAW automation never
    clicks. No MIDI input; automate the parameters directly.
  - Assets at load: the `.owb` text in plugin state (key `"owb"`, like the show plugin) and
    `OWB_MIX_OWB=<file.owb>` (re-read on activation). A malformed document is refused and
    the previous one stays.
  - Sample-true timeline (`rt::MixRt`): the block-start host beat (`pos_beats`, `tempo`)
    snaps a (frame k, sample pos) cursor; frame `k` covers `n` samples and is rendered at
    `(k + 0.5)·bpf`, `bpf = n/fs·bpm/60` — the offline rule, so live and
    `render --music` agree sample for sample (test: `live_output_matches_the_offline_rule_sample_for_sample`).
    Seeks, tempo changes, stops and scrubs re-snap the cursor; starvation repeats the last
    valid frame and counts the underrun. Stopped transport holds (loops) the frame while
    the music keeps mixing.
  - The producer thread renders ring entries ahead of the host transport (lookahead 3
    frames, 2 ms passes, `want`/`epoch` hand-off in `Shared` atomics); the audio callback
    locks nothing, allocates nothing and renders no frame.
  - Post-mix tap ring (`OwbMixPlug::drain_tap`): the preview feed is the output after the
    mix, not the shape alone.
  - `docs/mix.md`: reference, DAW install/load, headroom, tests.
- **Mixer — remaining surfaces** (`owb-mix-plug`, `owb project play`, GUI live):
  - `owb-mix-plug::preview::{MixPreview, PreviewSettings}`: the post-mix preview rasterizer
    — drains the plugin's post-mix tap (`drain_tap`) into an RGB8 scope frame (32..=1024 px,
    the show plugin's raster rules). The preview draws the mixed output, not the shape.
  - `owb-mix-plug::cc`: MIDI CC 20..=23 drive the four gains directly (0..=2.0 linear per
    7-bit value; once seen, a CC overrides its channel's host parameter; the 5 ms ramp
    glides between steps). `MIDI_INPUT` is now `MidiCCs`.
  - `owb project play --music <wav> [--mix-shape g|gx,gy] [--mix-music g|gl,gr]`: the
    standalone live mixer — the bed (converted to 96 kHz) is summed into every frame pushed
    to the device (and into the frames a `--dry` run renders) with the offline rule; a
    stopped transport still plays the music. The header names the bed and the gains.
  - GUI live (`live_start` / `LiveOptions`): `music`, `mixShape`, `mixMusic` options and
    the live panel's MUSIC / SHAPE / MUSIC G fields; `LiveRunner::turn` mixes the bed into
    every frame (dry and device).
  - `owb_audio::music::MusicBed` (with `read_stereo`): the bed loader moved from `owb-cli`
    to `owb-audio` so the CLI, the GUI and the plugin share one implementation.

- **Rate fallback, buffer and ring control on the audio device path** (`owb-dsp`, `owb-audio`,
  `owb play`, `owb project play`, GUI live):
  - `owb_dsp::resample::StereoResampler` — a streaming windowed-sinc sample-rate converter with
    one kernel and one phase for both channels (the L/R relation is preserved; an L/R sample
    skew survives the conversion) and exact DC gain. `CpalSink::open` now falls back when the
    device reports no 2-channel configuration at the requested rate: it picks the device
    default rate when a 2-channel range covers it, else the nearest range endpoint, and
    converts on the producer side. `resampled()` / `requested_rate()` / `sample_rate()` /
    `resampler_taps()` report it; `with_strict_rate(true)` (`owb play --no-resample`)
    restores the hard error. `slots_for` / `flush` / `device_samples` size the converted
    frame's ring need, emit the converter tail, and predict `samples_played`.
  - `CpalSink::with_buffer_frames(n)` requests `BufferSize::Fixed(n)`, validated against the
    buffer range the device reports for the chosen configuration (the error names the range);
    `with_ring_ms(ms)` sizes the SPSC ring from a duration. `owb play` gains `--buffer`,
    `--ring-ms` and `--no-resample`, prints a notice when it resamples, and reports the rate
    actually played, the buffer and the ring latency.
- **Live feed lead** (`owb project play --lead-ms`, GUI live): the live loop paced exactly at
  the device rate with a single frame queued, so any scheduling hiccup or render spike drained
  the ring to silence. It now prefills 100 ms of frames (internal clock; `--lead-ms` sets it,
  `0` = old behaviour, refused under `--clock midi` — a MIDI clock is the beat itself) and
  keeps the beat grid: prefilled frames advance the internal clock one `dt` each, so frame k is
  beat k·dt whether prefilled or paced. `owb play` is ring-paced — it never sleeps on a
  wall-clock grid, so the ring stays full instead of one frame deep.

- **Stage surface and system sheets on the plate** (`app/web/index.html`, `app/web/app.js`,
  `app/web/stage.css`, `app/web/dialogs.css`, `app/src-tauri/src/lib.rs`):
  - Stage is the M1 TEK-2400 ground: a centred tube (charcoal bezel, corner ticks, phosphor
    glass, raster legend and chin facts) painted by the same preview-worker canvas path; the
    top-left nameplate chip, HUD chip (`● LIVE · <SCENE> → <TRANSITION> · BEAT … · BAR x.y / n ·
    Q <mode> · <fps> FPS`; auto-fades after 5 s, `H` toggles, any key or pointer wakes it), a
    `MUTED` tag when the live mix is muted (Rack mute or a muted SEQ oscillation), the
    `H HUD · F FULLSCREEN · ESC BENCH` hints, and the red error badge while a failed render
    keeps the last frame. `F` calls the new `set_fullscreen` command (Tauri window
    `set_fullscreen`; falls back to the WebView Fullscreen API when unavailable); `Esc` leaves
    Stage; `Space`, `←`/`→` and `Home` keep the surface's transport; `D`/`?` open over Stage.
  - The Render sheet, Settings sheet, `?` key map and `D` developer drawer are restyled onto
    the anodized plate (segmented rockers, recessed inputs, keycap buttons, LCD wells) with
    every old field, id, validation, disabled state, polling loop and persistence path kept:
    Render keeps both sources, both outputs, 512²–4096² rasters, 30/60/120 fps, Rack loop
    repeats, destination picker, planned-file list, progress/elapsed/ETA/cancel and the
    read-only MIXER line; Settings keeps audio output, preview raster/fps, the MIDI IN block,
    the registry-driven SCREEN·LOOK controls, version (new row reading `OWB GUI v…`) and
    save/reset. The drawer keeps all eleven sections plus CC BINDINGS; the `?` map lists
    every surface's keys in a `Key | Rack | SEQ | Stage` table. `Space` is no longer swallowed
    by a focused button/keycap; a nameplate `DEV` key opens the drawer from Rack and SEQ.

### Fixed

- **`owb-project` cross-cue morph indexed `cue_osc` twice** (`ProjectEngine::frame_at`): the
  morph branch passed the already-resolved oscillation indices into `morph_frame`, which
  indexes `cue_osc[incoming_cue]` again — wrong side when the oscillation list is not in cue
  order, and `index out of bounds` (`engine.rs:1256`) when an oscillation index exceeds the
  cue count. The call now passes the cue indices (`morph_frame`'s actual contract). Tests:
  `morph_is_resolved_by_cue_not_by_oscillation_order`,
  `morph_with_more_oscillations_than_cues_does_not_panic`,
  `a_timeline_with_unsorted_oscillations_matches_the_sorted_one` (`owb-mix-plug`).
- **`owb project play --dry` sampled frame k at the frame start** (`k·bpf`) instead of the
  documented centre `(k + 0.5)·bpf` the offline render and the mix plugin use: the dry clock
  now takes half a step before frame 0, so `--dry --music` frame k equals `project render
  --music` frame k. The printed beats move to the centre (`frame 0 … beat 0.017`, the cut to
  cue 1 at frame 120) — test `dry_frame_k_is_rendered_at_the_frame_centre`.
- **`CpalSink` resampler flush** emitted the last converted chunk a second time instead of
  the converter's tail: `write` now clears the scratch after queuing it. Tests:
  `write_clears_the_scratch_and_flush_emits_the_converters_tail`,
  `slots_for_is_an_upper_bound_on_the_converted_frame`; the device-gated rate-fallback
  test's two wrong assertions (`slots_for(8) >= 16`, `device_samples(1600) == 0`) fixed.
- **`owb-mix-plug`: deterministic offline bounce.** The audio callback took frames only from
  the producer's async ring (2 ms passes, 3-frame lookahead) and repeated the last frame on
  a miss; a qtractor freewheel export (≈45× realtime) outran the producer, lost the shape
  and differed run to run. On a ring miss the callback now renders
  `frame_at((k + 0.5)·bpf)` inline through a `FrameSource` (document mutex taken on that
  path only); `rt::grid_beat` is the one grid rule the producer and the inline path share,
  so ring frames and rendered frames are bit-identical. Tests:
  `a_missed_frame_is_rendered_at_the_frame_centre_not_repeated`,
  `the_frame_source_does_not_change_the_output`, `grid_beat_is_the_offline_render_beat`.
  `docs/mix.md` and the `lib.rs` header now describe the ring as a prefetch cache.
- **Docs**: `docs/instrument.md` Known limits — host automation is effective for the five
  live `inst.*` params only (the other 36 are baked at `initialize`), and the instrument
  plays the beat-0 frame loop, not the timeline; `docs/live.md` Known limits — the Show
  plugin has no in-DAW observable and qtractor feeds MIDI only to MIDI-track chains;
  `docs/gui.md` dry mode (samples the frame start; the CLI/render/plugin sample the centre).

### Added (desktop app, Render dialog)

- **Full-definition render from the GUI** — `Render…` (top bar, key `R`) opens a dialog that
  renders **audio only (24-bit stereo WAV)** or **audio + video (WAV + H.264 MP4)** of either
  the open `.owb` timeline (whole set, one pass, optional music bed) or the Rack's own loop
  (`motion.loop` frames × loops), at 512² / 1024² / 2048² / 4096² and 30 / 60 / 120 fps
  (stream rate = fps × samples per frame), with a progress bar, frame counter, elapsed/ETA
  and Cancel. Video needs `ffmpeg` on PATH — the dialog probes it (`render_capabilities`) and
  offers audio only when it is missing.
  - **One implementation**: `owb-cli` is now a lib + bin (`owb_cli::api`):
    `render_project_file` runs the exact pipeline `owb project render` drives
    (`pipeline::render_with` — engine, cue looks/transitions, music bed, WAV writer, CRT
    simulator, ffmpeg pipe) and `render_rack` loops the Rack's live graph (`rack_graph` at
    the frame's beat, `frame_samples` for the budget, one simulator across the clip) so the
    render matches what the preview draws frame for frame. `ffmpeg_available()` is the PATH
    probe. A stop or failure removes the partial outputs.
  - `pipeline::render_with` / `Progress` / `ProgressStage` / `Fail::cancelled` — the progress
    hook (`&mut dyn FnMut(&Progress) -> bool`, `false` cancels between frames) the CLI does
    not use (`render` passes a hook that never stops). `owb-project::rack::frame_samples`
    is the one rule for the Rack's samples-per-frame (graph, live engine — and now the
    render).
  - Tauri commands `render_capabilities`, `render_start`, `render_status`, `render_cancel`
    (`app/src-tauri/src/render.rs`): one job at a time on its own thread, progress polled by
    the dialog, stop flag checked per frame; `fps` is resolved to the stream rate from the
    document's (or the scanner's) frame budget before the thread starts.

### Changed (desktop app, UI cleanup)

- **SCREEN moved out of the Rack** — the screen class is preview only, never in the audio, so
  it is no longer the Rack column's second master block: the look params
  (`look.exposure`/`bloom`/`halo`/`persistence`), `scan.blanking`, the Look type
  (Scope │ Oracle), the profile select and `Reset Look defaults` now live in the
  `⚙ Settings` dialog's **SCREEN** section (`#rackScreenGroups`, `#rackAdvancedScreen`,
  `#lookTabs`, `#selProfile`, `#btnTubeReset`). The Rack rail is Source / Shape / Motion /
  Scan plus the closed `▸ Advanced` disclosure (signal-class rows only).
- **Dead controls removed from the GUI** — every control that only rendered disabled with a
  `not wired yet` note is gone instead of shown: the Export menu's WAV/MP4 items (a single
  `Export PNG` button now runs `save_rendered_png` directly; WAV and MP4 are the Render…
  dialog above), the `▸ Advanced` legacy Warp
  block (the registry `warp.kind` / `warp.amount` / `warp.axis` rows in `▸ 3D transform` were
  the same three parameters), the disabled Animation select (`#pAnim`), the Rack **Morph**
  group (`morph.t`, disabled Target and `mode · sweep` — the Rack graph has no `morph` node;
  morph is a Show cue transition, not an instrument operator), the disabled Source **Height**
  row (hidden while a Fit node normalises it away), the Show header `Open .owb` / `Save`
  buttons (the top-bar `Open` / `Save` already load and write `.owb` on Show), `+ cue` and the
  per-row `✎` / `◀ ▶ ×` cue buttons with their notes, the Show scene form's disabled Signal
  rows and the whole `▸ Edit scene` disclosure (only the screen-class Look rows have a
  command), the developer drawer's Raw camera section, and the Settings dialog's redundant
  footer `Close` button.
- **Duplicate controls unified** — preview raster and preview fps live only in the ⚙ Settings
  dialog (`render.raster`, `render.preview_fps`; the dialog also persists them); the Rack's
  `#selRes` / `#selPlayFps` copies were removed, as was `syncLegacyWarp`. `btnTubeReset` reads
  `Reset Look defaults`.
- **Less work per frame / per edit** — the session log no longer rebuilds its DOM rows on
  every 4th playback frame (it redraws when its drawer section opens), the Graph JSON
  textarea is only pretty-printed while its section is open, slider drags keep one `set_param`
  in flight per parameter (the newest value waits behind it), and paused renders ask for the
  debug trace only while the developer drawer's debug section is open (opening it requests one
  refresh render).
- `perf/gui_profile.py` steps point at the surviving controls (`#param-warp-kind`,
  `#param-motion-preset`, `#settingsPreviewRes`), and the look/profile steps open the Settings
  dialog first (their controls live in `⚙ Settings → SCREEN` now).
- **State-gated Motion rows** — with `motion.preset = off` (the registry default) the
  `motion.amp`, `motion.period_beats` and `motion.phase` rows render disabled with a title,
  since nothing drives them until a preset is picked.

### Performance (desktop app)

- **Animated Rack playback: motion evaluated per frame** — the Rack graph stays
  frame-independent: `RenderRequest` carries `motionPreset`/`motionAmp`/`motionPeriodBeats`/
  `motionPhase`/`bpm` (all optional, so older payloads keep the graph-baked path) and
  `Engine::apply_animation` evaluates the registry motion tracks on the 12 transform slots
  at the frame's beat, writing the transform node params in place. Playing a motion preset
  no longer rebuilds the graph, recompiles the plan, resets the simulator and replays
  0..frame every tick: Orbit at frames 77–119 drops from 739 ms backend / 712 ms advance p50
  (0.92 fps) to 9.4 ms / 0 ms (10.0 fps), byte-identical to the baked `rack_graph` for six
  presets × three frames (tests `engine_motion_matches_the_baked_rack_graph`,
  `engine_motion_playback_never_replays_history`).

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

## Unreleased

See [ROADMAP.md](ROADMAP.md).
