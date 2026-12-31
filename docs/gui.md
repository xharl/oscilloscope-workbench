# Desktop GUI (`app/`)

The Tauri v2 GUI wraps the deterministic headless core in an instrument-style workbench: the
**TEK-2400 plate** — a dark instrument front panel with a nameplate, panel legends, plate knobs,
a phosphor CRT and a 26 px status strip. It is a static web frontend (HTML + CSS + vanilla JS, no
npm build) inside a Rust shell that owns the compiled graph plan, the simulator state, audio
devices and the render worker.

Three surfaces share the plate: **Rack** (the instrument), **Sequencer (SEQ)** (the `.owb`
timeline deck) and **Stage** (full-bleed tube). There is no top bar and no bottom status bar:
the nameplate carries the surface rocker `RACK │ SEQ`, the `OPEN` / `SAVE` / `RENDER` / `STAGE`
keys (plus `RESET` on the Rack — SEQ keeps an invisible `RESET` slot so the key cluster, the
LCD and the rocker sit at the same x on both surfaces — and `DEV` on both), each surface has
its own status strip, and
the **Render** / **Settings** sheets, the `?` key map and the `D` developer drawer ride over the
plate.

Front-end files:

| File | Role |
|---|---|
| `app/web/index.html` | The three surfaces, the sheets, the `?` overlay, the drawer. Five stylesheets: `plate.css`, `rack.css`, `show.css`, `stage.css`, `dialogs.css`. |
| `app/web/plate.css` | Shared plate tokens (`--pl-*`), the base reset, and the plate primitives' styles (nameplate, rocker, keycap, LCD, knob, switch, panel, chip, status strip). |
| `app/web/plate.js` | The plate primitives (`OWBPlate`): `knob`, `rocker`, `keycap`, `switch`, `lcd`, `statusStrip`, `sheet`, … — ARIA, pointer drag, keyboard and LCD entry in one place. |
| `app/web/rack.css` | Rack layout: nameplate, panels A–G, flow strip, CRT, transport, G MIXER, MIDI sub-marks. |
| `app/web/show.css` | SEQ layout: cue field, scene panels, triggers, live config, sequence deck. |
| `app/web/stage.css` | Stage: full-viewport ground, bezel, glass, HUD, hints, error badge. |
| `app/web/dialogs.css` | Sheets (Render, Settings, Motion Tracks, trigger map, key map), developer drawer, shared error banner. |
| `app/web/app.js` | The controller: engine bridge, preview worker wiring, state, surfaces, sheets, live/MIDI, Rack play, export/render. |
| `app/web/preview-worker.js` | The preview canvas worker: one `OffscreenCanvas` per target (`rack`, `project`, `stage`), newest-wins draw once per animation frame. |

`app/web/styles.css` is gone: the pre-plate stylesheet was deleted once its last base rules
moved into `plate.css`. There are no legacy top-bar/status-bar elements in the DOM.

## Design

### Plate system

- **Tokens.** `plate.css` defines the one token set every sheet reads: ink levels
  (`--pl-ink`, `--pl-ink-2/3/4`), ground/panel fills (`--pl-ground`, `--pl-panel`, `--pl-panel-2`),
  accent (`--pl-accent` teal, `--pl-amber` warn, `--pl-red` error), hairlines, radii and the
  mono font stack (`--pl-f-mono`, JetBrains Mono with a system fallback; 13 px base, 9–12 px
  legends, 15–22 px LCDs). `rack.css`, `show.css`, `stage.css` and `dialogs.css` carry no
  private colour palette; `styles.css` tokens no longer exist.
- **Base reset** (in `plate.css`, applied once): `box-sizing: border-box`; `html, body` fill the
  window (`1440×880` at 100 %, `overflow: hidden`, ground `#1b1e1d`, no text selection);
  `button/input/select/textarea` inherit the font and colour; `[hidden]` is `display: none !important`;
  thin dark scrollbars. No surface scrolls at 1440×880; only the drawer's body scrolls.
- **Nameplate** (`.pl-head`): brand block (`OWB` over `OSCILLOSCOPE WORKBENCH` — the same on
  Rack and SEQ; the plate is compacted to a 46 px header, the plate inset is 5 px), the LCD slot
  (`#rackLcd` on Rack, `#seqLcd` on SEQ), the surface rocker (`#rackRocker` / `#seqRocker`) and
  the keycaps. The Rack keys are `OPEN`, `SAVE`, `RENDER`, `STAGE`, `RESET` (`#rackReset`) and
  `DEV` (`#rackDevToggle`); the SEQ keys are `OPEN`, `SAVE`, `RENDER`, `STAGE` (`#wbStage`) and
  `DEV` (`#seqDevToggle`). Keycaps carry `data-command` (`open`, `save`, `render`, `stage`,
  `reset`, `dev`). The LCD shows the last-touched control and its value while a knob is
  dragged, an exact entry while typing, and the frame/beat readout when idle.
- **Panels**: `.pl-panel` with a corner letter chip (`A`–`G`), an uppercase legend, a right-side
  hint, `.pl-panel-body`, and the `IN THE AUDIO` / `PREVIEW ONLY` / `READ ONLY` legends. The
  Rack's `SIGNAL` panels are A–D + G; `SCREEN · LOOK` is panel E (preview only, never in the
  audio); F is the OUTPUT/flow facts.
- **Controls**: `knob` renders an SVG arc + pointer + value slot; drag vertically or horizontally
  (fine with Shift), arrow keys ±1 step, PageUp/PageDown ±10 steps, Home/End to the ends,
  double-click/click the value slot (or `Enter`) opens exact entry in the LCD where `Enter`
  commits and `Esc` cancels; right-click is the MIDI-learn gesture on Rack signal knobs.
  `rocker` is a two/three-way segmented switch; `switch` is a plate toggle — click to advance
  one detent, drag 14 px (pointer capture) to step, wheel to step, with a wide hit area; `lcd`
  edits text inline; `statusStrip` has a LED, message, `SIGNAL · IN THE AUDIO` /
  `SCREEN · PREVIEW ONLY` legend, file cell and tempo cell, plus the optional `MOD · SEEK` tag
  (`#rackSeekTag`) and `MUTED` marker.
- **Status strips** (26 px, bottom of each surface): `#rackStatus` in `#rackStatusSlot` and
  `#seqStatus` in `#seqStatusSlot`. Both are the same four cells in the same order — LED +
  message, legend, file, tempo — the only style is `plate.css`; neither surface overrides its
  height, type size or spacing. Rack reads `READY · LOOP ON · 120 FR`, `PLAYING · …`,
  `RENDERING · …`, `ERROR · …` or `PAUSED` with the file cell (`text — "OWB"` or
  `file — name`) and `120.0 BPM · 4/4 · 1600 SMP/FRAME @ 96 KHZ`; SEQ reads
  `READY · 9 CUES · 68.0 BEATS · LOOP ON` (or `READY · NO PROJECT`, flash messages, `ERROR · …`)
  with the open file cell, dirty `•` and the muted badge (`#seqMutedBadge`). The SEQ mix readout
  is not in the strip: it is the `Mix` row of the drawer's `SEQ · CUE FACTS` (`#wbCueMix`,
  `mix: off` / `mix file bed.wav · smooth · A 0.0 dB · B −1.9 dB · xfade 0.25` /
  `mix: per oscillation (document)`).
- **Sheets**: all dialogs are `.overlay` + `.pl-sheet` centred over a dimmed backdrop, with
  `role="dialog"`, `aria-modal="true"`, an accessible title, a close `×`, Esc and backdrop
  close (inert while a render runs). Sections are numbered uppercase legends (`01 SOURCE` …).

### Standalone preview — `owb scope`

There is no plugin editor (the CLAP plugins were retired, #18). The standalone preview is the
CLI: `owb scope <file.owb>` steps the show runtime on the internal clock at `--fps` and serves
the frames over HTTP MJPEG (`/`, `/stream.mjpg`, `/frame.jpg`) for `--res`, `--port`, `--bind`,
`--look` and `--seconds` — the same browser-window pattern `owb view` uses (`docs/live.md`
§Standalone preview). The GUI's own Stage surface is Surface C below.

### Screenshots

All six captures are **1440×880** at device scale 1, taken in headless Chromium against
`app/web` with the mock Tauri bridge. The frame on the CRT is a **real engine frame** —
`owb render --text OWB --frames 3` (1024², ideal-dc, photoreal scope look, sha256
`59e83eb289edff3c25b773be4401a81258823bbacf92249a456a1bb4bee3f349`), Lanczos-downscaled to
the 512² preview raster and fed through the mock bridge's preview/raw/render channels (no
synthetic gradient). The SEQ capture uses the three-cue mock document; the laptop run
(`docs/laptop-test.md` §7) replaces them with real-window captures of the same names.

| File | State |
|---|---|
| [`images/owb-gui-rack.png`](images/owb-gui-rack.png) | Rack at boot: nameplate, panels A–G, CRT, transport, status strip |
| [`images/owb-gui-sequencer.png`](images/owb-gui-sequencer.png) | SEQ: cue field, scene signal/Look, triggers, Go live, live config, sequence deck |
| [`images/owb-gui-stage.png`](images/owb-gui-stage.png) | Stage: full-window bezel, glass and HUD |
| [`images/owb-gui-render.png`](images/owb-gui-render.png) | Render sheet over Rack (source Rack loop, AV output, destination/progress) |
| [`images/owb-gui-settings.png`](images/owb-gui-settings.png) | Settings sheet (AUDIO, MIDI IN, PLAYBACK, OUTPUT, SCREEN, VERSION) |
| [`images/owb-gui-drawer.png`](images/owb-gui-drawer.png) | Rack with the `D` drawer open (Debug trace visible) |

The README hero `images/owb-gui.png` is the same Rack capture. The old `mockup-*.png` design
sheets, `owb-gui-rack-1120.png`, `owb-gui-show*.png`, `owb-gui-windows.png`,
`owb-gui-live-windows.png` and `owb-social.png` were retired with the old UI. The remaining
images are `owb-icon.png`, `owb-scope.png` and `owb-rotate.gif` (README).

![Rack](images/owb-gui-rack.png)

*Rack — the TEK-2400 instrument plate.*

![Sequencer](images/owb-gui-sequencer.png)

*Sequencer (SEQ) — the `.owb` deck.*

![Stage](images/owb-gui-stage.png)

*Stage — the full-bleed tube.*

![Render](images/owb-gui-render.png)

*Render sheet — restyled, not reduced.*

![Settings](images/owb-gui-settings.png)

*Settings sheet — restyled, not reduced.*

![Drawer](images/owb-gui-drawer.png)

*Developer drawer.*

## Surfaces

### Rack (the instrument plate)

The Rack is one oscillation, built per request by the backend (`rack_graph`). Every control is
generated from the `owb-params` registry or is a fixed static view over a registry id.

**SEQ ↔ Rack binding.** The cue field's selected oscillation is the Rack's instrument. On
entering the Rack from SEQ (`setWorkbench(false)` → `bindRackToSeqOsc`), the selected cue's
`resolvedOscillation` is adopted: `graph_read_params` reads the oscillation's graph back into
registry values + its source node (the inverse of `rack_graph` — `owb_project::rack::graph_values`:
every slot `targets::read` resolves, plus `warp.kind` from the warp node's kind), `applyOscParams`
restores profile / look / motion / mix, the mixer block and `cc_bindings` ride along; the Rack
then edits the param-built instrument as usual (`state.customGraph` stays null, so every knob
works). Any Rack edit (`writeParam`, `markRackChange`, a picked source) flags the binding dirty;
entering SEQ (`flushRackOscToSeq`) writes the Rack state back into the bound graph **in place**
(`graph_patch_params` → `owb_project::rack::patch_rack_graph`): the source node takes the Rack's
source, the first warp node's kind follows `warp.kind`, and every registry id whose slot the graph
carries is written through `targets::write` — a slot that already reads back the value is left
alone — so the nodes the Rack's chain never builds (`hatch`, `resample`, `select-group`, `morph`)
keep their slots and edges. A fresh Rack graph (`buildOscillation` → `rack_graph`) is the fallback,
used only when there is no bound graph to patch. The oscillation is replaced under the bound name
with one `{op:'oscSet', oscillation}` batch — in place, keeping the cue's binding and the parts the
Rack does not model (`camera`, `morph`, `notes`). Two more fields the Rack has no control for ride
through `state.rackOrigin` (`noteRackOrigin`, set when the oscillation is adopted, cleared when the
Rack becomes a fresh instrument): `look.slow_tau_ms` — not a registry id, so the write-back carries
the value the oscillation was loaded with, not `OscLook`'s 50 ms default — and whether the
oscillation had a `mix` block at all. `mix` is `Option<OscMix>`, so `buildOscillation` emits it only
when the oscillation already had one or the Rack's mixer changed since the load (`mixerKey`: source,
path/device, mute, law and the four `mix.*` values); a knob edit on an oscillation with no mixer
writes no `mix` key. Opening a `.osc` or a bare graph JSON on the Rack drops the binding
(`state.rackOsc = null`); a picked `.osc` also records its own slow tail and mixer state, so SAVE
rewrites it unchanged.

- **Panel A — SOURCE** (`#rackPanelA`). The `TEXT │ FILE` rocker (`#rackSourceRocker` → generated
  `#rackSourceRockerUi`), the glyph slot (`#rackGlyphSlot`, `#rackGlyphValue`) that opens text
  entry in the LCD (`Enter`/click; `ABCD` is drawn through the glyph path), the FILE block
  (`#rackFileSource`, `#fileDrop`, `#fileKindBadge`, `#filePath`, `#btnPickSource` →
  `pick_file {kind:'source'}`; an SVG/DXF/G-code/STL/OBJ/GLB/PNG/JPG/CSV is imported through a
  `reflect` node and renders upright), the height row (`#rackHeightRow`) which is hidden under
  the Rack's fit node so `source.height` has no Rack control, and the empty-source note
  (`#rackSourceEmptyNote`).
- **Panel B — SHAPE** (`#rackPanelB`). `#rackShapeGrid`: `fit.margin`, `xform.rz`, `xform.sx`,
  `xform.sy`, `xform.tx`, `xform.ty` (offset X/Y translate only; width/height unchanged),
  `warp.amount` ("Warp"), `hatch.spacing` ("Hatch") and `resample.max_step` ("Resample"). The
  closed `▸ 3D TRANSFORM` disclosure (`#rack3d`, summary `#rack3dSummary`, value strip
  `#rack3dVals`, camera line `#rack3dCam`, body `#rack3dBody`) holds `xform.rx/ry/tz/sz`,
  `xform.sh_xy/xz/yz`, `warp.kind`, `warp.axis`, `hatch.angle_deg`, `select.group` and
  `cam.mode/yaw/pitch/dist/fov/ortho_h` — every row enabled and consumed by the built graph.
  `xform.tz`/`sz` are inert under `ortho` (expected); `warp.kind` has no `none` — `amount = 0`
  is the identity; `warp.axis` is ignored by `spherize`.
- **Panel C — MOTION** (`#rackPanelC`). `#rackMotionPreset` (the 14 `MOTION_PRESETS` entries:
  `off`, `sway`, `spin_x`, `spin_y`, `spin_z`, `tumble`, `orbit`, `bob`, `pulse`, `roll`,
  `flip_x`, `flip_y`, `wobble`, `custom`), `#rackMotionGrid` (`motion.amp`,
  `motion.period_beats`, `motion.phase`) disabled while the preset is `off` (`#rackMotionNote`
  says why), the `Tracks…` key (`#rackMotionTracks`, opens the Motion Tracks sheet — below) and the
  loop row (`#rackLoopKey`, `motion.loop` 1–600 frames). The preset expands into tracks
  (`MOTION_PRESETS` → `preset_tracks`) evaluated at the frame's beat; `custom` evaluates
  the oscillation's own `motion.tracks` (`state.motionTracks`, sent as
  `RackRequest.motionTracks`); `motion.loop` is the preview/loop length.
- **Panel D — SCAN** (`#rackPanelD`). `#rackScanOrder` (trace order), `#rackScanBudget`,
  `#rackScanSamples` (`scan.samples`), `#rackScanBlank` (`scan.blanking`). Samples/budget
  change trace resolution and allocation.
- **Panel E — SCREEN · LOOK** (`#rackPanelE`). Preview only, never in the audio:
  `#rackLookGrid` (`look.exposure`, `look.bloom`, `look.halo`, `look.persistence`), `#lookTabs`
  (`Scope` / `Oracle`), `#selProfile` (profile select), the `RESET LOOK DEFAULTS` key
  (`#btnTubeReset` / `#rackLookDefaults`), and the facts `#rackFactLook`, `#rackFactProfile`,
  `#rackFactRaster`, `#rackFactFps`, `#rackFactBlanking`.
- **Panel F — OUTPUT / flow** (`#rackPanelF`). `#rackFlow` and the facts
  `#rackFactFrameClock`, `#rackFactSignalCount`, `#rackFactScreenCount`, `#rackFactLoop`,
  `#rackFactRasterSize`.
- **Panel G — MIXER** (`#rackPanelG`). Channel B source rocker `OFF │ FILE │ STREAM`
  (`#rackMixSource`, generated `#rackMixSourceRocker`; `STREAM` appears only when
  `audio_inputs` returns a device, so a device-less host keeps `OFF │ FILE`), the file row
  (`#rackMixFileRow`, `#rackMixFile`, `#rackMixPick` → `pick_file {kind:'music'}`,
  `#rackMixClear`), the stream row (`#rackMixStreamRow`, `#rackMixDevice` select — `default
  input` plus every capture/loopback device, a saved id missing on this host listed as
  `not found` —, `#rackMixDeviceRefresh` ↻ re-lists, `#rackMixStreamStat` shows the live
  capture status `48 kHz · 2 ch · 40 ms buffer · dropouts N` or the D7 note `saved device not
  found — using default input`, `#rackMixStreamNote` says `preview shows channel A only while
  paused`), `#rackMixGrid` (`mix.gain_a`, `mix.gain_b`, `mix.xfade`, `mix.law`),
  `#rackMixXfadeRead`, `#rackMixLawLegend` (`Linear · Equal pwr · Smooth`), the monitor mute
  key (`#rackMuteKey` + `M`), and the audio line (`#rackAudioLine`: `audio: preview only · <fps>
  fps` paused, `audio: <device> · <fps> fps · <ms> ms` playing — the `· <ms> ms` latency term
  appears once `rack_play_status.latencyMs` is nonzero, and a device that took a fallback rate
  appends `· <fs> device (<requestedFs> requested)` (#39) —, `muted`, or `preview only — <error>`;
  the device name, underruns and any rejected-update error ride the line's title and
  `rack_play_status`). The mix block is saved with the `.osc`, applied by the Rack play thread
  and the offline Rack render, and `source = stream` is captured live (`owb-audio::capture`).
  **One frame bus (issue #36):** while the play thread runs it is the picture's producer — every
  frame's post-mix block (`xy` = the slice the sink is fed, `n`, the frame index, the gains echo
  and the beat) is published on `RackPlayHandle`'s `FrameBus`, and the preview snapshot's
  `liveFrames` makes the preview thread draw the newest block (`Engine::preview_live_frame`)
  through the Rack's own tube instead of evaluating the graph a second time. Latest-wins: a tick
  with no new block sends nothing, a failed start (a custom graph, a dead device) leaves
  `liveFrames` off and the preview on its own graph render. The oscillation's `tap_modulators`
  (issue #25) ride on the request (`RackRequest.tapModulators`) and are latched by the play
  thread from channel B — they are authored in the `.osc`/`.owb`, there is no Rack control for
  them — and because the preview draws the play thread's own frames, the latched values show
  while a bed with modulators plays.
- **CRT** (`#rackCrtSlot`): the bezel, `#scopeScreen` (`.screen-empty` with the `.boot-ring`
  spinner until the first frame sets `.has-frame`), `#scopeCanvas` (raw RGBA preview), the
  paused PNG path `#scopeImg`, OSD spans (`#osdChannel`, `#osdRes`, `#osdFrame`, `#osdProfile`,
  `#osdLook`) and the chin/status line (`#scopeStatus`). A `.rk-tube-empty` overlay shows
  `NO SIGNAL` / the render error.
- **Transport**: `#btnPlay` with `#iconPlay`/`#iconPause`, `#rackPrev`/`#rackNext`, `#timeline`
  scrubber, `#rkScrubFill`/`#rkScrubThumb`, `#frameReadout` (`FRAME 000 / 119`) and
  `#timeReadout` (`0.000 S · 60.00 HZ SCOPE · 1600 SMP @ 96 KHZ`). `Space` toggles playback and
  the audible play thread; `←`/`→` step a frame, `Home` rewinds.
- **States**: boot (`#bootRing` pre-frame, status `READY`); empty source (`#scopeScreen.is-empty`,
  Play disabled, `READY · NO SOURCE`); playing (`PLAYING · …`, pause glyph); paused; rendering;
  error (red panel chip, `ERROR · …` in the strip, shared banner for project errors); SEQ with
  no document yet (`#wbEmpty` `NO PROJECT` + `#wbHint`) and the untitled empty document below.
- **Reset**: the nameplate `RESET` key (`#rackReset`) calls `reset_params` — every registry id
  back to its spec default, the live transform to its identity, the cached plan dropped,
  controls re-seeded; `LOOK DEFAULTS` (`#btnTubeReset`) writes only the four look ids and
  `look.kind`/`profile.kind` views stay in sync.

#### Edit classes and fast seek

- **Signal-class edits** (knobs in A–D and G, source changes, scan rows) take the **fast-seek**
  path: the snapshot is sent with `fastSeek: true`, the backend replays only the phosphor's
  visible tail (12 frames at the default look — τ 50 ms × ln 48 at the 60 Hz scope rate), and
  the `MOD · SEEK` tag (`#rackSeekTag`) shows while that frame is on screen. A 40 ms
  coalescing window batches rapid pointer moves. The budget is 40 ms.
  **The fast-seek path is the same whether the transport is playing or paused**: a playing edit
  that fell back to an exact replay re-ran the whole history from frame 0 on every drag tick
  (frame × ~2 ms at 512²: a 100–250 ms stall per tick mid-loop), which froze the preview while
  the audible thread kept playing. While the transport runs, the fast-seek stays for the rest
  of the drag (the 300 ms idle converge is deferred to Space-stop / export — an exact replay
  from frame 0 mid-playback would stall the loop); paused, the exact frame follows the 300 ms
  idle window.
- **Screen-class edits** (`look.*`, `look.kind`, `profile.kind`, `render.*`) never enter the
  audio path: they are composited as **one exact frame** from the current beam energy (no
  replay). A `look.*` edit is coalesced for 30 ms only while its knob is under the pointer
  (`editState.knobDrag`); a committed edit — pointer up, LCD entry, keyboard step — requests
  the exact frame at once and flushes the queued `set_param` (issue #8). The budget is 20 ms;
  the measured paused look edit in the headless harness is inside it (see *Profiling*).
- **Exact replay gates**: `Export PNG`, the paused frame after playback, save and render never
  carry `fastSeek`; `exportPng()` first runs one `fastSeek: false` render when the last shown
  frame was a fast-seek frame.
- **Replay policy** (issue #22): Settings → PLAYBACK → **Replay tail** caps the fast-seek window
  in frames (`0` = never send `fastSeek`: every edit replays exactly from frame 0; default 96 =
  the look's own `ceil(ln 48 · τ · fps)` window, unchanged); **Exact settle** is the idle delay
  (default 300 ms) before the exact frame replaces the fast-seek frame — both persisted in
  `settings.json` (`replayTailFrames`, `replaySettleMs`) and applied to the render worker at
  boot and on Save. A cue's deck thumbnail is single-exposure, so it never replays at all.

#### Audible play, MIDI CC learn, mixer, export

- **Space / Play** starts the preview loop and, beside it, the audible play thread
  (`rack_play_start {request, options}`; `rack_play_update` on snapshot coalescing,
  `rack_play_mute`, `rack_play_stop`, poll `rack_play_status` at ~15 Hz). The thread renders the
  same `RackRequest` through the simulator and writes to the cpal sink (ALSA/WASAPI) through a
  5 ms `RampedGains` per-sample ramp, so gain and mute changes do not click. The thread also
  taps **channel B pre-mix** — the bed slice for `file`, one frame of captured input for
  `stream`, never the post-mix frame — through `owb-react::Tap` at `fs / n` frames per second;
  every completed tap frame latches the document's `Oscillation.tap_modulators` into the
  registry (`Layer::Track`, under the CC layer) before that frame's graph and mixer gains are
  built, so a modulated parameter changes once per tap frame and never mid-frame. An empty
  modulator list or `source = off` leaves the tap idle and the frame unchanged. `M`/`MUTE` toggles
  the thread mute (seeded from the document `mix.mute`; the badge shows `MUTED`). A refused
  start never blocks the preview: the audio line reads `audio: preview only — <error>`. With a
  custom `.osc`/graph loaded, audible Play refuses with `custom graph — preview only` and the
  Rack render with the same note — a custom graph is preview-only.
- **MIDI CC learn** (right-click a continuous Rack signal knob): `midi_learn {id}` arms the
  learn; the value slot shows `LEARN …`, the LCD `<id> · move a CC`, the strip
  `<id> · move a CC`. The next control change on the enabled MIDI-IN input binds it
  (`midi_learn_status` returns the outcome once), the knob gains a `CC n` sub-mark, and the
  `D` drawer's `CC BINDINGS` lists it. Right-click a bound knob → `Unbind MIDI`; `Esc` or a
  second right-click cancels a learn; a reserved CC 20–23 or a screen/verb-class id is refused
  with the validation message. A cancel or a refused CC restores the LCD idle readout and its
  idle timer, and a silent cancel (re-target) still disarms the backend arm
  (`midi_learn {id: null}`). `midi_bindings` mirrors the document's list to the backend CC
  runtime; each frame header echoes only changed overridden ids (`cc: [{id, value}]`) — a bound
  CC whose controller moved, or a live OSC `/owb/param` write (issue #33; the OSC value rides the
  same override map and needs no binding) — the knob arc
  and value follow the echo without writing the registry, and the moving edit uses fast-seek
  while CCs or OSC writes arrive with one exact replay 300 ms after the last one. Settings → **MIDI IN**
  enables the input and selects the port (`midi_ports`; `settings.json` `midiInEnabled` /
  `midiInPort`). When that reader owns the same port a `clock: "midi"` live run follows, it
  forwards clock/transport and note/CC messages to the live session (`SharedClockPump`,
  issue #70), so mapped trigger rows still fire and the take records. CC 20–23 are reserved
  for the mixer; a custom `.osc`/graph follows a CC on the
  audible thread and knob echo, not the preview frame rebuilder.
- **Export PNG** (`E` / the nameplate key path): `pick_save_path {defaultName, extension:'png'}`
  then `save_rendered_png {path, frame}` with the shown frame index; on SEQ/Stage it exports the
  shown project frame from the same export slots. A stale frame is refused with an error naming
  both frames rather than writing a picture the user did not see.
- **Render** (`R`): opens the Render sheet (§Sheets). The Render path writes a full-definition
  WAV (24-bit stereo) and, with Audio + video, an MP4 of the same frames (ffmpeg on `PATH`;
  the sheet disables AV with a note when `render_capabilities.ffmpeg` is false and offers audio
  only).
- **Open / Save**: `OPEN` (`pick_file {kind:'graph'}`) accepts `.osc`, graph JSON or `.owb`
  (an `.owb` routes to the SEQ loader); `SAVE` writes `<name>.osc` (or a graph JSON path) via
  `osc_save` / `save_project`. Save refuses the other kind's extension. Opening/saving the Rack
  reads/writes `Oscillation {graph, mix, cc_bindings, look, …}`.

### Sequencer (SEQ) — the `.owb` deck

The SEQ surface (`#seqSurface`, shown by `.app.project-view`) is the project timeline deck on
the same plate vocabulary.

- **Nameplate** (`#seqHeadR`): rocker `RACK │ SEQ` (`#seqRocker`), `OPEN`, `SAVE`, `RENDER`,
  `STAGE` (`#wbStage`), `DEV` (`#seqDevToggle`), and the LCD `#seqLcd` (`BEAT n / total · CUE i
  / n · name · bpm`). `#seqStatus` (`#seqStatusSlot`) carries the READY/flash/ERROR line, file
  cell with dirty `•` and the muted badge — the same four cells as the Rack strip.
- **CRT** (`#seqCrtSlot`): `#wbScreen` with `.has-frame`, `#wbCanvas` (preview channel with
  `surface:"project"`), `#wbEmpty` (`NO PROJECT` without a document, `EMPTY PROJECT` on the
  untitled draft, `.boot-ring`), the OSD spans `#wbOsdCue`,
  `#wbOsdBeat`, `#wbOsdRes`, `#wbOsdProfile`, `#seqScopeHz`, `#wbBeatLine` and `#wbOsdMs`.
- **Cue field** (`#seqCuePanel`, title `#seqCueTitle`): `+ CUE` (`#seqCueAdd`), reorder
  (`#seqCueMovePrev`/`#seqCueMoveNext`), delete (`#seqCueDel`), `+ OSC` (`#seqOscAdd`) and
  `IMPORT .osc` (`#seqOscImport`), the first-run hint `#wbHint`;
  per-cue `KIND` (`#seqCueKindSlot`: cut / blend / morph), `EASE` (`#seqCueEaseSlot`: linear /
  in / out / in_out), `BEATS` (`#seqCueBeatsSlot`), `LEN` (`#seqCueLenSlot`, 0.25–1024 beats in
  0.25 steps), `START`/`END` (`#seqCueStart`/`#seqCueEnd`), and the `AFTER THIS CUE` list
  (`#seqAfterList`, `#seqAfterIx`). Every edit is one validated `project_save` batch
  (`ops`: `oscAdd`, `oscSet`, `cueAdd`, `cueRemove`, `cueMove`, `cueLength`, `cueTransition`, `cueOscillation`,
  `cueScene`, `sceneEnsure`, `sceneParam`, `sceneLook`); a refused op writes nothing, shows the
  engine message on the banner/strip, and snaps the widgets back. Selecting another cue and
  switching to the Rack loads that cue's oscillation there; Rack edits come back as one
  `oscSet` batch when SEQ is entered again (see the Rack section).
- **`+ OSC` / `IMPORT .osc`** — the only way a new oscillation enters an `.owb` from the GUI. Both
  send one `project_save` batch: `{op:'oscAdd', oscillation}` with the full `.osc` body
  (`name`, `profile`, `graph`, `motion`, `look`, `mix`, `cc_bindings`), followed by
  `{op:'cueAdd', after:<selected>, oscillation:<name>, lengthBeats:4, transition:cut}` so the
  new oscillation is immediately playable; the cue after the selected one is selected and
  parked at its start. `+ OSC` snapshots the Rack's current instrument
  (`buildOscillation`); its name base is the Rack's loaded document stem (`osc` when the Rack
  is on `untitled.owbproj`), made unique with `base`, `base-2`, `base-3`… (`uniqueOscName`).
  `IMPORT .osc` calls `pick_file {kind:'osc'}` → `osc_open` and names it after the file stem,
  made unique the same way. `oscAdd` refuses a name the project already uses, an unknown
  profile, an invalid look/motion/mix, and a graph that does not compile (checked against
  the catalog in `apply_project_edit` before the write). With no project open both buttons
  are disabled; on the untitled empty draft they are live — they are how the draft gets its
  first oscillation and cue. `+ CUE` needs a cue to copy, or an oscillation to point at
  (it appends on `oscillations[0]` while the draft has no cue).
- **Scene signal** (`#seqSigPanel`, `#seqSceneIx`, `#seqSignalGrid`, `#seqChainNote`): `SCENE
  SIGNAL` knobs `fit.margin`, `warp.amount`, `motion.amp`, `motion.period_beats`, editing the
  selected cue's scene override. A cue with no scene first creates `<oscillation>-scene`
  (`sceneEnsure`), points the cue at it (`cueScene`) and then sets the parameter (`sceneParam`).
- **Screen · Look** (`#seqScreenPanel`, `#seqLookCaption`, `#seqLookGrid`, facts
  `#seqFactLook`/`#seqFactProfile`/`#seqFactRaster`): Look knobs `look.exposure/bloom/halo/
  persistence` are preview-only. With a named scene they edit `sceneLook` (stored in the
  `.owb`); without one they are per-cue preview-only overrides on the preview request
  (`exposure`/`bloom`/`halo`/`persistence`), never saved and never in the audio.
- **Triggers** (`#seqTrigPanel`): `#seqJackBay` summarises up to six rows (`#seqTrigMore` for
  the rest); `ARM` (`#seqTrigArm`, `aria-pressed`) arms the bay and `EDIT` (`#seqTrigEdit`) opens
  the trigger-map sheet `#wbTriggers` (`#wbTrigTag`, `#wbTrigTable` `On / Value / Action /
  Target`, `#wbAddTrigger`, `#wbSaveTrig`, `#seqTrigClose`). Actions `next`/`prev`/`goto`/
  `hold`/`resume`; a row the table cannot represent is a disabled read-only pass-through row
  (`wb-trig-raw` with the raw JSON title) and is saved verbatim. Per-row Fire buttons in the
  drawer (`#wbDevFire`, `wbTrigFire-<i>`).
  **Jack bay (issue #24):** a `scene` row is the bay's fire button — with the bay armed and a
  live run listening, its jack tile (`.pl-trg.is-fire.is-armed`, `role=button`, Enter/Space)
  posts `live_fire { row }` and the row's action lands on the run's quantise (`Session::fire_row`).
  Disarmed or not live, a click answers on the status strip and nothing moves; a mapped
  controller note/CC still fires its row either way — the arm only gates the UI's own button.
  The arm is live state (not document data) and is sent to the running transport with
  `live_arm`, so the run refuses a disarmed fire on its own side too. The bay re-renders when a
  run starts or stops (issue #69), so ARM-then-live arms the scene jacks immediately (and stop
  drops the armed look/role) without toggling ARM again.
- **Go live** (`#seqGoLive`): guarded `GO LIVE` (`#wbLiveStart`, `G`), lamp `#seqLiveLamp`,
  `STOP` (`#wbLiveStop`). **Live config** (`#seqLivePanel`): `#wbDry`, `#wbClock`
  (`internal` / `midi`), `#wbMidiPort` + `#wbRefreshPorts`, `#wbOscPort` (0 = off), `#wbQuantise`
  (`now` / `beat` / `bar`), `#wbDevice` (defaults to the saved output device), the
  `#wbShowAdvanced` music-bed disclosure (`#wbMusic`, `#wbMixShape`, `#wbMixMusic`), live state
  `#wbLiveState` and detail `#wbLiveRead`. Live calls are `live_start`, `live_stop`,
  `live_status`, `live_ports`, `live_devices` plus the desk's three verbs and the take read
  (issue #24): `live_arm`, `live_record`, `live_fire`, `live_take`.
  **Take recorder (issue #24):** `REC` (`#wbRecKey`, only while a run is live) arms the
  recorder for a take; releasing it disarms and publishes the take (`live_take`) — the
  `live_record` reply is the post-disarm snapshot, so the UI's immediate take read has the
  moves and the take row shows `#wbTakeRead` with `KEEP` (`#wbTakeKeep`) and `DISCARD`
  (`#wbTakeDiscard`). KEEP
  writes the take into the open `.owb` through the ordinary edit path (`project_save` with one
  `automationSet` op), so it validates and saves like any other SEQ edit; a refused save leaves
  the take on the row. The read line carries `rec N moves` while recording, `bay armed`,
  `scene <name>` while a scene is up and the last hand-fired row (`fired row 3 · scene "intro"`).
- **Sequence deck** (`#seqDeck`, `#wbCueCount`, `#seqDeckSub`): readouts `#wbBeatRead`,
  `#seqBarRead`, `#wbCueRead`; transport `#wbRewind` (`Home`), `#wbPrev`, `#wbPlay` (`Space`),
  `#wbNext`; BPM knob `#seqBpmSlot` (`#wbBpm`, clamped 20–300, PageUp/Down ×10); `LOOP`
  (`#seqLoopSlot` → `#wbLoop`, `L`); `Q` (`#seqQuantSlot` → `#seqQuantKey`); paging control
  `#seqPageCtl` (`#seqPagePrev`/`#seqPageLabel`/`#seqPageNext`) when there are more than nine
  cues. The ruler `#seqRuler` (`#seqRulerNums`, `#seqRulerTicks`) doubles as the beat scrubber
  `#wbBeat`; `#seqRail` lays out the current nine `.sd-mod[data-index]` modules proportionally
  to `lengthBeats` (click selects and seeks); each module's glass tile `.sd-m-glass` carries a
  **real rendered frame thumbnail** — the cue's first settled frame at the render raster, the
  full single-exposure render (`project_thumbnail`), equal to `owb project render --out --beat
  <startBeat + transitionBeats>`; a `cut` cue's settled beat is its start beat, a `blend` /
  `morph` cue's is the first frame past its transition window (its literal first frame is the
  outgoing cue at amount 0). Thumbnails are cached by a fingerprint of the frame's inputs (the
  raster, tempo, sample budget and path, the first cue's profile, the cue, its oscillation and
  its scene), so a cue edit invalidates its own tile and every tile whose cue it changed (a LEN
  edit moves the following cues' start beats, so their frames change too); only the visible
  nine-cue page is rendered, one request at a time, never while the preview plays or a cue edit
  is in flight;
  `#seqCarriage`/`#seqCarTag` tracks the beat;
  `#seqFootLeft`/`#seqFootRight` prints the rail range, span, tempo, meter, loop and selected
  cue transition. `Digit3`–`Digit9` jump to a cue.
- **Save**: `SAVE` writes the `.owb` through `project_save` (bpm, loop, cue lengths/ops,
  triggers) and flashes `saved <path> — bpm …, N cues, M trigger rows`; an unsaved `.owb` asks
  for a path (`pick_save_path`, extension `owb`), refuses the graph JSON and `.osc` extensions
  and asks before discarding dirty edits.
- **Live lock**: while a live run is on, `#wbPrev`/`#wbNext` are disabled and the cue
  seek/jump keys (`←`/`→`, `Home`, `3`–`9`), `L` and rail clicks are ignored; `Space` still
  toggles the run.
- **Editing invariants**: a loaded transition may span more than 64 beats — the BEATS knob
  raises its max to the loaded span instead of truncating it on the next edit; the reply of an
  in-flight cue-edit batch only applies to fields unchanged since it was sent (concurrent
  BPM/loop/trigger edits survive and keep the dirty flag); an accepted discard after opening
  another file clears the old SEQ document first; opening a `.osc`/graph JSON stops the
  audible play thread and the preview transport; `+ROW` in the trigger sheet is inert without
  a project; a refused `live_stop` clears the local running flag instead of leaving the strip
  in LIVE.

### Stage — the full-bleed tube

- `#stageView` is a fixed full-viewport dark ground (z-index 30, below the drawer 40 and `?`
  overlay 65), hidden until entered; `#app.stage-on` hides the Rack/SEQ work surfaces. It
  contains the `#stageTag` / `#stageTagScene` plate tag, the 590×602 `#stageTube` with
  `#stageBezelLegend`, `#stageScreen` (512×512 glass), `#stageCanvas` (contain-fitted), the
  chin lines `#stageChinL` / `#stageChinR`, the bottom HUD `#stageHud` / `#stageHudChip`
  (`#stageLive`, `#stageCue`, `#stageBeat`, `#stageBar`, `#stageQuant`, `#stageFps`), the mute
  marker `#stageMuteTag`/`#stageMuteText`, the key hints `#stageHint` (`H HUD · F FULLSCREEN ·
  ESC BENCH`) and the error badge `#stageErr`.
- **Frame source**: Stage is an extra target of the preview worker. `preview-worker.js` keeps
  one `OffscreenCanvas` per target (`rack`, `project`, `stage`) and draws newest-wins once per
  animation frame; the backend preview thread emits `[u32 header_len][header JSON][RGBA8]` with
  `surface`, frame metadata and the mixer/CC echo. Entering Stage registers the `stage` target
  and the preview request carries `['project','stage']` from SEQ or `['rack','stage']` from
  Rack; the canvas is contain-fitted in the 512² glass. A failed render keeps the last good
  frame and shows `#stageErr`; the frame is cleared only on exit.
- **HUD**: `● LIVE` green / dim dot, scene → next cue (or Rack source name), beat/bar
  (`bar 3.2 / 16`, or `frame NNN / M` from Rack), quantise (`Q now|beat|bar` or `Q —` from
  Rack), fps over a 1 s window (`— fps` when stale), `MUTED` when the mix is muted. It fades
  after 5 s without input; `H` toggles it and any key/pointer brings it back.
- **Keys**: entered from Rack or SEQ with `F`/`STAGE`; `F` toggles fullscreen through
  `set_fullscreen {fullscreen}` (webview window `main`; falls back to
  `document.documentElement.requestFullscreen()` if refused); `Esc` exits to the previous
  surface (`rack` or `show`) with state intact. From Rack, `Space`/`←`/`→`/`Home`/`M` mirror the
  Rack transport; from SEQ, `Space`, `←`/`→` step cues, `Home` beat 0, `G` live, `Digit1`–`9`
  jump to cues; `D` still opens the drawer and `?` the key map.
- **Output path (D7)**: the window is the Stage surface by default; the optional NDI output
  (issue #28) routes the same frame to an NDI 6 sender while the Stage view is up. The build
  feature `ndi` (`cd app/src-tauri && cargo build --release --features ndi`) compiles
  `owb-video-out` with `grafton-ndi` (the runtime is loaded dynamically — no NDI SDK at build
  time; needs Rust 1.88 and the NDI 6 runtime installed); the base build pulls no video
  dependency and the transport is unchanged. Runtime control is Settings **OUTPUT**
  (`videoOut` / `videoOutName`), and the preview request carries `stage: true` while the Stage
  view is up, so the preview thread forwards the RGBA frame to the sink after the webview send.
  Spout and recording stay out of scope. See [`docs/live.md`](live.md) §Stage output path.

### Sheets, overlays and the developer drawer

- **Render sheet** (`#renderDialog`, title `#renderTitle`; eight sections, 36 ids): **SOURCE**
  (`#renderSourceTabs`: `SEQ timeline (.owb)` / `Rack loop`; the SEQ tab is disabled with
  `#renderSourceNote` when there is no saved `.owb` or the project is unsaved; the default is
  the surface it opened from); **OUTPUT** (`#renderOutTabs`: `Audio + video (WAV + MP4)` /
  `Audio only (WAV)`; `render_capabilities` is asked on open and AV is disabled with
  `#renderOutNote` `ffmpeg not found on PATH` when missing); **RASTER** (`#renderRes`: 512²,
  1024² default, 2048², 4096²) and **FRAME RATE** (`#renderFps`: 30, 60 default, 120 fps — the
  stream rate is `fps × samples per frame`); **MIXER** (read-only `#renderMixerBlock` /
  `#renderMixerLine`: `B: off`, or the live gains/law summary, or `mix: per oscillation
  (document)`); **LOOP** (Rack only, `#renderRackBlock`: `#renderLoops` 1–8 repeats × the
  registry `motion.loop`, readout `#renderLoopRead`, `#renderMotionNote` when the preset is
  off); **DESTINATION** (`#renderDest`, `#renderDestPick` → `pick_save_path {defaultName:
  'owb-render', extension:'wav'}`, `#renderOutFiles` listing `<stem>.wav` and `<stem>.mp4`);
  **PROGRESS** (`#renderBarTrack`/`#renderBarFill`, `#renderStage`, `#renderElapsed`,
  `#renderEta`, `#renderStateTag` `IDLE`/`RUNNING`/`DONE`/`CANCELLED`/`FAILED`, `#renderResult`,
  `#renderOutputs`); actions `#renderGo` (enabled only with a destination), `#renderCancel`,
  `#renderClose` (close/Esc/backdrop inert while running). Polls `render_status` every 120 ms,
  ignores replies for another job id, re-enables the form on `done`/`failed`/`cancelled`.
  Both sources and both outputs are the earlier dialog's fields, restyled — nothing was removed.
- **Motion Tracks sheet** (`#motionDialog`, title `#motionTitle`, `#motionCloseX`, Esc/backdrop
  close, opened by `#rackMotionTracks` on Rack panel C, issue #26): edits the Rack
  oscillation's `MotionSpec.tracks` — the `custom` preset's own list. Left: the track list
  (`#motionTrackList`, `#motionTrackCount`, `+ Add track` `#motionAddTrack`), the Preset
  panel (`#motionPresetName`, `Copy to custom` `#motionCopyCustom` while a preset is
  selected) and the 12 allowed `xform.*` targets. Opened on a preset the list is that
  preset's **read-only** bundle from `motion_preset_tracks`; `Copy to custom` (or Add track)
  materialises it as the oscillation's `custom` tracks. Centre (`#motionEditor`): TARGET
  select (`#mtTarget`), SOURCE rocker (KEYFRAMES / LFO / ENVELOPE), MODE rocker (ADD / SET),
  the curve LCD (`#mtPlot`, one period of the **source** drawn with the engine's own
  modulators — JS ports of `Keyframes::at` / `Lfo::at` / `Envelope::at`), keys as draggable
  diamonds, the play position (`#mtPlay`, `t` chip from `frame × beats_per_frame`), the key
  row (`#mtKeyBeat`, `#mtKeyValue`, ease rocker, `#mtKeyDel`) or the LFO shape rocker /
  envelope fields. Click on the lane adds a key, drag moves beat/value, `⌫` removes
  (two keys minimum). Right (`#motionDoc`): TARGET fields (amount, period, offset, phase),
  the source summary, and the `motion.tracks[i]` JSON exactly as the document stores it
  (`pre.t mt-json`). Footer: `Revert` (`#motionRevert`, back to the last applied list) and
  `Apply to oscillation` (`#motionApply` → `state.motionTracks`, switches `motion.preset`
  to `custom`, marks the Rack dirty and re-renders — an edited `custom` bundle is part of the
  engine's animation key (`last_anim`), so Apply on a held frame rewinds the simulator and
  replays `0..frame` instead of compositing the cached beam, issue #67). The Rack preview,
  the debug render and `.osc` save all read the same list (`motionTracks` in `RackRequest` /
  `RenderRequest`, `motion.tracks` in the `.osc`).
- **Settings sheet** (`#settingsDialog`, title `#settingsTitle`, `#settingsCloseX`, Esc/backdrop
  close; surface keys swallowed while open): **AUDIO** (`#settingsAudioDevice` from
  `live_devices`, first option `System default`, `#settingsAudioRefresh`, `#settingsAudioNote`);
  **MIDI IN** (`#settingsMidiEnable`, `#settingsMidiDevice`, `#settingsMidiRefresh`, note
  `#settingsMidiNote` from `midi_ports`, persisted as `midiInEnabled` / `midiInPort`); **PLAYBACK** (`#settingsPreviewRes`
  256/384/448/512/640/768, `#settingsPreviewFps` 1–60, `#settingsPreviewFpsValue`,
  `#settingsReplayTail` 0–600 frames — the fast-seek replay window cap, 0 = exact replay only —
  and `#settingsReplaySettle` 0–2000 ms, `#settingsReplaySettleValue` — the idle delay before a
  moving signal edit settles on the exact frame, issue #22); **OUTPUT** (`#settingsVideoOut`
  NDI output toggle, `#settingsVideoOutName` source name, note `#settingsVideoOutNote` from
  `video_out_status` — build without NDI / off / armed / live with frames sent / runtime error;
  persisted as `videoOut` / `videoOutName`, issue #28);
  **SCREEN** (`#rackScreenGroups` over `look.exposure/bloom/halo/persistence`,
  `#rackAdvancedScreen` over `scan.blanking`, `#lookTabs` Scope/Oracle, `#selProfile`,
  `#btnTubeReset` Reset Look defaults — the same views as Rack panel E, kept in sync by
  `syncStaticControl()`); **VERSION** (`#settingsVersion`, filled from `boot()`). `#settingsSave`
  writes the raster/fps to the registry and posts `save_settings`
  (`audioOutputDevice`, `midiInEnabled`, `midiInPort`, `previewRes`, `previewFps`,
  `replayTailFrames`, `replaySettleMs`, `videoOut`, `videoOutName`), applies the MIDI-IN
  open/close to the CC runtime, the Stage output settings to the NDI sink and the replay tail
  to the render worker, then shows `saved` in `#settingsStatus`;
  `#settingsReset` sets `render.raster` 512, `render.preview_fps` 10 and writes
  `{audioOutputDevice: null, midiInEnabled: false, midiInPort: null, previewRes: 512,
  previewFps: 10, replayTailFrames: 96, replaySettleMs: 300, videoOut: false,
  videoOutName: 'OWB Stage'}`. Settings persist in `<app config dir>/settings.json` and load at boot via
  `get_settings`; `get_settings` returns the stored value unchanged, while the UI applies the
  nearest allowed raster to an old `previewRes: 1024` (768, and logs why) and clamps fps to
  1–60.
- **`?` key map** (`#helpOverlay`, `#helpTitle`, `#helpClose`; Esc/`×`/backdrop close): the table
  has `Key │ Rack │ SEQ │ Stage` columns and the footer `owb-core · deterministic`; while open
  only `?` and `Esc` act. `?` opens the key map from the base layer only (ignored while
  Settings, Render or the Trigger map sheet is up).
- **Modal focus**: Settings, Render, the Motion Tracks sheet, the `?` key map and the Trigger map sheet take focus when
  they open, trap `Tab`/`Shift+Tab` inside the sheet and return focus to the opener on close.
  The Trigger map sheet owns the global keyboard while it is open; `Esc` closes the topmost
  sheet (Motion Tracks → Render → Settings → Key Map → Trigger map → drawer → Stage → blur field).
- **Trigger-map sheet** (`#wbTriggers`): `#wbTrigTag`, `#wbTrigTable` (`On / Value / Action /
  Target`), `#wbAddTrigger`, `#wbSaveTrig`, `#seqTrigClose`; saves through `project_save`'s
  `triggers` replacement; uneditable rows are read-only pass-throughs saved verbatim.
- **Developer drawer** (`#devDrawer`, fixed right 420 px, hidden by default; `D`, the plate
  `DEV` key or `#devClose`; Esc closes): twelve collapsible sections in order — **Timings**
  (`#devSecTimings`: `#mTotalMs`, `#mEvalMs`, `#mCrtMs`, `#mAdvanceMs`), **Budget**
  (`#devSecBudget`: `#mBudgetPct`, `#budgetFill`), **Client** (`#devSecClient`: `#mTransportMs`,
  `#mHandleMs`, `#mApplyMs`, `#mDecodeMs`, `#mLiveFps`), **Metrics** (`#devSecMetrics`: `#mSamples`,
  `#mScopeFps`, `#mSeam`, `#mNodes`, `#mPeak`, `#mLit`), **Pipeline** (`#devSecPipeline`:
  `#pipelineCount`, `#pipeline`), **Profile** (`#devSecProfile`: `#profileTag`, `#profileName`,
  `#profileDesc`, `#profileFs`, `#profileCoupling`, `#profileTau`), **Session log**
  (`#devSecSession`: `#sessionLog`), **Reading guide** (`#devSecGuide`), **Debug trace**
  (`#devSecDebug`, open: `#viewTabs`, `#paneDebug`, `#debugSamples`, `#debugCanvas`,
  `#debugEmpty`, `#debugTooltip`, `#legendSeam`), **Graph JSON** (`#devSecGraphJson`:
  `#projectNameSide`, `#btnCopyJson`, `#projectJson`, `#btnApplyJson`, `#btnRebuildRack`,
  `#projectModeTag`, `#factNodes`, `#factSink`, `#factPath`, `#wbCueGraph`), **Show facts**
  (`#devSecShow`, open: `#wbCueTag`, `#wbCueOsc`, `#wbCueMix`, `#wbCueProfile`, `#wbCueMotion`, `#wbCueLook`,
  `#wbCueBeats`, `#wbCueTrans`, `#wbCueNodes`, `#wbTrigFireTag`, `#wbDevFire`, `#lookTag`,
  `#factComposite` and the tube facts) and **CC BINDINGS** (`#devSecCc`: one line per binding,
  `CC n → id`). Opening Debug trace re-measures and redraws the canvas; Graph JSON refreshes the
  textarea; Session log redraws; Show refreshes the cue facts. Nothing developer-only is
  visible while the drawer is closed.
- **Error surface**: `#errorBanner` (`role="alert"`, fixed above the status strips, `#errorMsg`,
  `#errorClose`) is the shared banner for SEQ/Stage project errors, `rack_graph` errors and
  live/trigger failures; the Rack additionally shows the red panel chip and `ERROR · …` in its
  status strip; Stage shows `#stageErr`. `wbShowError` writes both the banner and Stage badge.
- **States**: booting (`BOOTING`; failure `OFFLINE` + banner), loading (`RENDERING…`),
  running (`PAUSED`/`PLAYING`), live (`LIVE`; `#wbLiveState` `● LIVE (<clock>, quantise <mode>)
  · cue <n> · beat <b>`, Go live disabled, Stop enabled, SEQ transport and advanced fields
  disabled), error, SEQ with no document yet (`#wbEmpty` `NO PROJECT`), and the untitled empty
  draft (`#wbEmpty` `EMPTY PROJECT`, `#wbHint` "Untitled — + OSC or IMPORT .osc adds the first
  cue · SAVE writes the .owb"): deck reads zero, cue-dependent controls disabled, `+ OSC` /
  `IMPORT .osc` live, Play/Go live disabled until a cue exists, LCD right reads
  `EMPTY · <bpm> BPM`.

### Registry-driven controls

`OWBPlate` builds every control from `param_registry()`'s 62 specs (47 `signal`, 9 `screen`,
6 `verb`); `get_params()` seeds the initial values. Each `ParamView` gives `id`, `label`, `unit`,
`min`/`max`/`default`/`step`, `class`, `automatable`, and the ordered `discrete` list for a
stepped id (`ParamKind` continuous vs stepped is derived from it). The Rack builds panels A–E
and G from the table (`PARAM_DOM_ID` keeps the historical `pMargin`/`pRot`/`pExposure`/… ids for
the fixed rows and other rows get `param-<id-with-dashes>`/`…-value`); SEQ's `SCENE SIGNAL` and
`SCREEN · LOOK` knobs come from the same registry (`seqUi.sceneKnobs` / `seqUi.lookKnobs`). A
row writes through `set_param(id, value)` via `plateControls`, follows the clamped reply, and
keeps one write in flight per id (the newest value waits behind it). `look.kind` / `profile.kind`
/ `render.raster` / `render.preview_fps` are fixed views kept in sync by `syncStaticControl()`.
The only Rack rows that are not built from the registry are the static source controls and
`heightRow` (hidden under the Rack fit node) and the loop key (`motion.loop` is a registry id,
shown as a key). The Rack resets through `reset_params`; the look reset writes the four look ids
to their defaults.

- **Knob contract** (`plate.js`): a knob drags vertically or horizontally (the dominant axis
  wins; `Shift` drags fine), takes arrow keys, `PageUp`/`PageDown` and `Home`/`End` (the ends),
  and opens exact text entry with `Enter`, a double-click or a click on the value slot (the
  shared LCD editor). Typed values are parsed whole (`12abc` is refused; a single comma is the
  decimal point), snapped on a grid anchored at the spec default, then clamped. Right-click on a
  Rack registry knob resets it to the default; the SEQ deck knobs (beats, length, BPM) have no
  default and ignore the context menu.

## Keyboard map

The global `keydown` handler routes `Esc` → cc-learn cancel → Render → Settings → `?` overlay →
trigger sheet → drawer → Stage exit → blur field; then `?`; then the Stage branch (which returns
before the Rack/SEQ branches); then `F`, `D`, `E`, `R`, `L`, `M`, `S`; then `1`/`2`; then the
SEQ branch; then Rack. While `?` or any sheet (Settings, Render, Key Map, Trigger map) is open
the surface keys are swallowed and `?` only opens from the base layer. Typing in an
`input`/`textarea`/`select` never triggers surface keys — a focused range slider is not a
typing field and shortcuts keep working — and while a live run is on the SEQ cue navigation keys
(`←`/`→`, `Home`, `3`–`9`, `L`) are refused. `Space` on a focused button/keycap activates that
control (the handler prevents the native double-fire); `Space`/`Enter` on a focused Rack LCD or
glyph opens the editor only (`stopPropagation`), and `→` on a rocker that switched surfaces
moves focus to the new surface's rocker.

| Key | Rack | SEQ | Stage |
|---|---|---|---|
| `Space` | play/pause (preview + audible play) | play/pause SEQ preview | Rack transport / SEQ preview |
| `←` `→` | step frame ±1 | step beat ±1 | Rack: step frame; SEQ: previous/next cue |
| `Home` | frame 0 (stops playback) | beat 0 | frame 0 / beat 0 |
| `1` / `2` | switch surface Rack / SEQ | switch surface Rack / SEQ | — |
| `3`–`9` | — | jump to cue 3–9 | jump to cue 3–9 |
| `E` | Export PNG | Export PNG | — |
| `R` | Render sheet | Render sheet | — |
| `S` | Settings sheet | Settings sheet | — |
| `D` | developer drawer | developer drawer | developer drawer |
| `L` | loop | loop | — |
| `M` | mute (audible play) | — | Rack Stage: mute |
| `G` | — | Go live / Stop | SEQ Stage: Go live / Stop |
| `F` | enter Stage | enter Stage | toggle fullscreen |
| `H` | — | — | toggle HUD |
| `?` | key map | key map | key map |
| `Esc` | cancel learn / close sheet / overlay / drawer / blur | close sheet / overlay / drawer | close layer then exit Stage |

`Esc` blurs a text field (Rack LCD entry, source text, Settings fields); `Enter` commits LCD/key
edits at the field level.

## Backend contract

`app/src-tauri/src/lib.rs` exposes the engine over Tauri IPC. The webview bridge is
`window.__TAURI__.core.invoke(command, args)`; the names below are the **wire names** (two
commands are Rust functions renamed to `preview_start`/`preview_update` so the front end sees the
same names as before the CC echo wrapper). 57 commands total; the original 29 names are
unchanged, the other 28 are additive.

| Command | Request → response |
|---|---|
| `boot` | no args → `BootInfo { version, profiles: [{ name, note, coupling, fs, phosphorTauMs, exposure }], modules: [{ kind, output, ports, params }], profileLog }` — the boot catalogue and version shown in Settings; `profileLog` is true when `OWB_GUI_PROFILE_LOG` is set. |
| `param_registry` | no args → all 62 `ParamView` specs in table order (`id`, `label`, `unit`, `min`, `max`, `default`, `step`, `class` `signal`/`screen`/`verb`, `automatable`, `discrete` list or `null`) — the Rack/SEQ build their knobs from this. |
| `get_params` | no args → `map id → f64` (resolved current values; defaults until `set_param`/a document write). |
| `set_param` | `{ id, value }` → clamped value. Unknown id is an error and changes nothing; a non-finite value resolves to the spec default; `xform.*` writes go through to the live transform/document; a screen-class id never reaches the audio. |
| `reset_params` | no args → the fresh `get_params` map after every id is back at its spec default, the transform at identity and the cached plan dropped. The Rack `RESET` key. |
| `rack_graph` | `{ req: RackRequest { source, values, frame, samples?, fs?, bpm?, mix?, tapModulators?, motionTracks? } }` → graph JSON (`owb_project::rack::rack_graph`, pure — no worker round-trip). Chain: `source → reflect → fit → xform → warp → project → scan`, every registry value written by id, `motion.*` preset tracks evaluated at the frame's beat (`motion.preset = custom` evaluates `motionTracks` — the oscillation's own `MotionSpec.tracks` — and ignores the preset bundles). `tapModulators` is the oscillation's `tap_modulators` list: the graph builder ignores it (the play thread latches them and the request is validated — one `{target, feature, amount, offset}` row per modulator). `source` is `{kind:'text', text, height?}` or `{kind:'import', nodeKind, path}`; `samples`/`fs`/`bpm` default 1600/96000/120. Only malformed requests error (empty text/path, non-finite `height`/`fs`/`bpm`, non-positive rates, an invalid tap modulator). |
| `get_settings` | no args → `AppSettings { audioOutputDevice: string \| null, midiInEnabled, midiInPort: string \| null, previewRes, previewFps, replayTailFrames, replaySettleMs, videoOut, videoOutName }` from `<app config dir>/settings.json`; missing/malformed file → defaults (`audioOutputDevice:null`, MIDI off, `previewRes:512`, `previewFps:10`, `replayTailFrames:96`, `replaySettleMs:300`, `videoOut:false`, `videoOutName:"OWB Stage"`; a malformed file is kept as `settings.json.bak`). |
| `save_settings` | `{ settings }` → `()`; normalizes (`previewRes` 128–1024, `previewFps` 1–60, non-finite fps → 10, `replayTailFrames` 0–600, `replaySettleMs` 0–5000, `videoOutName` trimmed / control characters dropped / empty → `OWB Stage` / 64 characters max), writes atomically (temp sibling + rename), and applies the MIDI-IN enable/port to the CC runtime, the **Replay tail** cap to the render worker and the Stage output toggle/name to the NDI sink (issue #28). |
| `video_out_status` | no args → `{ compiled, enabled, active, name, framesSent, error: string \| null }` for the Settings OUTPUT note: `compiled` is false on a base build (no `ndi` feature), `active` is true once an NDI sender is attached and holding, `error` carries the last runtime failure (missing NDI runtime, refused sender, bad frame). |
| `render` | `{ req: RenderRequest { graph, frame, profile, resolution, look, streamFs, samples, exposure?, bloom?, halo?, persistence?, animate?, loopFrames?, reset?, debug?, preview?, previewResolution?, fastSeek?, seedParams?, motionPreset?, motionAmp?, motionPeriodBeats?, motionPhase?, motionTracks?, bpm?, music?, mixShape?, mixMusic?, mixFrame?, ccApply?, ccValues?, ccSource?, ccMix? } }` → JSON `RenderResponse` (PNG base64 data URL + `mime`, width/height/RGB flag, `resolution` composite raster, `simResolution`, frame info, timings `totalMs`/`renderMs`/`evalMs`/`crtMs`/`encodeMs`/`advanceMs`, `imageBytes`, pipeline order, energy stats, optional `DebugData { n, xy, z, seamJump }`). Used for the paused debug trace (`debug:true`) and any PNG-path preview; `seedParams:true` only for custom/loaded graphs. |
| `render_raw` | `{ req: RenderRequest }` → binary `tauri::ipc::Response`: `[u32 LE meta_len][meta JSON][RGB8]`; the raw preview payload (`preview` RGB8 only; oracle rejects preview). |
| `save_rendered_png` | `{ path, frame? }` → `()`. Writes the last rendered frame as PNG; refuses a stale `frame` naming both frames; the job runs at the head of the worker queue. The app passes the shown project frame index on SEQ/Stage and the Rack frame on Rack; `project_frame_raw` records project frames in the same export slots. |
| `profile_note` | `{ line }` → `()`; appends a JSONL line when `OWB_GUI_PROFILE_LOG` is set, otherwise a no-op. |
| `audio_inputs` | `[]` → `[{ id, name, kind: "input" \| "loopback", isDefault }]` — the host's capture devices (`owb_audio::capture::input_devices`); `[]` on a host with none, which keeps the Rack's `STREAM` row hidden. |
| `pick_file` | `{ kind }` → `string \| null`. Native open dialog: `graph` → `.osc`/`.json`/`.owbproj` (Rack OPEN; a picked `.owb` routes to SEQ), `project` → `.owb`/`.owbproj`, `source` → SVG/DXF/G-code/NC/STL/OBJ/GLB/PNG/JPG/JPEG/CSV, `music` → `.wav` (mixer bed), `osc` → `.osc` (SEQ `IMPORT .osc`), unknown kind → unfiltered. |
| `pick_save_path` | `{ defaultName, extension }` → `string \| null`; native save dialog; appends `.<extension>` when the chosen name has none (and leaves an existing extension alone). Rack uses `osc`/`png`; SEQ uses `owb`; Render uses `wav` (`defaultName:'owb-render'`). |
| `load_project` | `{ path }` → the file's raw text. The Rack OPEN path uses it for a bare graph JSON custom graph (`nodes`/`edges`); `.osc` files go to `osc_open` and `.owb` files to `project_open`. Errors name the path. |
| `save_project` | `{ path, graph }` → `()`. Parses, compiles against the registry, checks import files, then writes pretty JSON atomically; refuses a graph that cannot compile or whose imports are missing; refuses an `.owb` extension at the UI. |
| `osc_open` | `{ path }` → `OscOpen { oscillation: Oscillation, mix: OscMix \| null, graph: Graph }`: parse a `.osc` (format tag + field validation), returning the oscillation, its mixer block and graph for the Rack. |
| `osc_save` | `{ path, oscillation }` → `()`; validates via `to_osc_json` and writes atomically (a `.osc` document with graph, motion, look, mix, cc bindings, tap modulators). |
| `project_open` | `{ path }` → `ProjectDoc { path/name/bpm/meter/clock/loop/settings, totalBeats, samplesPerFrame, cues: [{ oscillation, startBeat, lengthBeats, endBeat, transitionKind, transitionBeats, transitionEase, profile }], oscillations: [{ name, profile, motion, motionPeriodBeats, motionAmp, motionPhase, motionTracks, exposure, bloom, halo, slowFrac, slowTauMs, mix, graphJson, nodes, ccBindings, tapModulators, camera, morph, notes }], scenes, triggers, automation: [{ sample, id, value }] }`. Validates/compiles and checks imports. `motionTracks` is the `custom` preset's own track list; `tapModulators` the oscillation's audio-tap modulators (the Rack adopts both on bind and writes them back with `oscSet`); `camera`/`morph`/`notes` are passed through untouched. |
| `graph_read_params` | `{ graph }` → `RackSeed { values: {id: value}, source: { mode: "text"\|"file", text, nodeKind } }`: read a graph document back into registry values through `owb_project::rack::graph_values` (`owb_project::targets::read` for every id the graph has a slot for — ids with no node in this document are omitted — plus `warp.kind` from the first warp node's kind) + its source node. The inverse of `rack_graph`; the Rack uses it to adopt the SEQ-selected oscillation. The document must parse but is not compiled. |
| `graph_patch_params` | `{ graph, source: RackSource, values: {id: value} }` → the patched graph as JSON (`owb_project::rack::patch_rack_graph`): the Rack's write-back into a bound graph **in place** — the source node takes `source`'s kind and text, the first warp node's kind follows `warp.kind`, and every registry id with a target in the graph is written through `targets::write` (a slot already at the value is left alone); the nodes the Rack's chain does not build (`hatch`, `resample`, `select-group`, `morph`) and their edges stay. Pure (no worker round-trip), like `rack_graph`. |
| `motion_preset_tracks` | `{ preset, amp, periodBeats, phase }` → `MotionTrack[]` — the track bundle `owb_project::motion::preset_tracks` expands a preset into: the Motion Tracks sheet's read-only list and its `Copy to custom` source. `custom` and `off` expand to `[]`; legacy `spin` resolves like `spin_z`; an unknown label is an error. Pure (no worker round-trip). |
| `project_new` | no args → the same `ProjectDoc` for the **untitled empty draft**: `path` empty, `name: "untitled"`, zero cues, zero oscillations, `bpm 120`. SEQ calls it when it opens with no document, so the cue field is live before any `.owb` exists. The draft validates under the draft rule (`Project::validate_draft`: every rule except "needs at least one cue"); `frame_at` refuses it with `project "untitled" has no cues`. |
| `project_save` | `{ path, edits: ProjectEdits { bpm?, looping?, cueLengthBeats?, triggers?, ops: ProjectEdit[] } }` → the `ProjectDoc` re-opened from the written `.owb`. `ops` are tagged `op` camelCase: `oscAdd`, `oscSet` (replace an existing oscillation in place by name), `cueAdd`, `cueRemove`, `cueMove`, `cueLength`, `cueTransition`, `cueOscillation`, `cueScene`, `sceneEnsure`, `sceneParam`, `sceneLook`, `sceneMotion`, `automationSet` (`{ moves: [{ sample, id, value }] }`: the recorded take, sorted into sample order and validated, an empty list clears the track); an invalid edit never touches the file. `path: ""` edits the untitled draft **in memory** (no write, `cueAdd` with `after: null` appends); a real path validates strictly, so an empty draft is never written — SAVE picks a path and writes the first `.owb`. |
| `project_transport` | `{ bpm, looping }` → `()`: engine-only override of the open project's tempo/loop for the preview frame (no file write; SAVE still writes the document). Errors `project: no document is open` when nothing is loaded. |
| `project_render` | `{ req: ProjectRenderRequest { beat, resolution, previewResolution?, profile?, reset?, exposure?, bloom?, halo?, persistence?, music?, mixShape?, mixMusic?, mixFrame?, cc? } }` → the `render_raw` layout (`[u32 meta][RGB8]`) whose meta adds `beat`, `totalBeats`, `bpm`, `cueIndex`, `cueOscillation`, `beatInCue`, `transitionKind`, `transitionProgress`, `transitionAmount`, `outgoingCue`. The preserved raw single-frame project path (the live SEQ preview uses `preview_start`/`preview_update` with a project surface request). |
| `project_thumbnail` | `{ req: ProjectThumbnailRequest { cueIndex, resolution? } }` → `ProjectThumbnail { cueIndex, beat, frameIndex, width, height, profile, totalMs, pngBase64 }` (issue #22): the cue's first settled frame rendered single-exposure at the full raster — equal to `owb project render --out --beat <startBeat + transitionBeats>` at the same `--res` — as a base64 PNG for the deck tile. Runs on the render worker on a throwaway tube: the preview tube and the export slots are restored, and the engine transport is pinned to the document's bpm/looping for the render. |
| `project_trigger` | `{ beat, trigger }` → `TriggerOutcome { kind: play\|hold\|resume, beat, cueIndex }`: the same semantics a live session applies, exposed as a per-row Fire button. |
| `live_start` | `{ path, options }` → `LiveStatus` of the started run. Opens the project, OSC listener, MIDI port and device; errors name the failing input (dry-mode hint on a device failure; arm-timeout/dead-thread errors leave the status stopped). |
| `live_stop` | no args → the last `LiveStatus` after stopping/joining the run. |
| `live_status` | no args → `LiveStatus { running, dry, clock, quantise, bpm, device, music, mixShape, mixMusic, midiPort, oscPort, beat, cueIndex, cueName, beatInCue, totalBeats, playing, held, state, frames, silentFrames, oscMessages, lastMessage, oscParams, oscIgnored, underruns, underrunsStartup, underrunsDrain, underrunsXrun, latencyMs, realtimeDenied, armed, recording, takeMoves, lastFire, scene, error }`; `underruns` is device silence samples summed by cause (`underrunsStartup` / `underrunsDrain` / `underrunsXrun`), `latencyMs` is the ring fill plus the device lead (`OutputCallbackInfo` `playback − callback`; 0 in dry mode), and `realtimeDenied` says the backend refused the real-time promotion (issue #49). |
| `live_arm` | `{ armed }` → the `LiveStatus` after the run applies it (its next frame). Arms/disarms the jack bay on the running transport. Error when no run is listening or the command times out. |
| `live_record` | `{ armed }` → the post-command `LiveStatus` (its next frame). Arms/disarms the take recorder; a disarm publishes the take for `live_take` before the reply, so an immediate `live_take` sees it (issue #71). Error when no run is listening or the command times out. |
| `live_fire` | `{ row }` → the `LiveStatus` after the run applies it (its next frame). Fires trigger row `row` on the run's quantise; a disarmed bay or a row past the end is reported in `lastFire`, not as an error (a live desk must not lose the run over a mis-click). |
| `live_take` | no args → `AutoMove { sample, id, value }[]`: the last finished take (empty until a `live_record` disarm publishes one). |
| `live_ports` | no args → host MIDI input port names (`[]` when none). |
| `live_devices` | no args → `LiveDevice { id, name, isDefault }[]` (output devices). |
| `preview_start` | `{ req: PreviewRequest, channel: Channel<InvokeResponseBody> }` → `Result<(), String>` (Rust `cc_preview_start`, renamed). Starts the preview thread: `req { surface: 'rack'\|'project', fps, playing, loopPlay, previewRes, simRes, values, hasB, mute, liveFrames, stage, rack?, path?, project? }`; `stage` is true while the Stage view is up and forwards each frame to the Stage output sink (a no-op unless built with `ndi`). `liveFrames` (issue #36) makes the loop tick on the audio thread's frame bus — the Rack play thread's while it runs, the live show's while a live run is active — and draw the newest published post-mix block latest-wins through the surface's own tube instead of evaluating the graph/document; a tick with no new block sends nothing. Frames arrive on the channel as `[u32 LE header_len][header JSON][RGBA8]`; the header is `FrameHeader { v, surface, frame, beat, fps, simRes, previewRes, imageBytes, gains, mute, cc, playing, totalMs, evalMs, crtMs, advanceMs, frameN, scopeFps, totalBeats, bpm, looping, sentAtMs }` (`sentAtMs` is the thread's epoch-ms send stamp behind the XFER readout, #50), wrapping the Rack snapshot for the CC echo. |
| `preview_update` | `{ req: PreviewRequest }` → `()` (Rust `cc_preview_update`, renamed). Replaces the preview snapshot and remembers the Rack snapshot for the CC watcher; no channel argument. |
| `preview_stop` | no args → `Result<(), String>`; stops the preview thread. |
| `preview_ack` | `{ frame }` → `()`; acknowledges frame `frame` (the header's `frame`), releasing it from the preview thread's in-flight window: up to `PLAY_WINDOW` = 3 frames in flight while playing, while a paused exact frame waits for the window to drain and is sent alone (#50). |
| `midi_ports` | no args → host MIDI input port names (`[]` when none); drives Settings MIDI IN. |
| `midi_learn` | `{ id?: string }` → `MidiLearnStatus`: arm (`id: Some`) or cancel (`id: None`); the next control change on the MIDI-IN input binds to `id` with the document rules. |
| `midi_learn_status` | no args → `MidiLearnStatus`; a completed outcome is returned once. |
| `midi_bindings` | `{ bindings?: CcBinding[] }` → `CcBinding[]`: read the runtime's bindings (`bindings` absent/null) or replace them with the open document's list (`osc_open`/`osc_save`/learn/unbind share it). |
| `rack_play_start` | `{ request: RackRequest, options: RackPlayOptions { device?, dry?, fromFrame? } }` → `RackPlayStatus` of the started thread (cpal sink or dry null sink; joins a previous run). |
| `rack_play_update` | `{ request: RackRequest }` → `RackPlayStatus`; coalesced snapshot update while playing. |
| `rack_play_mute` | `{ muted: boolean }` → `RackPlayStatus`; live mute via the 5 ms ramp. |
| `rack_play_stop` | no args → `Result<RackPlayStatus, String>`; stops and joins the thread. |
| `rack_play_status` | no args → `RackPlayStatus { running, muted, dry, device, fs, n, fps, requestedFs, rateFallback, frame, frames, bufferedMs, latencyMs, dropouts, underruns, underrunsStartup, underrunsDrain, underrunsXrun, realtimeDenied, error, mix: { source, gainA, gainB, xfade, law, file, device, bufferedMs, underruns, overruns } … }`; `bufferedMs` is the ring fill and `latencyMs` the estimate (fill + the device lead); `underruns` sums the three causes (`underrunsStartup` / `underrunsDrain` / `underrunsXrun`, #49 — drain stays 0 because the play thread never drains) and `realtimeDenied` says the backend refused the real-time promotion; `requestedFs` is the rate the snapshot asked for and `rateFallback` says the device runs a fallback rate (`fs` / `n` / `fps` then describe the stream built at the device's rate, #39); the audio line and drawer poll it. |
| `set_fullscreen` | `{ fullscreen: boolean }` → `boolean` (the state set on the `main` webview window); error `main window not found` or `fullscreen: …`. |
| `render_capabilities` | no args → `{ ffmpeg: boolean }` — whether an `ffmpeg` on `PATH` answers `-version`; checked when the Render sheet opens. |
| `render_start` | `{ job: RenderJob }` → job id (`u64`). One `RenderJob`, tag `kind` with `deny_unknown_fields`: `{kind:'project', path, wav?, video?, png?, beat, res, fps, look, music?, mixShape?, mixMusic?}` or `{kind:'rack', request: RackRequest, frames, res, fps, look, profile, exposure?, bloom?, halo?, persistence?, wav?, video?}`. One job at a time; `fps` becomes the stream rate (`fps × samples per frame`: the document's budget, or the Rack `scan.samples`/`samples`) before the worker starts; the render runs on a cancel-flag thread. |
| `render_status` | no args → `RenderStatus { id, running, cancelled, stage, done, total, elapsedMs, summary, error, outputs }`; `stage` is `idle`/`prepare`/`audio`/`video`/`frame`/`done`/`cancelled`/`failed`; `summary` is `{ frames, fps, seconds, res, profile, wav, video, png }`. Polled every 120 ms. |
| `render_cancel` | no args → `boolean` (was a job running); the worker sees the flag at the next frame, removes partial outputs and reports `cancelled`. |

### Live playback (`live_*`)

`live_start` hands the beat from the frontend preview clock to `owb_project::ShowRuntime` — the
`Session` plus the scene runtime `owb show`/`owb scope` drive (issue #24: the run used to be a
bare `Session` with no scene hook, so a `scene` trigger row was recorded and went nowhere; now a
scene row from a controller, an OSC `/owb/session/scene/<name>` verb or the jack bay actually
launches the scene and its crossfade). `app/src-tauri` depends on `owb-audio` (the cpal ring
sink: ALSA on Linux, WASAPI on Windows) and `owb-control` (`MidirSource`, the OSC codec).

`options` (all optional): `clock` = `"internal"` (default) or `"midi"`; `bpm` (20–300, internal
clock only); `midiPort` (MIDI clock only; absent = first port); `quantise` = `"now"`/`"beat"`
(default)/`"bar"`; `oscPort` (0 = off, bound on 127.0.0.1); `dry`; `device` (cpal id or name,
absent = host default). SEQ's live strip fills `device` from `#wbDevice`, falling back to the
saved `audioOutputDevice` setting when left on `default output`.

- **Threading.** The run lives on its own `owb-live` thread; `cpal::Stream` is not `Send`, so the
  sink is opened and written there. The render worker never waits on a device. The thread
  publishes a snapshot after every frame; the frontend polls `live_status` at ~15 Hz for the
  readouts (beat, cue, counters) — the **picture** is the frame bus. The loop is paced to the
  frame period (`n / 96000` s); while there is no beat (stopped or MIDI clock not locked) a
  silence frame keeps the device fed.
- **Frame stream.** Each frame is `ProjectEngine::frame_at(beat)` from the session's own engine,
  with the project's own `samples_per_frame`. The preview is bounded by the 8192 samples/frame
  ceiling; no project in `tests/data` exceeds it.
- **One frame bus (issue #36).** Every turn publishes the post-mix block it feeds the sink on
  the show's `FrameBus`: `xy` (document mixer + music bed already summed), `n`, the frame index,
  the gains echo (`[shape_x, shape_y, music_l, music_r]`) and the frame's own beat; a silence
  frame publishes the zeroed block. The SEQ/Stage preview snapshot carries `liveFrames: true`
  while a run is active, so the preview thread draws the newest block latest-wins through the
  document's own tube (`Engine::project_live_frame` — no `frame_at`, no bed read, no second
  tube) and the Stage output forwards the same frame. The bus is cleared when the run ends and
  its `seq` never recycles, so the preview's cursor stays meaningful across runs.
- **MIDI clock.** `clock:"midi"` opens `MidirSource` (a dead port errors listing the ports the
  host heard) and drains it non-blocking every turn; messages go to `Session::on_midi`, so
  `Start`/`Continue`/`Stop`/`Clock` drive the follower (24 ppqn, lock after 24 ticks) and
  note/CC presses fire the trigger map at `quantise`, as `owb project play --clock midi`.
- **OSC.** `oscPort` binds a non-blocking UDP socket on 127.0.0.1 (loopback only). Each turn
  drains up to 64 datagrams, decodes with `owb_control::osc::decode` and feeds `ShowRuntime::on_osc`:
  `/owb/session/next|prev|hold|resume` (no arg), `/owb/session/goto` (cue index, out of range
  ignored), `/owb/session/transport` (`0` stop, `1` start, `2` continue; bare = start),
  `/owb/session/tempo` (bpm 20–300, inert under MIDI clock), and the registry route
  `/owb/param/<group>/<name>` (slashes in the path are dots in the id: `/owb/param/xform/rz`
  writes `xform.rz`). A param write takes one `f`/`i`/`d` value, clamps it through the registry
  spec (`owb_control::osc::to_param` → `ParamSpec::resolve`), writes it into the session's
  automation lane (`Layer::Automation`) so the **next frame** renders it, and mirrors the clamped
  value into the app's controller runtime — the same override map a MIDI CC binding fills — so
  the Rack preview graph rebuild, the Rack play thread and the preview header `cc` echo follow it
  (a knob arc moves without a CC binding). The live override is cleared when the run stops; it is
  never stored in the `.owb`. `oscMessages` counts the datagrams acted on (verbs and applied param
  writes), `oscParams` the applied param writes, `lastMessage` names the last one, and
  `oscIgnored` counts `/owb/param/...` datagrams that were ignored — an unknown id, a non-numeric
  or wrong-arity argument, or the reply-less query form — never fatal. There is no
  `/owb/session/quantise` (the quantise is fixed at `live_start`).
- **Dry mode.** With `dry` there is no device and no MIDI input: the thread steps the internal
  clock by exactly `dt` per frame, samples frame `k` at the frame start (beat
  `k·dt·bpm/60`; `owb project render`/`play --dry` sample the frame centre), OSC still works,
  frames are rendered and dropped.
- **Desk commands (issue #24).** The workbench's three buttons reach the run as messages on a
  channel (`LiveCommand::{Arm, Record, Fire}`), drained at the top of every turn, bounded to 64
  a turn like the OSC surface. A `Fire` is refused while the bay is disarmed (`lastFire` says
  `row N: bay is disarmed`); a row past the end or one the session refuses is reported the same
  way and never stops the run. A fire lands on the run's `quantise`, like `next`/`prev`.
- **Audio tap (issue #25).** With a music bed set (`options.music`), every turn pushes frame
  `k`'s bed slice (`k·n .. k·n+n`, stereo) through one `owb_react::TapPump::for_frames(96000, n)`
  **before** `frame_now`, so the document's `tap_modulators` latch once per video frame
  (`Layer::Track`) and the bed's per-band onsets fire the project's `audio` trigger rows on the
  same clock; the tap reads the pre-mix music input, never the post-mix frame. Without a bed the
  pump is not created and the tap is idle. The GUI live run's music input is the `--music` WAV
  bed only — a capture stream as channel B stays Rack-only.
- **Control recording (issue #24).** Recording is explicit — arm (`live_record true`), play,
  disarm (`live_record false`), as `docs/architecture.md` §16.4 resolved: a live CC binding
  stays live control until recorded. While armed, every turn reads the ids this document's
  `param` trigger rows write and records a move when the value changes
  (`owb_project::AutoMove { sample, id, value }`, one move per change, not per frame, stamped
  with the beat's position on the 96 kHz show grid — `owb_project::automation_sample`, so the
  take replays where it was performed even if the tempo is edited later). An id the desk never
  wrote is not recorded (recording the registry default would overwrite the document's own
  graph value on replay). Disarming publishes the take for `live_take`; the UI writes it into
  the `.owb` through `project_save`'s `automationSet` op. `ProjectEngine::frame_at` applies the
  track: the moves in force at the frame's sample are written after the motion track, so a
  recorded move wins over a motion write of the same id. A document with no track renders
  bit-identically to one written before the field existed.
  *Not yet covered:* the take captures `param`-row moves only — `next`/`prev`/`goto`/`scene`
  firings are not written as automation, and the offline render replays the recorded moves but
  not the scene switches of the pass.
- **Hardware pass (Windows test laptop, 2026-12-26, Windows 11, release GUI).** Driven in the
  real window over WebView2 CDP; raw numbers in [`docs/windows.md`](windows.md) §11 (the old
  Windows screenshot was retired; current captures are under `docs/images/`):
  - Dry + OSC on 127.0.0.1:9123 (quantise `now`): beat 0.20 → 4.90 in 2.35 s (120.00 bpm),
    frames 7 → 148 (60.0 fps), cue 0 → 1 (`badge`).
  - OSC verbs over real UDP (8 in a row): `goto 5` → cue 5 `raster-scan` 36.47; `next` → cue 6
    `waypoints` 44.47; `prev` → cue 5; `hold` → frozen (36.5 → 36.5 over 0.6 s); `resume` →
    playing; `tempo 140` → bpm 140.0; `transport 0` → stopped; `transport 1` → playing from 0;
    `oscMessages` reached 8.
  - WASAPI `Speakers (Realtek(R) Audio)` (default): *Go live* opened it, `underruns` 0, 176
    frames in 2.94 s (60.0 fps), beat 0.07 → 5.93 (119.9 bpm); strip
    `PLAYING · device · internal clock · 120.0 bpm · cue 1 boot-title · B1.83 · 56 frames ·
    "Speakers (Realtek(R) Audio)" (wasapi:…)`; *Stop* left the last snapshot.
  - MIDI: `live_ports` empty on that laptop; `CLOCK = MIDI` is refused with the message naming
    the missing port and pointing at `live_ports` / internal clock.
  - Audible: confirmed by ear on the laptop speakers (the showcase looping live, 0 underruns).
  - Still unobserved on hardware: a DAW MIDI clock 120 → 130 bpm (no MIDI port on that
    machine), Linux/ALSA audible playback, and the Rack play thread's real-device underruns /
    `M` mute click (the laptop run sheet covers them in `docs/laptop-test.md` §8). The dry path
    is covered by the `issue_31_*` tests and the harness.

## Engine details and frontend behaviour

- **Preview worker.** `preview-worker.js` owns an `OffscreenCanvas` per target
  (`rack`/`project`/`stage`), receives `[u32 header_len][header][pixels]` (RGBA8 after the
  conversion in `preview.rs`) transferred from the channel, draws the newest frame once per
  `requestAnimationFrame` (dropping older queued frames), and posts `{type:'drawn', frame,
  drawMs, targets}` back for the draw-time readout. The main thread acks each frame on receipt
  (`preview_ack`, releasing it from the thread's in-flight window). The main thread only does
  DOM/overlay work and the debug-trace `render` call. A target that is not registered (hidden
  surface) skips its draw.
- **Request coalescing**: one paused render in flight; further edits set a pending flag and
  re-run once. `bindParamControl` keeps one `set_param` in flight per parameter: the newest
  value waits behind the in-flight one and intermediate values drop. Preview snapshots coalesce
  `preview_update` calls the same way; `rack_play_update` coalesces to one per task.
- **Backend-built Rack graph**: `refreshRackGraph()` asks `rack_graph` for the current request
  (memo key = `JSON.stringify(rackGraphRequest())` — source mode/text/file path/extension/
  height, every registry value, frame, samples, fs, bpm, mix); a reply for a superseded key is
  dropped; an error keeps the previous graph, latches `state.rackError`, shows the banner and
  leaves the old preview up. A loaded/applied custom graph sets `state.customGraph` and takes
  over (`refreshRackGraph()` is a no-op); `#btnRebuildRack` clears it. `makeRequest()` sends
  `seedParams: Boolean(state.customGraph)`.
- **Rack graph rules** (`owb_project::rack::rack_graph`): chain `source → reflect → fit → xform →
  warp → project → scan`, one port-0 edge per hop; node ids `source`/`reflect`/`fit`/`xform`/
  `warp`/`project`/`scan` (`xform` must stay the transform id: `xform.*` resolve to it by the
  engine's transform rule). `xform` is the 12-parameter transform stack, `warp` is `warp-` +
  `WARP_KINDS[warp.kind]` (`bend`/`twist`/`taper`/`spherize`; no `none` — `amount = 0` is the
  identity), `project` is the camera node, `scan` the sink. Every registry value is written by
  id through `owb_project::targets::write`; ids with no target in this graph (`look.*`,
  `motion.*`, `inst.*`, `morph.*`, `warp.axis` on `warp-spherize`, unknown ids) are ignored.
  With all defaults the graph is the 2D path. **Beat rule:** `n = scan.samples` when ≥ 1 else
  the request `samples`; `beats_per_frame = (n/fs)·(bpm/60)`; `beat = frame·beats_per_frame`.
  **Motion:** `motion.preset` expands via `preset_tracks` with `motion.amp`/`period_beats`/
  `phase`, evaluated at that beat; `off` expands to no tracks (bit-identical static graph);
  `custom` has no track set here. **No morph node**: `morph.*` ids are ignored. `mix` is carried
  on the request (not the graph) for the Rack render/play thread. Only the request's own shape
  can fail (empty/whitespace text or path, empty `node_kind`, non-finite `height`, non-finite
  or non-positive `fs`/`bpm`).
- **Simulator/render caches** (worker): plan cache keyed by exact graph JSON; `SimKey` =
  profile, look, full raster, stream rate (bit-for-bit), persistence (clamped) and sample
  budget — **not** `exposure`/`bloom`/`halo` (CRT composite params refreshed in place);
  sequential frames keep state; seeking advances skipped frames through `chain.process`/
  `beam.process_gated` byte-identically; a rebuild resets the tube in place (`ScopeSim::reset_for`,
  not a 9 MB re-allocation); every composite writes into one `Engine`-held `Vec`. `fastSeek`
  shortens replay to `ceil(ln 48 · τ · fps)` frames (12 at 60 fps), capped by the Settings
  **Replay tail** value (default 96, 0 = exact only), used only for live edits.
  The dual-resolution preview keeps the beam at the chosen full raster while compositing at
  `previewResolution` (≤ 256² on Rack; the Settings list allows up to 768² for the SEQ/plate
  preview); pausing re-composites the current full-res energy with `advance_ms ≈ 0`; raw RGB8
  preview blits into a canvas without image decode; oracle PNG stays on the JSON `render` path.
  Composite scratch is one `CrtScratch` per raster; PNG export is pinned to `frame` at the head
  of the worker queue; every job runs under `catch_unwind` so a panic becomes a banner and the
  worker survives; command replies wait with a 120 s timeout; same-frame re-renders reuse beam
  energy.
- **Project frames** (`owb_project::ProjectEngine::frame_at(beat)`) share `ScopeSim`/`CrtLook`/
  `CrtTables` with the Rack: the tube is the beat's incoming cue's `OscLook`, the profile is the
  project render profile (first cue's oscillation profile), both overridable per request.
  `reset: true` (pause, scrub, cue click) rebuilds and deposits one frame (the single-exposure
  `owb project render --out`); playback sends `reset: false` so phosphor carries. `project_save`
  validates with `owb_project`, writes `to_project_json`, re-opens the file and returns that
  document.
- **Adaptive UI work**: during playback the drawer's telemetry updates every 4 frames and the
  debug canvas every 2 frames (decimated, dots hidden); scope/OSD update every frame; paused
  frames draw the exact 1600-sample trace. `#sessionLog` rebuilds only while the drawer and
  `#devSecSession` are open; `#projectJson` pretty-prints only while the drawer and
  `#devSecGraphJson` are open. A paused `render` asks for `debug` only while the drawer and
  `#devSecDebug` are open.
- **Fast debug canvas**: 12 speed buckets as `Path2D`, a cached offscreen graticule, no
  per-segment `shadowBlur`, one aggregate halo pass paused-only, a `Float32Array` speed buffer.
- **Telemetry**: `transportMs` (send→receive from the header's `sentAtMs`), `handleMs` (JS work
  in the channel callback — header parse, ack, buffer hand-off; the readout that used to be
  labelled `ipcMs` / IPC), `applyMs`, `decodeMs`, `drawMs`, rolling `liveFps`, backend timings
  from the header/`RenderResponse`; shown in the drawer's Client strip as **XFER** / **HANDLE**
  and written by `profile_note` as JSONL when `OWB_GUI_PROFILE_LOG` is set (batched 20 lines or
  1 s).
- **Canvas HiDPI**: the debug canvas recomputes backing pixels from `devicePixelRatio` and CSS
  size on resize via `ResizeObserver`.
- **Shell overlays**: the Esc chain closes cc-learn → Render → Settings → `?` → trigger sheet →
  drawer → Stage → blur; `F` enters Stage; the drawer's Debug/Graph/Session/Show sections
  re-measure or refresh on open; the `1`/`2` surface switch asks before discarding unsaved SEQ
  edits.

## Profiling

### Plate preview and interaction budgets (Linux host, headless Chromium, 2026-12-27)

Measured at 1440×880 in headless Chromium against `app/web` with the **mock Tauri bridge** and
synthetic preview frames (`perf/RESULTS.md` §*GUI plate — live preview and interaction
budgets*; raw rows in `perf/results/gui/gui_profile.json`). Backend timings are mock-stamped;
transport, draw and DOM timings are the real front-end path. 256² preview / 512² sim, scope
look, 60 fps target, 4 s window; budgets are the plate's UI contracts (16.7 ms frame period at
60 fps, ≤ 20.8 ms p95, ≤ 40 ms fast-seek, ≤ 20 ms paused look edit, ≤ 10 % TaskDuration).

| Metric | Budget | Measured | OK |
|---|---|---|---:|
| Frame period p50 / p95 | 16.7 ms / ≤ 20.8 ms | **16.7 ms / 17.1 ms** (max 19.3 ms) | yes |
| Achieved fps | 60 fps | **59.90 sent, 60.15 drawn** | yes |
| Backend mean | ≤ 9 ms | 8.4 ms (mock backend) | mock |
| Channel transport mean / median / p95 | ≤ 5 ms at 256² RGBA (262 KB) | **0.088 / 0.088 / 0.2 ms** | yes |
| Draw mean / median / p95 | ≤ 2 ms | **0.097 / 0.10 / 0.2 ms** | yes |
| Bytes per frame | 262 144 (256² RGBA) | **262 144** | yes |
| Layouts / style recalcs | 0 / 0 per second | **0.0 / 0.0** | yes |
| TaskDuration | ≤ 10 % of a core at 60 fps | **3.44 %** (137.7 ms / 4.0 s) | yes |
| Paused exposure edit → frame | ≤ 20 ms | **15.1 ms** median (n=48, p95 19.9 ms; re-measured 2026-12-29) | yes |
| Paused rotate edit → frame | ≤ 40 ms (fast seek) | **28.0 ms** | yes |
| Signal-class drag (`fit.margin`, 24 drags, all `fastSeek:true`) | ≤ 40 ms | medians **19.1 / 18.9 / 20.6 ms**, max **35.3 ms** | yes |
| MIDI CC → visual | ≤ 2 frames (33 ms) | echo path verified in the harness (arc/value follow, `MOD · SEEK` clears 300 ms after the last echo); no numeric latency — no MIDI input port in the headless environment | n/a |
| MIDI CC → audible | ≤ 1 audio block + 5 ms ramp | dry-run play thread only; hardware MIDI + audio check pending | n/a |

**Reading.** The paused look edit was over budget at 47.5 ms (`writeParam` coalesced `look.*`
for 30 ms before the exact frame, then the mock's 8 ms backend plus paint); the 2026-12-29
re-measure puts it at a **15.1 ms median** (n=48, p95 19.9 ms) after the commit-path fix — the
window now applies only while the knob is dragged and a commit flushes the queued write
(`perf/RESULTS.md` §*GUI plate — paused look edit after the commit-path fix*). Signal-class
edits take the fast-seek path and stay inside 40 ms (28 ms here; 14.0–22.0 ms per drag in the
24-sample run). The real backend, cpal output, MIDI input and a 512²-preview cadence are
hardware checks on the laptop run; the per-frame budgets above are the front-end measurements
the UI controls. The table predates #50: its transport row came from the telemetry `sendMs`,
which timed JS handling after the channel callback entered — the same quantity the client strip
used to label IPC, not transport. Since #50 that value is labelled **HANDLE** (`handleMs`), and
the transport row is **XFER** (`transportMs`, from the header's `sentAtMs` stamp, which the mock
bridge does not send — a fresh profile run on the built app is needed for a real transport
number). The whole table was measured against the mock bridge, so it does not exercise the
thread's ack window (now up to `PLAY_WINDOW` = 3 frames in flight while playing).

### Earlier profiling (2026-12-25, pre-plate desktop, for the record)

The pre-plate build was measured with `OWB_GUI_PROFILE_LOG` JSONL and `magick`/`tesseract`
screenshots on the 4-thread i7-3520M / 11.4 GiB Linux host: paused 512² backend went 130.8 →
54–75 ms (CRT row-band parallel composite), paused 512² invoke round-trip 162 → 94–110 ms,
playback 10.0 fps at 256² preview (40 frames in 4 s; backend median 26 ms, IPC 44 ms, apply
6 ms), pause-after-playback `advance_ms` 0. The XWayland desktop re-run held ≈9.8 fps (41 frames
in 4.2 s) with backend median 42.3 ms, IPC 54 ms, apply 7 ms. Those numbers describe the
old shell and its 10 fps target; the plate's preview worker and the numbers above supersede them
for the current UI.

## Verified behaviour and acceptance

### What has been run

- **CI / workspace.** CI on `main` at `65716fa` (run 52592464145, 2026-12-29) is green: the
  `test` job's suites total **1,548 passed, 0 failed** (30 test binaries, including the
  `owb-project` mix/CC/scene/tap tests, `project_transport` and the CLI `project_render`
  showcase tests), `owb selftest` **ALL PASS (9/9)**, and the `app-linux` and `windows` jobs
  ran the GUI crate's own **148** `#[test]` functions in `app/src-tauri/src/*.rs` (the
  `windows` job's suites total 1,505 passed). Those jobs' `test result:` lines are the
  authority for the GUI suite.
- **Static checks** (this tree): `node --check app/web/app.js`, `plate.js`, `preview-worker.js`
  exit 0; selector audit over `index.html` + `app.js`: **354 `id=` attributes, 0 duplicate, 0
  missing** (all 299 `$('#…')` selectors resolve; `param-*`/`wbParam-*` rows are built from
  the registry at runtime); `styles.css` absent and unreferenced in code; the old demo directory
  name appears nowhere in code or docs.
- **Headless Chromium harness (mock bridge, 1440×880).** Six captures in `docs/images/`
  (`rack`, `sequencer`, `stage`, `render`, `settings`, `drawer`); boot probe `topbar:false`,
  `statusbar:false`, five stylesheets, body/scroll == viewport, `bodyBg rgb(27, 30, 29)`;
  boot `77 [data-param]` nodes; SEQ open `READY · 3 CUES · 68.0 BEATS · LOOP ON` with `.has-frame`; Stage canvas 512²;
  Render sheet source Rack loop, card 620×727; Settings card 580×844 with MIDI IN section and
  version; drawer 12 sections; zero console errors.
- **Interaction smoke (same harness).** Render job completes with a mock AV job
  (`{frames:120,res:1024,fps:60,look:'scope',profile:'ideal-dc',wav:'/tmp/owb-render-test.wav',video:'/tmp/owb-render-test.mp4'}`, `DONE`, summary `24 frames · clip 0.40 s · 60 fps ·
  1024² · ideal-dc`); `?` opens and Esc closes; Settings writes `set_param`, lists one MIDI port;
  Stage enters from SEQ with `set_fullscreen {fullscreen:true}` (mock `__fsCalls=[true]`), HUD
  fades with `H`, exits to `rackVisible:true`; SEQ trigger sheet opens; SEQ save calls
  `project_save` once and flashes `saved /fake/showcase.owb — bpm 120, 3 cues, 8 trigger rows`;
  `errors: []`.
- **GUI defect pass (2026-12-28).** The two laptop reports at `c936338` (48 + 1 findings,
  B01–B49) were fixed in five commits merged to `main` (`ad1a212`): CI gate green (1,482
  workspace tests, 191 link-feature tests, 126 GUI crate tests), `node --check` clean, the
  headless-Chromium plate probe 13/13 and the CSS harness at 1120×800 / 1240×872 / 1440×900
  green. Items that need real WebKitGTK/WebView2 rendering or hardware are the re-check list
  in `docs/laptop-test.md` §11 (B03, B05, B11, B49, B17 real loopMIDI, B26).
- **`perf/gui_profile.py`** — `--self-test` exits 0 (`self-test: ok`); `--step-ids` lists the
  plate control ids; the step list covers Rack boot, source LCD editing, shape/3D rows, motion,
  mixer, play, settings, render, CC learn, SEQ cue field, stage.
- **Unit/behaviour evidence from the crate suites** (run at the gate, not in the headless
  harness): `rack_graph` defaults/rules, 12-param transform, motion preset tracks, reflect
  upright, `.osc` round-trip (no `mix` key writes none back), mix/law math, CC validation
  (reserved CC 20–23, signal-class only), `MidiLearnStatus`, preview encoding/header/cc echo,
  Rack play ramps/mute, project cue-edit ops, trigger pass-through, live dry/MIDI-clock/OSC
  paths, render job/cancel/outputs, and the settings normalize/atomic write tests.
- **Hardware pass on Windows** (2026-12-26): see *Live playback* above and
  [`docs/windows.md`](windows.md) §11 (WASAPI output, OSC verbs, dry transport). The Laptop run
  sheet lists the remaining hardware checks (Rack audible play, `M` mute click, real MIDI CC
  learn, ffmpeg WAV/MP4 at 512²–4096²/30–120 fps, fullscreen, 125 % scaling).

### Acceptance checklist

The binding feature-parity checklist from the redesign sign-off is tracked in the project's
parity table (63 rows: Rack controls, Render/Export, SEQ, Stage, frozen commands). At this tree
**63/63 rows are present**: every earlier control, the five profiles, Settings, the `D` drawer,
Export PNG, open/save, live, triggers and the keyboard map are in the new plate. Render and
Settings are restyled, not reduced (all eight Render sections / 36 ids and all five Settings
sections / 36 ids are present). The row that needs a laptop (B11: real ffmpeg WAV+MP4) is
exercised in the harness mock flow; the real-ffmpeg run is a laptop-test checklist item and not a
missing UI path — the WAV and MP4 paths it stands for are the same `owb-cli` render the GUI
drives. Old view code (top bar, status bar, `styles.css`, `#btnProjectView`,
`#devToggle`, `#footVersion`, `#footMsg`, `#btnSettings` header gear, `budget-marker`) was
deleted only after every row had a new anchor.

## Known limits / next steps

- **Rack is one oscillation.** There is no `morph` node in the Rack graph (`morph.*` ids are
  ignored; morph is a SEQ cue transition). A future node canvas could expose arbitrary DAG
  wiring; custom graphs are edited as JSON in the drawer's Graph JSON section today.
- **Stream capture is host-dependent.** `STREAM` is offered when `audio_inputs` lists a
  device (ALSA/PipeWire capture, Windows WASAPI capture endpoints and output endpoints as
  loopback, macOS input and loopback); a host with no capture device keeps `OFF │ FILE` and
  an `.osc` with `mix.source:"stream"` falls back to off there. The capture is monitor-grade
  (~40 ms ring, not sample-locked to a DAW — dropouts are counted in `#rackMixStreamStat`);
  real-device operation is the laptop checklist (HW16–HW17). Offline renders still refuse
  `stream` (`rack render: a stream cannot be rendered — choose a file or turn channel B off`).
- **Audio-tap modulators have no Rack control.** `Oscillation.tap_modulators` is authored in the
  `.osc` / `.owb` (the Rack adopts the list from the document and carries it on
  `RackRequest.tapModulators`), and it only does anything while channel B carries signal: the
  `file` bed slice or a `stream` capture read. Without channel B the play thread's tap is idle
  and the frame is the plain graph. The latch is one tap frame per video frame, so a modulator
  moves at `fs / n` Hz (60 Hz at the defaults), not per sample; the GUI live run taps the
  `--music` bed only (see *Live playback*).
- **MIDI CC limits.** Bindings are signal-class ids only; screen/verb ids are refused, CC 20–23
  are reserved for the mixer, and the mapping is `0..=127 → [min,max]`. A loaded `.osc`/custom
  graph follows a CC on the audible play thread and the knob echo, but the preview frame does
  not rebuild the custom graph; a custom graph is preview-only (audible Play and the Rack render
  refuse it with an explicit message). Real-hardware MIDI-in latency and the `CC → audible`
  budget are not measured in the headless environment.
- **Paused look-edit latency** is inside the 20 ms UI budget after the commit-path fix (15.1 ms
  median, p95 19.9 ms, headless mock; a sample can still touch 20 ms when the mock's
  frame-emission timer aligns with a frame boundary). Fast-seek signal edits stay comfortably
  inside 40 ms.
- **Live output latency** is ring fill + device buffer + one frame of quantization, not the ring
  capacity. The play thread sizes its ring from the frame (`rack_ring_ms`: 4 frames, 66.7 ms at
  60 fps / 96 kHz) and paces the producer on the ring **fill** — 2 frames, or one device callback
  block when that is larger — so a control change is adopted within the fill, not a ring's worth
  ahead of the DAC (the old wall-clock `LEAD_S` 100 ms lead is gone, #35). The end-to-end estimate
  is `rack_play_status.latencyMs` = ring fill + the device lead from `OutputCallbackInfo`
  (`playback − callback`; `0` when the backend reports no timestamp), shown in the audio line as
  `· <ms> ms`; `bufferedMs` stays the ring fill alone. The device term is real-hardware only (no
  output device in the headless environment — laptop row HW18 reads it). The library's 682.7 ms
  default ring stays for the ring-paced callers (`owb play`, `owb project play`, the SEQ live
  transport, which keep the wall-clock lead). Underruns are split by cause since #49 —
  `underrunsStartup` (callbacks before the producer's first write), `underrunsDrain` (after
  `CpalSink::begin_drain`, which `owb play` / `owb project play` call before their drain wait) and
  `underrunsXrun` (a primed producer that fell behind), with `underruns` their sum; the same
  fields and `latencyMs` ride `LiveStatus`, and both statuses carry `realtimeDenied` — cpal's
  `realtime` feature promotes the audio thread on Windows (MMCSS/`avrt`) and the sink's first
  Linux callback asks for `SCHED_FIFO` 10 itself (needs `CAP_SYS_NICE` or an `RLIMIT_RTPRIO`
  allowance; cpal's `realtime-dbus`/RTKit path is not used because it pulls the C `libdbus`
  build dependency). A refusal is recorded there instead of failing the stream, and `false`
  does not prove the thread is real-time (CoreAudio's HAL thread is managed by the OS and
  reports nothing; the laptop row reads the number). The output **rate** is settled before the
  frame is built (#39):
  `rack_play_start` asks the device (`CpalSink::negotiate_rate`) and a device that only runs
  48 kHz retargets the 96 kHz / 1600-sample request to 48 kHz / 800 (`N = fs_device / fps`, the
  same 60 fps) before the runner compiles, so the sink opens at that exact rate and no
  producer-side converter sits behind the scan; `rack_play_status.fs` / `n` / `fps` report the
  device-rate stream, `requestedFs` the request and `rateFallback` the difference. On Windows the
  sink is WASAPI shared-mode only (#41).
- **Preview transport window**: while playing the preview thread allows up to `PLAY_WINDOW` = 3
  frames in flight so the ack round trip is off the `1/(render + transport + ack)` critical path
  (#50); an ack lost for 750 ms drops only that frame instead of wedging the preview. Paused
  exact frames wait for the window to drain and are still sent one at a time. The worker still
  draws latest-wins, so a slow consumer shows a frame up to 2 periods behind; the profiling table
  above was measured against the mock bridge and does not exercise that path.
- **Render hardware.** MP4 output needs `ffmpeg` on `PATH`; without it the sheet says so and
  offers audio only (same requirement as `owb project render --video`). The mock harness proves
  the job flow; the real ffmpeg WAV+MP4 at 1024²/2048²/4096² and 30/60/120 fps is the laptop
  checklist (HW6–HW9 in `docs/laptop-test.md`).
- **Live playback** is verified on Windows for WASAPI output and the OSC verbs (2026-12-26);
  still unobserved on hardware: a DAW MIDI clock 120 → 130 bpm (the test laptop has no MIDI
  port: `live_ports` is empty and `CLOCK = MIDI` refuses with the message naming the missing
  port), Linux/ALSA audible playback, and the Rack play thread's real-device underruns/mute
  click. The dry path is covered by the `issue_31_*` tests and the harness.
- **Live configuration is deliberately modest**: the OSC listener is loopback-only (127.0.0.1),
  a run's clock/bpm/device/quantise are fixed at Go live (the preview BPM edits the document, it
  does not re-tempo a running session), and `oscPort` 0 means off. `live_stop` keeps the last
  snapshot. Control recording and jack-bay scene firing exist since issue #24 (above), with the
  limits the take section names: `param` moves only, scene switches are not part of the take, and
  a scene launched in a run replaces the timeline frame with the scene's own engine until
  another scene or a fresh run (the `owb show` rule).
- **Laptop re-check pending.** The defect-pass fixes that only show on real WebKitGTK /
  WebView2 rendering or hardware — B03 (readouts while playing), B05/B11 (SEQ after-list and
  LCD overlap), B49 (status strip message), B17 (loopMIDI learn cancel), B26 (audible tempo
  change before SAVE) — are verified in the headless Chromium harness and unit tests, not yet
  on the laptop (§11 of `docs/laptop-test.md`).
- **SEQ editing** covers cue add/remove/reorder/kind/ease/length, scene signal overrides, scene
  Look, preview-only Look overrides, trigger map with pass-through rows, bpm/loop and live
  config, plus `+ OSC` (the Rack's instrument as a new oscillation) and `IMPORT .osc` (an
  `.osc` file into the open project), each with a cue that plays it. Opening an embedded
  oscillation from a cue module in the Rack editor is not wired; the cue oscillation's
  graph/tube/motion facts are read-only in the drawer.
- **SEQ/Stage preview look** is the photoreal CRT composite; the grayscale oracle raster stays
  an editor-only look (no `look` switch on the project preview).
- **SEQ deck thumbnails** (issue #22) are rendered on demand for the visible nine-cue page at the
  Settings preview raster, one request at a time on the render worker, and deferred while the SEQ
  transport plays, a live run owns the transport or a cue edit is in flight — a freshly edited
  page shows the dark glass tile until the worker is free. A reply that was already in flight when
  playback started is cached but left dark and painted from the cache once the transport stops
  (issue #72). Each thumbnail is the cue's first
  settled frame (`startBeat + transitionBeats`, single exposure), so a `blend` / `morph` tile
  shows the cue itself, not its literal first frame (the outgoing cue at amount 0). A cue whose
  transition spans its whole length has no settled beat and shows its last frame. The cache is
  in-memory, keyed on a fingerprint of the frame's inputs, and does not survive an app restart.
- **Stage** has the optional NDI output (issue #28): the base build is the window surface only;
  a build with `--features ndi` can route the Stage frame to an NDI 6 sender (Settings
  **OUTPUT**), while the Stage view is up and the NDI runtime is installed (the feature build
  needs Rust 1.88). Spout and recording remain out of scope. There is no plugin (the CLAP
  crates are retired, #18); `owb scope` is the standalone preview.
- **Settings sheet height.** The sheet's content is taller than an 880 px window (measured
  1057 px with the OUTPUT section, 943 px without) and scrolls inside its card
  (`overflow-y: auto`); it is not a fit-without-scroll layout at 1440×880.
- **Unsigned binaries.** Installers are published since v0.3.0-beta.1 (NSIS setup `.exe`, `.deb`,
  `.AppImage`; no MSI, no macOS artifacts) and the binaries are unsigned — Windows SmartScreen
  needs *More info → Run anyway*. CI builds the Windows GUI exe on manual dispatch and both exes
  on tags (`release.yml`), not on every push.
- Native file dialogs and Wayland GPU compositing were not exercised in this headless session;
  they use the standard Tauri dialog plugin and WebKitGTK stack. The GUI cannot run in a
  headless Linux build environment without GTK/WebKit, so graphical verification relies on the
  headless Chromium harness, the laptop run sheet (`docs/laptop-test.md`) and the screenshots in
  `docs/images/`.
