# Desktop GUI (`app/`)

The Tauri v2 GUI wraps the deterministic headless core in an instrument-style workbench. It is a
static web frontend (HTML + CSS + vanilla JS, no npm build) inside a Rust shell that owns the
compiled graph plan and simulator state.

## Design

The UI has three surfaces over one shell: **Rack** (instrument / author), **SEQ** (the `.owb`
sequencer deck) and **Stage** (full-bleed performance). The shell carries the `?` keyboard
overlay and the `D` developer drawer; the Stage layer covers the surface underneath it.

### Standalone preview — `owb scope` (D9)

The instrument's in-plugin editor window is deferred (D9: the scope window comes standalone
first). The host-free editor preview core lives in `crates/owb-instrument/src/preview.rs`
(`PreviewSettings`, `ScopePreview`) and persists its raster edge and preview fps in
`StateOptions.preview`; it is documented in [`docs/instrument.md`](instrument.md) §Crate layout
and §Standalone preview. The preview surface available today is the CLI: `owb scope <file.owb>`
steps the show runtime on the internal clock at `--fps` and serves the frames over HTTP MJPEG
(`/`, `/stream.mjpg`, `/frame.jpg`) for `--res`, `--port`, `--bind`, `--look` and `--seconds` —
the same browser-window pattern `owb view` uses. The GUI's own output surface is Surface C
below.

### Screenshots

`docs/images/` holds the six-file UI set below, the design mockups and the Windows captures:

| File | Surface | Viewport |
|---|---|---|
| `owb-gui.png` | Rack (default project, scope + SIGNAL/SCREEN rail) | 1440×880 |
| `owb-gui-rack-1120.png` | Rack | 1120×720 |
| `owb-gui-show.png` | Show (showcase.owb cue list, preview, SCENE panel) | 1440×880 |
| `owb-gui-stage.png` | Stage (full-bleed canvas + HUD) | 1440×880 |
| `owb-gui-drawer.png` | Rack with the `D` developer drawer open | 1440×880 |
| `owb-gui-show-1120.png` | Show (optional; covers the 3-column breakpoint) | 1120×720 |

The design proposal mockups are in `images/mockup-rack.png`, `images/mockup-show.png`,
`images/mockup-stage.png` and `images/mockup-sheet.png`; the Windows captures are
`images/owb-gui-windows.png` and `images/owb-gui-live-windows.png`.

### App shell

- **Top bar** (`header.topbar`, 40 px): CSS ring mark + `OWB` wordmark (`brand-mark`/`brand-word`),
  the `Rack │ Show` mode switch (`#btnProjectView`, `role="switch"`, `aria-checked`, two
  `.mode-opt` labels `data-mode="rack"` / `data-mode="show"`), one context label
  (`#contextLabel` — source name such as `text — "OWB"` on Rack, the open `.owb` name on Show,
  with the path/cue summary in `title`; unsaved Show edits append ` •` and set
  `title="unsaved changes"`), `Open` (`#btnOpen`), `Save` (`#btnSave`), the primary
  `Export PNG` button (`#btnExport`, ghost; wired directly to `exportPng()` /
  `save_rendered_png` — on Show/Stage it exports the project frame being shown, on Rack the
  Rack frame; `E` does the same), the primary **Render…** button (`#btnRender`, accent;
  `aria-haspopup="dialog"`, `aria-controls="renderDialog"`; `R` does the same), the status
  pill (`#statusPill` + `#statusText`) and the `⚙` Settings button (`#btnSettings`,
  `aria-haspopup="dialog"`, `aria-controls="settingsDialog"`). `Open` asks for graph JSON
  (`.json`/`.owbproj`); a picked `.owb` routes to the Show loader and switches to Show.
  `Save` saves the `.owb` on Show and graph JSON on Rack (each refuses the other's
  extension). `Export PNG` is the still preview frame; the Render… dialog is the
  full-definition WAV / MP4 path (below).
- **Render dialog** (`#renderDialog`, `role="dialog"`, `aria-modal`, labelled by
  `#renderTitle`, `hidden` until opened by `#btnRender` or `R`; `#renderCloseX`,
  `#renderClose`, Esc and the backdrop close it and are disabled while a render runs):
  - **SOURCE** (`#renderSourceTabs`): `Show timeline (.owb)` (disabled when no saved `.owb`
    is open; note `#renderSourceNote` says whether it is unsaved or absent) or `Rack loop`;
    the default is the surface the dialog opened from.
  - **OUTPUT** (`#renderOutTabs`): `Audio + video (WAV + MP4)` or `Audio only (WAV)`;
    `render_capabilities` is asked on open, and `AV` is disabled with the note
    `#renderOutNote` (`ffmpeg not found on PATH`) when `ffmpeg` is absent.
  - **RASTER** (`#renderRes`): 512² / 1024² (default) / 2048² / 4096². **FRAME RATE**
    (`#renderFps`): 30 / 60 (default) / 120 fps — the stream rate the backend uses is
    `fps × samples per frame`.
  - **Show-only MUSIC BED** (`#renderShowBlock`): `#renderMusic` (read-only) +
    `#renderMusicPick` (`pick_file {kind:'music'}`) + `#renderMusicClear`; the Show's gain
    fields feed `mixShape`/`mixMusic`.
  - **Rack-only LOOP** (`#renderRackBlock`): `#renderLoops` (1–8 repeats) × the registry
    `motion.loop` frames, readout `#renderLoopRead` (`120 frames × 2 loops = 240 frames ·
    4.00 s at 60 fps`), `#renderMotionNote` when `motion.preset = off`.
  - **DESTINATION**: `#renderDest` + `#renderDestPick` (`pick_save_path`, `owb-render.wav`);
    `#renderOutFiles` lists the derived files (`<stem>.wav`, and `<stem>.mp4` for audio +
    video). `Render` (`#renderGo`) is enabled only with a destination.
  - **PROGRESS**: `#renderBarTrack` / `#renderBarFill` (indeterminate until the job reports a
    total), `#renderStage` (`Audio · 12 / 240 frames`, `Video · …`), `#renderElapsed`,
    `#renderEta`, the state tag `#renderStateTag` (`IDLE`/`RUNNING`/`DONE`/`CANCELLED`/
    `FAILED`), `#renderResult` and `#renderOutputs` (written paths only when they differ
    from the planned list). The dialog polls `render_status` every 120 ms
    (`setTimeout`), ignores replies for another job id, and `#renderCancel` calls
    `render_cancel`; the form re-enables on `done` / `failed` / `cancelled`.
- **Status bar** (`footer.statusbar`, 26 px): dot + message (`#footDot`, `#footMsg`), one context
  value (`#ctxValue` — `512² · ideal-dc` on Rack, `beat 5.25 · cue 2` on Show), the `▸ Developer`
  toggle (`#devToggle`, `aria-controls="devDrawer"`) and the version (`#footVersion`, filled from
  `boot()` as `OWB GUI v…`). Keyboard hints live in `?`, not here.
- **`?` keyboard overlay** (`#helpOverlay`, `role="dialog"`, `aria-modal`, labelled by
  `#helpTitle`, closed by `#helpClose`, Esc or a click on the backdrop): the key table has
  `Key | Rack | Show | Stage` columns and the footer reads `owb-core · deterministic`. While it
  is open the surface keys are swallowed; only `?` and `Esc` act.
- **`D` developer drawer** (`#devDrawer`, fixed right overlay 392 px, hidden by default, closed by
  `#devClose`, `D` or Esc): eleven collapsible `<details class="disclosure dev-sec">` sections,
  in order — `Timings` (`#devSecTimings`: `#mTotalMs`, `#mEvalMs`, `#mCrtMs`, `#mAdvanceMs`),
  `Budget` (`#devSecBudget`: `#mBudgetPct`, `#budgetFill`), `Client` (`#devSecClient`: `#mIpcMs`,
  `#mApplyMs`, `#mDecodeMs`, `#mLiveFps`), `Metrics` (`#devSecMetrics`: `#mSamples`, `#mScopeFps`,
  `#mSeam`, `#mNodes`, `#mPeak`, `#mLit`), `Pipeline` (`#devSecPipeline`: `#pipelineCount`,
  `#pipeline`), `Profile` (`#devSecProfile`: `#profileTag`, `#profileName`, `#profileDesc`,
  `#profileFs`, `#profileCoupling`, `#profileTau`), `Session log` (`#devSecSession`:
  `#sessionLog`), `Reading guide` (`#devSecGuide`), `Debug trace` (`#devSecDebug`, **open**:
  `#viewTabs`, `#paneDebug`, `#debugSamples`, `#debugCanvas`, `#debugEmpty`, `#debugTooltip`,
  `#legendSeam`), `Graph JSON` (`#devSecGraphJson`: `#projectNameSide`, `#btnCopyJson`,
  `#projectJson`, `#btnApplyJson`, `#btnRebuildRack`, `#projectModeTag`, `#factNodes`,
  `#factSink`, `#factPath`, `#wbCueGraph`) and
  `Show` (`#devSecShow`, **open**: `#wbCueTag`, `#wbCueOsc`, `#wbCueProfile`, `#wbCueMotion`,
  `#wbCueLook`, `#wbCueBeats`, `#wbCueTrans`, `#wbCueNodes`, `#wbTrigFireTag`, `#wbDevFire`,
  `#lookTag`, `#factComposite` and the tube facts). Sections are closed by default except the two
  that were already open before the drawer was sectioned; opening `#devSecDebug` re-measures and
  redraws the debug canvas, opening `#devSecGraphJson` refreshes the JSON textarea and opening
  `#devSecSession` redraws the log.
- **`⚙` Settings dialog** (`#settingsDialog`, `role="dialog"`, `aria-modal`, labelled by
  `#settingsTitle`, `hidden` until opened by `#btnSettings`): `#settingsCloseX`, Esc and a
  click on the backdrop close it, and while it is open the surface keys are swallowed. Local
  actions are `Save` (`#settingsSave`), `Reset to defaults`
  (`#settingsReset`) with the result line `#settingsStatus`. The
  **AUDIO** section is `#settingsAudioDevice` (filled from `live_devices`, first option
  `System default`, `#settingsAudioRefresh` re-lists, `#settingsAudioNote` reports the device
  count / a missing saved device / the failure); **PLAYBACK** is `#settingsPreviewRes`
  (the registry `render.raster` list: 256² / 384² / 448² / 512² / 640² / 768²) and
  `#settingsPreviewFps` (range 1–60 from the `render.preview_fps` spec,
  `#settingsPreviewFpsValue`). These are the only controls for those two registry params
  (the Settings dialog's **SCREEN** section, `#settingsScreenHeading`, is the other half of
  the dialog: `#rackScreenGroups` — Look rows over `look.exposure`/`bloom`/`halo`/
  `persistence` — `#rackAdvancedScreen` (`scan.blanking`) and the screen block `#lookTabs`
  / `#selProfile` / `#btnTubeReset`, the views over `look.kind` and `profile.kind`; a
  screen-class row is written through `set_param` and refreshed by `syncStaticControl()`
  like any Rack row, it simply is not in the Rack column because it is preview only).
  `Save` writes the dialog's raster/fps to the registry, then posts `save_settings`
  (`audioOutputDevice`, `previewRes`, `previewFps`); `Reset to defaults` sets
  `render.raster` 512 and `render.preview_fps` 10 and writes
  `{ audioOutputDevice: null, previewRes: 512, previewFps: 10 }`. `audioOutputDevice: null` is
  the system default, and the workbench live strip's `#wbDevice` falls back to the saved device
  when left on `default output`. Settings persist in `<app config dir>/settings.json` and load at
  `boot()` via `get_settings`; a persisted raster the registry does not expose (an old `1024`)
  loads as the nearest allowed raster (768) and fps clamps to the spec range.
- **States**
  - Boot: the pill reads `BOOTING`; a boot failure sets `OFFLINE` and shows the error banner.
    The Rack shows the pre-filled `OWB` text and the scope's `NO SIGNAL` empty screen
    (`.screen-empty`); the first rendered frame hides it via `#scopeScreen.has-frame`.
  - Loading / compiling: the Rack pill reads `RENDERING…` while a paused render is in flight.
  - Running: the Rack transport shows the pause glyph and the pill reads `RENDERING`; the Show
    preview runs on its frontend beat clock via `#wbPlay`.
  - Live: the pill reads `LIVE`; Show's `#wbLiveState` reads
    `● LIVE (<clock>, quantise <mode>) · cue <n> · beat <b>`; `Go live` is disabled and `Stop`
    enabled (`liveControlsDisabled()` also disables the Show transport and the Advanced fields).
  - Error: one shared `#errorBanner` (`role="alert"`, fixed above the status bar so it is
    visible over Rack, Show and Stage) with `#errorMsg` and `#errorClose`; the pill reads
    `ERROR` and the status bar carries the message. Rack render/param failures, Show/live/
    trigger failures (`wbShowError`) and a `rack_graph` error all surface there.
  - Show empty: `#wbEmpty` (`NO PROJECT`) and the first-run `#wbHint` show until a `.owb` is
    opened (`updateWorkbench()` hides the hint).

### Surface A — Rack (instrument / author)

- **Left rail** (`aside.rack`, registry-driven): two master blocks over `div.rack-hairline`.
  **SIGNAL** (`#masterSignalName`, note `changes the audio`, `Reset` button `#rackReset`) holds
  the static Source group
  (`#sourceTabs` segmented `Text │ File` with `data-src="text|file"`, `#textSource` with
  `#srcText` maxlength 80, `#heightRow` holding `#pHeight`/`#vHeight` — its
  `min`/`max`/`step` come from the `source.height` spec (0.01..64) at registry init; the
  row is hidden while a `fit` node is in the graph (the Fit node normalises `source.height`
  away) and shows only for a custom graph without Fit; `#fileSource` with `#fileDrop`,
  `#fileKindBadge`, `#filePath`, `#btnPickSource`) and
  `#rackSignalGroups`, which
  `buildRackControls()` fills with the registry groups in `RACK_LAYOUT` order:
  - **Shape**: `fit.margin` (`#pMargin`), `xform.rz` (`#pRot`), `xform.sx` (`#pScale`),
    `xform.sy` (`#pScaleY`), `xform.tx` (`#pTx`), `xform.ty` (`#pTy`), plus the closed
    `▸ 3D transform` disclosure (`#rack3d`, summary hint `Rx · Ry · Tz · Sz · shear · camera`)
    holding every id in `RACK_3D_IDS`:
    `xform.rx`, `xform.ry`, `xform.tz`, `xform.sz`, `xform.sh_xy/xz/yz`, `warp.kind/amount/axis`,
    `cam.mode/yaw/pitch/dist/fov/ortho_h` — enabled registry rows (generated ids `param-*`), all
    consumed by the backend-built Rack graph.
  - **Motion**: `motion.preset` (`#motionPreset`) and `motion.amp` (`#pAnimAmt`) — the preset
    bundle expands into tracks evaluated at the frame's beat by the backend graph.
    `motion.amp`, `motion.period_beats` and `motion.phase` render disabled (`syncMotionRows()`)
    while the selected preset is `off` (the registry default — nothing drives them).
  - **Scan**: `scan.samples` (`#pSamples`), `scan.order` (`#pOrder`).
  (There is no Morph group: the Rack graph has no morph node — morph is a Show cue
  transition, not an instrument operator.)
  The screen class is **not in the Rack column**: it is preview only, never in the audio, so
  it lives in the `⚙` Settings dialog's **SCREEN** section (`#settingsScreenHeading`):
  `#rackScreenGroups` (**Look**: `look.exposure` `#pExposure`, `look.bloom` `#pBloom`,
  `look.halo` `#pHalo`, `look.persistence` `#pPersist`), `#rackAdvancedScreen`
  (`scan.blanking` → `#pBlank`), and the screen block `#lookTabs` (Scope │ Oracle),
  `#selProfile` and `#btnTubeReset` (`Reset Look defaults`). These are views over the
  registry params `look.kind` and `profile.kind` (`syncStaticControl()`); `#btnTubeReset`
  writes each look param back to its spec default through `set_param`. The Rack's closed
  `▸ Advanced` disclosure (`#rackAdvanced`, summary hint `motion · scan · blanking`) now
  holds only the signal class: `#rackAdvancedSignal` (`motion.period_beats` →
  `param-motion-period_beats`, `motion.phase` → `param-motion-phase`, `motion.loop` →
  `#pLoop`, `scan.blank_samples` → `#pBlankN`, `scan.budget` → `#pAlloc` — all wired,
  `motion.*` through the graph's motion tracks). Preview raster and preview fps have no
  Rack control — they live only in the `⚙` Settings dialog (`#settingsPreviewRes`,
  `#settingsPreviewFps`); the legacy Warp block and the disabled Animation select were removed
  (the registry `warp.kind` / `warp.amount` / `warp.axis` rows in `▸ 3D transform` are the
  same parameters).
- **Rack Reset** (`#rackReset`): calls `reset_params` (every registry id back to its spec
  default, the live transform to identity, the cached plan dropped), re-seeds `state.paramValues`,
  the control rows (`applyParamValues`), the static screen controls (`syncStaticControl()`)
  and the tube/loop mirrors (`seedRenderState`), marks the
  Rack dirty and logs `rack reset to defaults`; disabled while a render or a reset is in flight.
- **Centre**: one scope pane (`.pane.pane-scope` inside `#viewport.mode-scope`) — the bezel,
  `#scopeScreen`, the `#scopeImg` PNG path, the `#scopeCanvas` raw-RGB path, and the OSD spans
  `#osdChannel`, `#osdRes`, `#osdFrame`, `#osdProfile`, `#osdLook`. One status line
  `#scopeStatus` under the bezel reads `512² · ideal-dc · frame 000 / 119 · 60.00 Hz scope`
  (`updateScopeStatus()`). The shared `#errorBanner` is fixed above the status bar (see
  *States*), not inside the pane.
- **Transport** (44 px): `#btnPlay` with `#iconPlay`/`#iconPause`, the frame scrubber
  `#timeline`, and `#frameReadout` (`FRAME NNN / M`) + `#timeReadout` (`0.000 s`). Step/reset
  are keyboard-only (`← → Home`).
- **Developer drawer**: nothing from the drawer is on screen unless `D` is pressed; the drawer's
  sections are listed under *App shell* above.

### Surface B — SEQ (`.owb` sequencer deck)

The `.owb` surface is the **SEQDECK** on the plate primitives: a full-window plate
(`#seqSurface.pl-root.sd-surface`, shown by `.app.project-view`) with the same nameplate,
CRT, panel and status-strip vocabulary as the Rack. Styles for the composition live in
`show.css`; `styles.css` keeps the Stage and dialog styles.

- **Nameplate** (`.pl-head`): the rocker `RACK │ SEQ` (`#seqRocker`), `OPEN` / `SAVE` /
  `RENDER` keycaps (the `project_open` / `project_save` / Render dialog paths), `STAGE`
  (`#wbStage`) and the LCD `#seqLcd` — last-touched control on the left, `BEAT n / total`
  and `CUE i / n · name · bpm` in the idle state (keyboard-armed knobs type into it).
  The status strip `#seqStatus` carries the READY/ERROR line, a read-only `MIX` chip for
  the selected cue's resolved oscillation (mix is edited on the Rack only), the
  `SIGNAL · IN THE AUDIO` / `SCREEN · PREVIEW ONLY` legend and the file/`bpm`/`smp` line.
- **CRT** (`#seqCrtSlot`): the 264 px bezel `#wbScreen` with the preview canvas `#wbCanvas`
  (same preview channel, `surface: "project"`), the `#wbEmpty` (`NO PROJECT`) empty state,
  two chin lines `#wbOsdCue` / `#wbOsdBeat` and `#wbOsdRes` / `#wbOsdProfile` /
  `#seqScopeHz`, and the tube-foot frame strip `#wbBeatLine` + `#wbOsdMs`.
- **Cue edit field** (`#seqCuePanel`): title `#seqCueTitle`, `+ CUE` (`#seqCueAdd`),
  reorder (`#seqCueMovePrev` / `#seqCueMoveNext`), delete (`#seqCueDel`), and the
  first-run hint `#wbHint` while no `.owb` is open. Per-cue controls: `KIND` switch
  (`#seqCueKindSlot`: cut / blend / morph), `EASE` switch (`#seqCueEaseSlot`: linear / in /
  out / in_out), `BEATS` knob (`#seqCueBeatsSlot`) and `LEN` knob (`#seqCueLenSlot`,
  0.25–1024 beats in 0.25 steps; double-click types the number into the LCD). `START`
  (`#seqCueStart`) / `END` (`#seqCueEnd`) slots show the cue's beat span, and `AFTER THIS
  CUE` (`#seqAfterList`, `#seqAfterIx`) lists the next cues with their transitions at
  their start beats plus the loop line. Every edit is one validated `project_save`
  `ops` batch (`cueTransition`, `cueLength`, `cueAdd`, `cueRemove`, `cueMove`); a refused
  op writes nothing, reports the engine's message on the banner and status strip, and
  the widgets snap back to the unchanged document.
- **Scene signal** (`#seqSigPanel`): `SCENE SIGNAL` knobs `fit.margin`, `warp.amount`,
  `motion.amp`, `motion.period_beats` (`#seqSignalGrid`) and the chain line
  `#seqChainNote`. A knob on a cue with no scene first creates `<oscillation>-scene`
  (`sceneEnsure`), points the cue at it (`cueScene`) and sets the parameter
  (`sceneParam`); later edits are plain `sceneParam`.
- **Screen · Look** (`#seqScreenPanel`, `--pl-panel--scr`): `#seqLookCaption` names the scope
  (`SCENE <name> · PREVIEW ONLY · NEVER IN THE AUDIO`, or `DOCUMENT · PREVIEW ONLY · NEVER IN
  THE AUDIO` when the cue names no scene), `#seqLookGrid` with `look.exposure`,
  `look.bloom`, `look.halo`, `look.persistence`, and the `#seqFactLook` /
  `#seqFactProfile` / `#seqFactRaster` facts. For a cue that names a scene the knobs edit
  `sceneLook` (stored in the `.owb`); for a cue with no scene they stay per-cue
  preview-only overrides sent on the project preview request's `exposure` / `bloom` /
  `halo` / `persistence` fields (never `set_param`, never saved).
- **Triggers** (`#seqTrigPanel`): the jack bay `#seqJackBay` shows up to six rows of
  `wbp().triggers` (source → action, `#seqTrigMore` for the remainder) and `EDIT`
  (`#seqTrigEdit`) opens the trigger-map sheet `#wbTriggers`: `#wbTrigTag`, the table
  `#wbTrigTable` (`On / Value / Action / Target`), `#wbAddTrigger`, `#wbSaveTrig` and
  `#seqTrigClose`. Actions `next` / `prev` / `goto` / `hold` / `resume`; a row the table
  cannot represent (non-note/cc `on`, a `scene`/`param` action, a threshold, `quantise` or
  any other sibling key) is a read-only pass-through row (`.wb-trig-readonly`, disabled
  `wb-trig-raw` summary with the raw JSON in its `title`, note `read-only · kept as-is on
  save`) and saves verbatim. Per-row Fire buttons live in the drawer (`#wbDevFire`, ids
  `wbTrigFire-<i>`).
- **Go live** (`#seqGoLive`): the guarded toggle `#wbLiveStart` (`G`), `#seqLiveLamp` and
  `Stop` (`#wbLiveStop`). **Live config** (`#seqLivePanel`): `#wbDry`, `#wbClock`
  (`internal` / `midi`), `#wbMidiPort` + `#wbRefreshPorts`, `#wbOscPort` (0 = off),
  `#wbQuantise` (`now` / `beat` / `bar`), `#wbDevice`, and the `#wbShowAdvanced` music-bed
  disclosure (`#wbMusic`, `#wbMixShape`, `#wbMixMusic`); `#wbLiveState` is the live state
  line and `#wbLiveRead` the detailed readout. All live calls (`live_start`, `live_status`,
  `live_stop`, `live_ports`, `live_devices`) are the existing commands.
- **Sequence deck** (`#seqDeck`): header `SEQUENCE DECK` with `#wbCueCount`, the
  `#seqDeckSub` config line (`CLOCK · QUANTISE · OSC`), readouts `#wbBeatRead`,
  `#seqBarRead`, `#wbCueRead`, transport keys `#wbRewind` (Home), `#wbPrev`, `#wbPlay`
  (Space), `#wbNext`, the BPM knob `#seqBpmSlot` (`#wbBpm`, clamped 20–300, PageUp/Down
  ×10 steps), `LOOP` (`#seqLoopSlot` → `#wbLoop`, `L`), `Q` (`#seqQuantSlot` →
  `#seqQuantKey`, cycles now / beat / bar) and the nine-cue paging control `#seqPageCtl`
  (`#seqPagePrev` / `#seqPageLabel` / `#seqPageNext`, shown only when the document has
  more than nine cues). The ruler `#seqRuler` (`#seqRulerNums`, `#seqRulerTicks`) doubles as
  the beat scrubber `#wbBeat`; the recessed rail `#seqRail` lays out the current nine
  modules `.sd-mod[data-index]` proportionally to `lengthBeats` (click selects + seeks;
  each shows ramp glyph `#r-cut` / `#r-blend` / `#r-morph`, transition, index, length and
  name); the carriage `#seqCarriage` (`#seqCarTag`) tracks the beat; the foot
  `#seqFootLeft` / `#seqFootRight` prints the rail range, span, tempo, meter, loop and the
  selected cue's in/out transition and length.

### Surface C — Stage (performance)

- `#stageView` (hidden until entered) is a fixed full-viewport black layer (`z-index: 30`, below
  the drawer 40 and the `?` overlay 65) containing only `#stageCanvas`; `#app.stage-on` hides the
  top bar, status bar, Rack workspace and Show workbench. The canvas intrinsic size is the raster
  and CSS `object-fit: contain` letterboxes a non-square raster on black.
- **What Stage shows**: entered from Rack it shows the Rack's current frame — the Rack playback
  loop keeps running and every Rack render is presented on `#stageCanvas`
  (`presentStagePixels()` for the raw-RGB preview, `presentStagePng()` for the paused PNG);
  entered from Show it shows the project frame over the same `project_render` path as Show.
- **HUD** (`#stageHud`, 12 px monospace, bottom-left, auto-fades after 5 s of no key or pointer
  input, `H` toggles): `#stageLive` (`●` dim / `● LIVE` green), `#stageCue` (`scene → next`; on a
  Rack Stage the source name), `#stageBar` (`bar 3.2 / 16`, 4/4-derived; on a Rack Stage
  `frame NNN / M`), `#stageQuant` (`Q now|beat|bar`, `Q —` on a Rack Stage) and `#stageFps`
  (1 s window; `— fps` when stale).
- **Errors**: `#stageErr` (`role="alert"`, small red top-right badge, hidden by default) is shown
  by `showStageError()` on render/live/trigger/fullscreen failures and on the entry hints (no
  source in the Rack, no open `.owb`, still booting); a failed render leaves the last good frame
  on `#stageCanvas`, which is cleared only on exit.
- **Entry / exit**: `F` from Rack or Show (or `#wbStage` from Show) calls `enterStage(prev)`;
  `Esc` exits to the recorded previous surface (`state.stage.prev`, `rack` or `show`), leaving
  the other surface's state untouched. `F` in Stage toggles the browser Fullscreen API
  (`requestFullscreen`/`exitFullscreen` — there is no Tauri `setFullscreen` invoke). A Rack
  Stage mirrors the Rack transport keys (`Space`, `←`/`→`, `Home`) while `F`/`H`/`D` stay; the
  Show Stage keeps the cue keys.
- **Output path (D7)**: the Stage renders through a small surface object,
  `createCanvasSurface(canvas)` created as `state.stage.surface` on `enterStage()` and dropped
  on `exitStage()`. Today's surface is `kind: 'window'`: `present(meta, rgb)` packs the frame
  with the shared `packRawImage()` helper, resizes the canvas to the raster (`resize(w, h)`)
  and calls `putImageData`; `clear()` is the exit-time clear. NDI/Spout or a recorder would be
  another implementation of the same three methods, with no renderer change. Documented in
  [`docs/live.md`](live.md) §Stage output path.

### Registry-driven controls

`buildRackControls(registry)` builds the Rack groups from `param_registry()` (the `owb-params`
table) and `get_params()` seeds the initial values; `buildParamRow(spec)` renders a slider +
`output.val` for continuous params or a `<select>` for stepped params and wires edits to
`set_param(id, value)` through `bindParamControl()`, following the clamped reply (one write in
flight per parameter; the newest value waits behind it and intermediate values are dropped).
`PARAM_DOM_ID` keeps the legacy control ids (`pMargin`, `pRot`, `pScale`, `pScaleY`, `pTx`,
`pTy`, `pSamples`, `pOrder`, `pBlankN`, `pAlloc`, `pBlank`, `motionPreset`, `pAnimAmt`, `pLoop`,
`pExposure`, `pBloom`, `pHalo`, `pPersist`); other registry rows use `param-<id-with-dashes>` and
`…-value`. The graph
those rows drive is no longer hand-built in JS: the backend's `rack_graph` command assembles it
from the registry values on every request (`refreshRackGraph()` caches it by
`[frame, paramValues, sampleBudget()]`, keeps the previous graph on error, and stands aside when a
loaded/applied custom graph owns the graph). Every row the Rack builds is enabled (the disabled-
row plumbing was removed with the dead controls): the Rack renders only the ids in
`RACK_LAYOUT`, `RACK_3D_IDS` and `RACK_ADVANCED_IDS`. The SEQ surface's `SCENE SIGNAL` and
`SCREEN · LOOK` panels build their knobs from the registry (`seqUi.sceneKnobs` / `seqUi.lookKnobs`).

### Keyboard map

The global `keydown` handler routes Esc → Render dialog → Settings dialog → overlay → drawer → Stage
exit → blur, then `?`, then the Stage branch (which returns before Rack/Show), then the `1`/`2`
surface switch, then the Show branch, then Rack. While the `?` overlay or a dialog is
open the surface keys are swallowed. Typing in an `input`/`textarea`/`select` never triggers
surface keys, and `Space` on a focused button/link activates that control instead of toggling
the transport.

| Key | Rack | Show | Stage |
|---|---|---|---|
| `Space` | play / pause | play / pause preview | play / pause |
| `←` `→` | step frame ±1 | step beat ±1 | previous / next cue |
| `Home` | frame 0 | beat 0 | beat 0 |
| `1`–`9` | `1` Rack · `2` Show | `1` Rack · `2` Show | jump to cue |
| `E` | Export PNG | Export PNG | — |
| `R` | Render… dialog | Render… dialog | — |
| `F` | enter Stage | enter Stage | toggle OS fullscreen |
| `G` | — | Go live / Stop | Go live / Stop |
| `H` | — | — | toggle HUD |
| `D` | developer drawer | developer drawer | developer drawer |
| `?` | keyboard overlay | keyboard overlay | keyboard overlay |
| `Esc` | close settings / overlay / drawer; blur field | close settings / overlay / drawer; exit Stage | close settings / overlay / drawer; exit Stage |

## Backend contract

`app/src-tauri/src/lib.rs` exposes one worker thread (`Engine`) over IPC:

| Command | Request → response |
|---|---|
| `boot` | profiles + registry module catalogue (kind, output, ports, param bounds/defaults), `profileLog` flag |
| `param_registry` | the `owb-params` table in order: all 58 specs (`id`, `label`, `unit`, `min`/`max`/`default`/`step`, `class` `"signal" \| "screen" \| "verb"`, `automatable`, `discrete` list or `null`) — the Rack builds its rows from this |
| `get_params` | every registry id → its current resolved value (spec defaults until `set_param` or a compiled document writes one) |
| `set_param` | `id`, `value` → the clamped value; unknown id is an error and changes nothing, a non-finite value resolves to the spec default, and `xform.tx/ty/rz/sx/sy` write through to the live document |
| `reset_params` | no arguments → every registry id back to its spec default, the live transform to its 12-slot identity, the cached plan dropped; replies with the fresh `get_params` map (the Rack `Reset` button) |
| `rack_graph` | `RackRequest { source, values, frame, samples?, fs?, bpm? }` → the Rack graph JSON (`owb_project::rack::rack_graph`, pure — no worker round-trip): source→reflect→fit→xform→warp→project→scan, every registry value written by id through `owb_project::targets::write`, `motion.*` preset tracks evaluated at the frame's beat |
| `get_settings` / `save_settings` | read / write `<app config dir>/settings.json` (`AppSettings { audioOutputDevice: string \| null, previewRes, previewFps }`, camelCase, `deny_unknown_fields`): save normalizes (`preview_res` 128..=1024, `preview_fps` 1..=60, non-finite fps → 10) and writes atomically (temp sibling + rename); missing/malformed file → defaults `{ audioOutputDevice: null, previewRes: 512, previewFps: 10 }` (a malformed file is kept as `settings.json.bak`). The persisted raster/fps are the registry params `render.raster` / `render.preview_fps`: the app normalizes a loaded value to the registry list (an old `1024` → 768) and writes it through `set_param` |
| `render` | `RenderRequest { graph, frame, profile, resolution, look, streamFs, samples, exposure, bloom, halo, persistence, animate, loopFrames, reset, debug, preview, previewResolution, fastSeek, seedParams }` → image base64 + `mime`, width/height/RGB flag, `resolution` (composite raster), `simResolution` (full simulator raster), frame info, timings (`totalMs`, `evalMs`, `crtMs`, `encodeMs`, `advanceMs`), `imageBytes`, `preview`, pipeline order, energy stats and optional `DebugData { n, xy, z, seamJump }`. `seedParams` (default `false`) gates the parameter-store seeding from the compiled `transform` node: the app sends `true` only for a loaded `.owb` document / custom graph, never for the Rack graph (which is rebuilt from the store every frame) |
| `save_rendered_png` | path, frame → writes the last rendered frame as PNG (refuses a stale `frame`, #72). The app passes the shown project frame (`meta.frameIndex`) on Show/Stage and the Rack frame on Rack; `project_frame_raw` records each Show frame in the same export slots |
| `profile_note` | appends JSONL timing lines when `OWB_GUI_PROFILE_LOG` is set (no-op otherwise) |
| `load_project` / `save_project` | read / validate-compile (imports checked) then atomically pretty-write graph JSON (`write_atomic`: sibling `.tmp` + rename) |
| `project_open` | `.owb` path → `ProjectDoc`: name/bpm/meter/clock/loop/settings, `totalBeats`, `samplesPerFrame`, `cues` (`oscillation`, `startBeat`, `lengthBeats`, `endBeat`, `transitionKind`, `transitionBeats`, `transitionEase`, `profile`), `oscillations` (profile/motion/look/`graphJson`/nodes) and the document's own `triggers` rows |
| `project_save` | path + `ProjectEdits { bpm?, looping?, cueLengthBeats?, triggers? }` → validates, writes the `.owb`, re-opens the file and replies with the `ProjectDoc` it now holds (an invalid edit never touches the file) |
| `project_render` | `ProjectRenderRequest { beat, resolution, previewResolution?, profile?, reset, exposure?, bloom?, halo?, persistence? }` → the `render_raw` payload layout (`[u32 LE meta_len][meta JSON][RGB8]`) whose meta adds `beat`/`totalBeats`/`bpm`/`cueIndex`/`cueOscillation`/`beatInCue`/`transitionKind`/`transitionProgress`/`transitionAmount`/`outgoingCue` |
| `project_trigger` | `beat` + one document-shaped trigger row → `TriggerOutcome { kind: play\|hold\|resume, beat, cueIndex }`: the same button semantics a live session applies, exposed as a per-row **fire** button |
| `live_start` / `live_stop` / `live_status` / `live_ports` / `live_devices` | live playback (#31, see below): start a `Session`-driven run on the cpal sink (or dry), stop it, poll its snapshot, list MIDI input ports and output devices |
| `render_capabilities` | `{ ffmpeg }` — whether an `ffmpeg` on `PATH` answers `-version`; the Render dialog checks it on open and offers audio-only when it is missing |
| `render_start` | one `RenderJob` (serde tag `kind`, `deny_unknown_fields`): `project { path, wav?, video?, png?, beat, res, fps, look, music?, mixShape?, mixMusic? }` or `rack { request: RackRequest, frames, res, fps, look, profile, exposure, bloom, halo, persistence, wav?, video? }` → job id. One job at a time; `fps` is turned into the stream rate (`fps × samples per frame` — the document's budget, or the Rack `scan.samples`/`samples`) before the worker starts. The render itself is `owb_cli::api` (`render_project_file` runs `pipeline::render_with`; `render_rack` loops `rack_graph` + `FrameCtx::new(k, n, fs)` through one `ScopeSim`), on a dedicated thread with a cancel flag |
| `render_status` | `{ id, running, cancelled, stage, done, total, elapsedMs, summary, error, outputs }` — `stage` is `idle`/`prepare`/`audio`/`video`/`frame`/`done`/`cancelled`/`failed`; `summary` is `{ frames, fps, seconds, res, profile, wav, video, png }` |
| `render_cancel` | → `bool` (was a job running); the worker sees the flag at the next frame, removes the partial outputs and reports `cancelled` |
| `pick_file` / `pick_save_path` | native dialogs (`tauri-plugin-dialog`). `pick_file`: `kind: "graph"` → `.json`/`.owbproj`, `"project"` → `.owb`/`.owbproj`, `"source"` → the source extensions, any other kind (including `"music"`, the audio bed) → unfiltered; the top-bar `Open` uses `graph` and routes a picked `.owb` to the Show loader. `pick_save_path` appends the requested extension when the picked path has none |

Engine details:

- **Plan cache** keyed by the exact graph JSON string (`Graph::from_json` → `compile`); an
  `import-*` node is re-instantiated to surface `last_error` as a hard error instead of a blank
  frame. A manual `set_param` on a transform id is remembered (`xform_overrides`) and re-applied
  after a recompile, so neither the graph's authored value nor a parameter re-seed discards it;
  a different graph clears the overrides. A render error during replay/eval clears the cached
  simulator/plan state, so the next frame matches a fresh engine.
- **Simulator cache** keyed by `SimKey` in `app/src-tauri/src/lib.rs`: **profile, look, full raster
  (`res`), stream rate (`stream_fs`, compared bit-for-bit), `persistence` and the sample budget
  (`samples`)** — plus nothing else. `exposure`, `bloom` and `halo` are deliberately *not* in the
  key (#45): they are CRT composite parameters read by `render_with` after the beam state exists,
  so dragging those sliders refreshes `sim.look` in place instead of replaying frames.
  `persistence` is keyed at the value the look builder clamps it to (the slider's `0..=0.5`, #70)
  and `samples` is keyed because the scan node reads it as the frame's `n` — a budget change
  reshapes the deposits and the replay, so it must rebuild (#66).
  Sequential frames keep state (AC coupling, phosphor decay); seeking/restarts advance skipped
  frames through `chain.process` + `beam.process_gated` without compositing, which is byte-identical
  to rendering every frame (unit test). A rebuild (graph edit, profile/raster change, rewind) now
  **resets the tube in place** (`ScopeSim::reset_for`, #46) instead of re-allocating its 9 MB of
  beam planes — bit-for-bit a fresh tube (`issue_46_reset_sim_matches_fresh_sim` in `owb-sim`) —
  and every composite writes into one `Engine`-held `Vec` (`render_rgb_into` / `render_with_into`,
  #51), so a frame allocates no image. The opt-in `fastSeek` field (default `false`) shortens that
  replay to `ceil(ln 48 · τ · fps)` frames = 12 at 60 fps: `advanceMs` 99.8 → 30.1 ms on the
  dev box (3.3×; a Windows test machine measured 64–78 ms) with a ≤ 4 LSB drift on 1.0 % of the channels.
  Playback, stepping and export never set it, so their frames stay byte-identical.
- **Dual-resolution live preview**: during playback the simulator beam/analog state stays at the
  chosen full raster (`simResolution`), while only the CRT composite runs at
  `previewResolution` (capped at 256²) from a box-downsampled energy buffer. Pausing therefore
  re-composites the current full-res energy with no replay (`advance_ms` ≈ 0); PNG export
  re-composites the full-raster energy if the last reply was a preview. Raw RGB8 preview bytes are
  returned (`mime: image/x-rgb`) so the frontend blits into a canvas without WebKit image decode;
  `preview` is RGB8-only, so the raw command rejects `preview` + `look: oracle` and the oracle PNG
  stays on the JSON `render` command (#76).
  The composite planes are **one `CrtScratch` per raster** (`preview` and `pause`, #71): a single
  shared scratch re-sized ~2.3 MB on every play/pause flip because `CrtScratch::prepare` only
  returns early for the same raster, and `Engine::crt_scratch_grows()` pins that both slots now
  size once and stay put.
- **PNG export is pinned to a frame** (#72): `save_rendered_png(path, frame)` carries the frame
  index the client drew; the job runs at the head of the worker queue, so if a render already
  queued ahead of it (playback, coalesced edit) moved the engine on, the export is refused with an
  error naming both frames instead of writing a picture the user never saw. `frame` is optional —
  omitting it keeps the "export whatever is rendered now" behaviour.
- **The render worker cannot be killed by one job** (#73): every job body runs under
  `catch_unwind`, so a panic becomes an error banner and the worker clears its caches
  (`Engine::reset_caches()` — plan, simulator, tube, last frame; the open document, the
  parameter store and manual `xform.*` overrides survive) and keeps serving the queue (it used
  to unwind the thread and disable rendering for the rest of the process). Command replies also
  wait with a 120 s timeout, so a hung job is reported instead of leaving the webview's promise
  pending forever.
- **Same-frame reuse**: re-rendering the current frame (tube/look toggle, resize, pause) reuses the
  existing beam energy instead of depositing the frame twice; rewinds happen only on plan,
  simulator-key, seek or animation-mode changes (`frame < last_frame`, animation mode/loop changed).
- **The Rack graph is built by the backend** (`owb_project::rack::rack_graph`, the `rack_graph`
  command; no worker round-trip): the frontend sends `RackRequest { source, values, frame,
  samples, fs, bpm }` — source is `text` (+ `height`) or the import `nodeKind` + `path`, `values`
  is the whole `get_params` map, and `samples`/`fs`/`bpm` are `sampleBudget()`/96000/120 — and
  gets back the graph JSON. Chain: `source → reflect → fit → xform → warp →
  project → scan`, one port-0 edge per hop, node ids `source`/`reflect`/`fit`/`xform`/`warp`/
  `project`/`scan` (`xform` must stay the `transform` node id: the `xform.*` ids resolve to it by
  the engine's transform rule, and the legacy animation looks it up by id). `xform` is the
  12-parameter transform stack, `warp` is the node kind `warp-` + `WARP_KINDS[warp.kind]`
  (`bend`/`twist`/`taper`/`spherize`; there is no `none` kind — `warp.amount = 0` is the
  identity), `project` is the camera node (`cam.mode/yaw/pitch/dist/fov/ortho_h`), `scan` the
  frame sink. Every registry value is written by id through `owb_project::targets::write`; ids
  with no target in this graph (`look.*`, `motion.*`, `inst.*`, `morph.*`, hatch/resample/select,
  `warp.axis` on `warp-spherize`, unknown ids) are ignored rather than failing the build. With
  every id at its spec default the graph is the old 2D path (`fit` → identity `transform` →
  `warp-bend` at amount 0 → identity `ortho` camera with `ortho_h = 1` → `scan`). **Beat rule:**
  `n = scan.samples` (resolved through its registry spec) when `>= 1`, else the request `samples`;
  `beats_per_frame = (n / fs) · (bpm / 60)`; `beat = frame · beats_per_frame`. **Motion:** the
  `motion.preset` bundle (`MOTION_PRESETS`) is expanded by `owb_project::motion::preset_tracks`
  with `motion.amp` / `motion.period_beats` / `motion.phase`, evaluated at that beat
  (`eval_tracks`); each track `(id, value, mode)` lands on the target's base value (`Add`:
  base + value, `Set`: value) through `targets::write`. `motion.preset = off` expands to no
  tracks (bit-identical static graph) and `custom` has no track set here — the Rack has no track
  editor. **No morph node:** the Rack is one oscillation, so `morph.*` ids are ignored by
  `rack_graph` (morph is a Show cue transition, not a Rack operator; `morph.t` / `morph.mode`
  would need a morph node this graph does not carry).
  Only the request's own shape can fail (empty/whitespace text or path, empty `node_kind`,
  non-finite `height`, non-finite or non-positive `fs`/`bpm`).
- **Per-frame animation** is applied with `Plan::set_params` on the transform node from the
  resolved base params, so static subgraphs stay memoised (a graph with no transform node is
  fine — the animation math is still returned as `xform_params` and the write is skipped).
  Modes: Sway, Spin, Pulse. The Rack
  sends `animate: 'off'` — its motion is the backend graph's `motion.preset` tracks above — so
  this path only serves requests that ask for it.
- **Screen orientation**: every `owb-import` source (Hershey text and the `import-*` kinds
alike) is y-up while the frame is screen-space y-down, and the built-in `transform` scale
params clamp to positive values, so the GUI registers a small `reflect` module (`y → -y`) and
inserts it between `source` and `fit` for **every** source. This is why the Rack pipeline has
7 nodes (`source → reflect → fit → xform → warp → project → scan`) and why an imported PNG/SVG/
DXF/G-code/mesh/CSV renders upright instead of vertically mirrored.
- **No hidden allocations/panics on the UI side**: request sizes are clamped in the backend —
  samples (1..=8192), raster (96..=1024), loop (1..=600); all conversion errors become
  user-visible banner errors.
- **Core CRT parallelism**: `CrtLook::render` splits the composite rows and both bloom blur passes
  into row bands (≤4 workers, `std::thread::scope`) with identical per-pixel arithmetic, keeping
  output byte-identical and deterministic across single/multi-thread paths.
- **Project frames are frames** (issue #30): the Show preview (and Stage) renders `owb_project::ProjectEngine
  ::frame_at(beat)` — the same `Frame` type `Plan::eval_frame` returns — through the *same*
  `ScopeSim`/`CrtLook`/`CrtTables` code as the editor (one tube slot keyed on profile + oscillation +
  raster + the phosphor physics, one tables cache). The tube is the beat's **incoming cue's**
  `OscLook`, and the profile is the project's render profile (the first cue's oscillation profile,
  the rule `owb project render` follows), both overridable per request. `reset: true` (pause, scrub,
  cue click) rebuilds the tube and deposits that one frame — the single exposure
  `owb project render --out` writes; playback sends `reset: false` so the phosphor carries between
  beats as `owb project render --video` does. `project_save` round-trips through the file: it
  validates with `owb_project`, writes `to_project_json`, re-opens the written file and replies with
  that document.

## Parameters: the `owb-params` registry

The Rack's registry groups carry no parameter numbers of their own. The whole stack reads one
table, the leaf crate `crates/owb-params`
([`docs/live-design.md`](live-design.md) §4): **58 entries — 43 `signal`, 9 `screen`, 6 `verb`** —
each with an id (`scan.samples`, `xform.rz`), label/unit, `min`/`max`/`default`/`step`, a
`ParamClass`, `automatable`, and for a stepped selector the ordered `discrete` list (`ParamKind`
continuous/stepped is derived from it). `Registry::new` validates the table once: unique
well-formed ids, finite numbers, `min < max`, default in range, `step > 0`, stepped entries a
0-based integral index list, and **no automatable screen or verb entry**. Ids and `discrete`
order are ABI — appended, never renamed or reordered, because they appear in `.owb` files, OSC
paths, host lanes and CC bindings.

- **Classes.** `signal` feeds the signal path: changing it can change the emitted stereo XY audio,
  and it is the only class a host may automate. `screen` changes only the simulated display
  (`look.*`, `render.*`, `profile.kind`, `scan.blanking`) and can never alter an audio sample.
  `verb` is the `owb-show` host-action table (`show.scene` plus `show.next` / `prev` / `go` /
  `hold` / `resume`), returned only by `Registry::host_params_show`; the instrument's host list is
  exactly `class == Signal && automatable`.
- **Precedence.** `resolve::ParamStore` keeps one dense value row per `Layer`, lowest first:
  `Base` < `Track` (animation/modulator) < `Automation` (host automation, CC, OSC) < `Trigger`
  (`param` action) < `Manual` (the control being edited). The highest *present* layer wins, a write
  shadows the layers below without touching them, and `release` makes the next lower value audible
  again — a DAW lane on `xform.rx` takes over from a motion track for as long as it writes, and the
  track resumes where it left off. Every read resolves through `ParamSpec::resolve` (finite values
  clamp into `[min, max]`, non-finite falls back to the default); `snapshot` is the scene capture.
  The app's own store is a flat registry-seeded value map today (`get_params` / `set_param` /
  `reset_params`); the layered store is wired in with the scene/automation work.
- **CC-learn.** The document's CC bindings are `owb_project::cc::CcBinding { cc, param_id }`
  (`Oscillation.cc_bindings`, validated by `validate_cc_bindings`: signal-class registry ids
  only, CCs 20–23 reserved for the mixer, no duplicate CC). In the Rack, right-clicking a
  continuous knob arms MIDI learn (`midi_learn { id }`): the value slot shows `LEARN …`, the LCD
  shows `<id> · move a CC`, and the next control change on the MIDI-IN input binds it (Esc or a
  second right-click cancels; a reserved CC or a non-signal id is refused with the validation
  message in the status strip). A bound knob shows a `CC n` sub-mark; right-clicking it again
  unbinds (`Unbind MIDI`). `midi_bindings` mirrors the list to the backend CC runtime, whose
  reader thread drains the MIDI-IN input into a lock-free `CcTap` (`owb_control::midi_live`);
  at the top of every preview and Rack-play tick `apply_cc_overrides` maps `0..=127` onto the
  spec's `min..=max` and the frame header echoes only the changed bound ids (`cc: [{ id, value }]`).
  The knob's arc and value follow that echo without writing the registry back, and the moving
  edit runs the H2 policy: fast-seek while CCs arrive, one exact replay 300 ms after the last
  one. The `D` drawer lists the bindings read-only (`CC BINDINGS`: `CC n → id`), and the
  Settings dialog's `MIDI IN` block enables the input and picks its port
  (`settings.json`: `midiInEnabled`, `midiInPort`; `midi_ports` lists the host inputs).
- **OSC.** `owb_control::osc::to_param` parses `/owb/param/<group>/<name>` (a slash in the path is
  a dot in the id, so `/owb/param/xform/rz 90` writes `xform.rz`), looks the id up in the registry
  and clamps a numeric argument through its spec. An unknown id, a missing id, a non-numeric
  argument or more than one argument is a structured `ParamError`; a write becomes the existing
  `EventKind::Param { path, value }`, so every consumer of the old `/owb/<path>` route sees it. The
  bare address is a query, which the live listener (which cannot reply) drops.
- **Rack.** `buildRackControls()` renders the SIGNAL block (Shape: `fit.margin`,
  `xform.rz/sx/sy/tx/ty` + the `▸ 3D transform` disclosure; Motion: `motion.preset`, `motion.amp`;
  Scan: `scan.samples`, `scan.order`) from that table, and the screen block (Look:
  `look.exposure`/`bloom`/`halo`/`persistence` plus `scan.blanking`) into the `⚙` Settings
  dialog (`SCREEN_LAYOUT` → `#rackScreenGroups`) — slider vs stepped
  select, unit and value formatting, one `set_param` per edit with the UI following the clamped
  reply. `RACK_LAYOUT` fixes the visible groups/order; `RACK_3D_IDS` is the 3D disclosure (every
  row enabled: `xform.rx/ry/tz/sz`, `xform.sh_xy/xz/yz`, `warp.kind/amount/axis`,
  `cam.mode/yaw/pitch/dist/fov/ortho_h`); `RACK_ADVANCED_IDS` fills `▸ Advanced`
  (`motion.period_beats`, `motion.phase`, `motion.loop`, `scan.blank_samples`, `scan.budget`,
  `scan.blanking`). The edited values reach the renderer through `rack_graph` on the next request
  (see "Backend contract"): `motion.*` are expanded to tracks at the frame's beat. The Rack has
  no Morph group (`morph.*` ids are ignored by `rack_graph` — morph is a Show cue transition,
  not an instrument operator), and `Source ▸ Height` (`#heightRow`) is hidden while a `fit`
  node is in the graph. `owb-graph` module specs carry a class and map to the same ids through
  `owb_graph::modules::PARAM_REGISTRY_IDS`, pinned by a parity test that fails when a module param
  has no registry row, when the class differs, or when the numbers disagree (two documented
  exceptions: the signed `xform.sx/sy` range and the `morph.t` default, both addressed later).
  The SEQ `SCENE SIGNAL` / `SCREEN · LOOK` panels build the same plate knobs from the registry;
  Look knobs are stored per scene (`sceneLook`) when the cue names a scene, else preview-only
  per-cue overrides. The static Rack
  and Settings controls (`#lookTabs`, `#selProfile`, `#settingsPreviewRes`,
  `#settingsPreviewFps`) are views over the same table (`look.kind`, `profile.kind`,
  `render.raster`, `render.preview_fps`), kept in sync by `syncStaticControl()` after every
  apply/write/reset; they hold no state of their own.

## Frontend behaviour and optimizations

- **Request coalescing**: one render in flight; further edits set a pending flag and re-run once,
  so dragging a slider cannot build a request queue. Parameter writes (`bindParamControl`) keep
  one `set_param` in flight per parameter: the newest value waits behind the in-flight one and
  intermediate values are dropped.
- **Backend-built Rack graph**: before every render (`renderNow`), every JSON preview and every
  save, `refreshRackGraph()` asks `rack_graph` for the graph built from the current request —
  the memo key is `rackGraphKey()` = `JSON.stringify(rackGraphRequest())` (source mode/text/file
  path/extension/height, every registry value, frame, samples, fs, bpm). A reply for a
  superseded key is dropped; an error keeps the previous graph, latches `state.rackError` until
  a matching request succeeds, shows the error banner and leaves the old preview up (playback
  stopped, pill `ERROR`). A loaded/applied custom graph sets `state.customGraph` and takes over:
  `refreshRackGraph()` is then a no-op and `#btnRebuildRack` clears it (marking the Rack dirty).
  `makeRequest()` sends `seedParams: Boolean(state.customGraph)` so the Rack's own graph never
  seeds the parameter store.
- **Debounce**: rack/tube inputs render after 40–45 ms.
- **Opt-in fast seek (#46)**: a live edit (rack/tube control, Apply JSON, profile/look/raster
  select, persistence) sets a one-shot `editSeek` flag that the next request carries as
  `fastSeek: true`, so the backend replays only the phosphor's visible tail instead of frames
  0..N. The flag is consumed by exactly one render; playback, step, Home, pause and export never
  set it.
- **Preview path**: playback requests `preview: true`, `previewResolution: min(chosen, 256)` and
  decodes the raw RGB8 response straight into a canvas (`Uint32Array` pixel packing + `putImageData`).
  Paused frames arrive as PNG in an `<img>`; the canvas is hidden. This removed the ~75–95 ms
  software WebKit image decode/paint serialisation and the simulation replay on pause.
- **Adaptive UI work**: during playback the telemetry DOM (the `D` drawer's timing/metric fields)
  updates every 4 frames, the debug canvas redraws every 2 frames and decimates to every second
  sample (dots hidden), while the scope and OSD update every frame; paused frames draw the exact
  full 1 600-sample trace and all dots. `renderLogs()` rebuilds `#sessionLog` only while the
  drawer and `#devSecSession` are open (the section's `toggle` redraws it on open), and
  `updateJsonPreview()` only pretty-prints into `#projectJson` while the drawer and
  `#devSecGraphJson` are open (boot, the section toggle and project-mode changes still force a
  refresh). A paused `render` asks for the debug payload only while the drawer and
  `#devSecDebug` are open (`debugTraceWanted()` in `makeRequest()`); opening the drawer
  (`setDevDrawer()`) or the debug section requests one refresh render when the last response
  has no debug payload. Playback's `render_raw` preview is unchanged.
- **Fast debug canvas**: 12 speed buckets stroked as `Path2D`s, a cached offscreen graticule
  canvas, no per-segment `shadowBlur`, one aggregate halo pass paused-only, and a `Float32Array`
  speed buffer. (Per-segment `shadowBlur` was the original playback bottleneck; sequentially the
  optimizations took the paused 512² debug redraw from ~34 ms to ~8 ms.)
- **Client telemetry**: `ipcMs` (invoke round-trip incl. backend), `applyMs` (response apply +
  debug draw), `decodeMs` (async PNG decode sample), `drawMs`, rolling `liveFps`; shown in the
  drawer's `Client` section and written by `profile_note` as JSONL when `OWB_GUI_PROFILE_LOG` is
  set. Notes are batched (20 lines or 1 s, flushed on pause) so logging adds no per-frame IPC.
- **Canvas HiDPI**: debug canvas recomputes backing pixels from `devicePixelRatio` and CSS size on
  resize via `ResizeObserver`.
- **Show surface** (`#btnProjectView` — or the `1`/`2` keys — switches `Rack │ Show`,
  `state.workbench`): the editor's `.workspace` is hidden and `#workbench` shown; the editor's
  playback stops on entry so only one render loop runs. The beat clock is the frontend's
  (`setTimeout` at 12 fps, `beat += dt · bpm / 60`, wrapping at `totalBeats` when `loop`), and
  each tick asks `project_render` for that beat; requests coalesce exactly like the editor's
  (`busy`/`queued`), and the pixels take the same
  `parseRawPayload` → `drawRawPreview` → cached `ImageData` path (#29) into `#wbCanvas`. Pausing,
  scrubbing, clicking a cue row or firing a `goto` trigger re-renders with `reset: true` (the crisp
  single-exposure frame). The trigger table edits document-shaped rows in place and keeps
  pass-through rows verbatim; cue lengths are edited in the `Len` cell; **Save** sends bpm + loop +
  `cueLengthBeats` + the whole map to `project_save`. Unsaved edits add ` •` to the context label,
  ask before replacing the document or leaving Show, and **Go live** saves first. `Space` / `←` /
  `→` / `Home` drive the Show transport while it is visible, `G` toggles Go live / Stop, `1`/`2`
  switch surfaces. The scene panel's Look rows send per-cue
  `exposure/bloom/halo/persistence` overrides on `project_render`.
- **Stage surface** (`enterStage` / `exitStage`): `#stageView` replaces the shell chrome with
  `#stageCanvas` + `#stageHud`; from Show the frames come from the same `project_render` path via
  `applyProjectFrame()` (drawn through the Stage's `state.stage.surface.present()` to
  `#stageCanvas` as well as `#wbCanvas`); from Rack every Rack render is presented by
  `applyResponse()` through `presentStagePixels()` / `presentStagePng()` to `#stageCanvas`;
  `#stageFps` is computed from frame-arrival timestamps over a 1 s window, and `Esc` restores the
  recorded surface.
- **Shell overlays**: the shared Esc chain closes Settings dialog → `?` → `D`
  drawer → Stage → blurred field; `F` enters Stage from either surface; the drawer's debug, graph
  and session sections re-measure or refresh on open.

## Profiling (2026-12-25)

Host: 4-thread Intel i7-3520M laptop, 11.4 GiB RAM, Linux, release build. Headless session:
`Xvfb :99 -screen 0 1440x900x24`, WebKitGTK 2.54.5 with `WEBKIT_DISABLE_COMPOSITING_MODE=1`
(software path; the desktop session was locked, so no GPU numbers exist). Input: default `owb`
text (`OWB`), `ideal-dc`, 1 600 samples, Sway, 10 fps target. Method: `OWB_GUI_PROFILE_LOG` JSONL
per frame plus `magick`/`tesseract` screenshots.

| Measurement | Before this pass | After |
|---|---|---|
| Paused 512² backend render | 130.8 ms (CRT 125.7, encode 1.4) | 54–75 ms (CRT 52–61, encode 1.7) |
| Paused 512² invoke round-trip | 162 ms | 94–110 ms |
| CRT 512² stage | 125.7 ms | 52–61 ms (~2× from row-band parallel composite and bloom blur) |
| Live playback | 4.8 fps (instrumented JPEG preview with awaited `img.decode()`: 76 ms decode); 7.7 fps after async decode + batched notes; 8.8–9.1 fps after raw-canvas preview, 256² cap + UI throttle | **10.0 fps** (40 frames in 4 s, 256² preview; backend median 26 ms, IPC 44 ms, apply 6 ms) |
| Pause after 39-frame playback at 512² | advance 486 ms / backend 619 ms replay | **advance 0 ms**, backend 54 ms (re-composite current energy) |
| Debug redraw, paused 512² / playback | 34 ms / 11 ms (12-bucket Path2D + cached grid, before playback decimation) | 8 ms / 6 ms median (decimated playback) |
| Paused apply+decode | apply 39 ms incl. debug, PNG decode 93 ms awaited | apply 11 ms incl. debug; PNG decode ~88 ms async (not awaited) |

Takeaways: at 10 fps preview the remaining per-frame budget is dominated by client IPC/transfer
(raw 256² RGB = 196 608 B → 262 KB base64) and canvas/UI paint; the paused 512² CRT composite
remains the largest one-off render cost. The final screenshot shows `FRAME RENDER 63.5 ms` with
CLIENT `IPC 101 ms / APPLY 40 ms / DECODE 91 ms` on the fresh 512² render. Run-to-run CPU variance
is a few ms; all numbers are real executions on this host. Remaining optimization opportunities
are cached CRT tables + sRGB LUT, f32/coarser bloom, fused beam pass and LTO; plus native-Wayland
numbers once a Wayland capture backend is enabled.

### Live desktop check (XWayland, compositing enabled)

Re-run on the active Plasma/Wayland session with the real desktop (load average ~2.3 from desktop
apps) through an XWayland X11 window (`GDK_BACKEND=x11 DISPLAY=:1`, WebKitGTK compositing enabled),
captured/driven with screen capture + `xdotool`:

- **Live playback: 41 frames in 4.2 s (≈9.8 fps)**, rolling `liveFps` 9.8–10.1, target 10 fps.
  Backend `total` median 42.3 ms (CRT 41.9, min 16.9, max 83.2), IPC median 54 ms, apply 7 ms,
  debug draw 5 ms.
- **Paused 512² after playback**: backend 103.4 ms (CRT 98.5, PNG encode 4.7), invoke round-trip
  153 ms, `advance_ms` 0. The very first boot frame is cold-slow (107.6 ms backend, apply/draw
  82/73 ms) before the WebKit pipeline warms; subsequent paused apply/draw are 9/5 ms.
- Desktop/XWayland numbers are slower on the backend than the Xvfb software run (CRT 98 vs
  52–61 ms at 512²) while playback still holds the 10 fps target. Likely causes: active desktop
  compositing + background load, and the WebKit GTK compositing path on the HD 4000. Native
  Wayland was not capturable in this session (the capture tools saw only the X11 window).

## Live playback (issue #31): audio device, MIDI clock, OSC

The Show surface's **Go live** control hands the beat from the frontend's preview clock to
`owb_project::Session`, the same type `owb project play` drives (`crates/owb-cli/src/cmd/live.rs`
is the reference). `app/src-tauri` now depends on `owb-audio` (the cpal ring sink `owb play`
feeds: ALSA on Linux, WASAPI on Windows) and `owb-control` (`MidirSource`, the OSC codec).

Backend commands (all in `app/src-tauri/src/lib.rs`):

| command | what it does |
|---|---|
| `live_start { path, options }` | open the project, the OSC listener, the MIDI port and the device, then run; returns the first `LiveStatus`. A refusal (bad options, broken document, busy OSC port, dead MIDI port, no audio device) is the call's `Err`, naming the input — a device error names the device and points at dry mode; an arm timeout (`live: the transport did not start within N s`) or a dead thread (`live: the transport thread exited before it started`) also comes back as an error and leaves the status stopped. |
| `live_stop` | stop the run, join its thread, return the last snapshot. |
| `live_status` | the polled snapshot: `running`, `clock`, `quantise`, `bpm`, `device`, `midiPort`, `oscPort`, `beat`, `cueIndex`, `cueName`, `beatInCue`, `totalBeats`, `playing`, `held`, `state`, `frames`, `silentFrames`, `oscMessages`, `lastMessage`, `underruns`, `error`. |
| `live_ports` | the host's MIDI input ports (for the clock selector). |
| `live_devices` | the host's output devices (`id`, `name`, `isDefault`). |

`options` (all optional): `clock` = `"internal"` (default) or `"midi"`; `bpm` (20..=300, internal
clock only, re-times the run); `midiPort` (MIDI clock only; absent = the first port); `quantise` =
`"now"` / `"beat"` (default) / `"bar"`; `oscPort` (0 = off); `dry`; `device` (a cpal id or name,
absent = the host's default output). The workbench's live strip fills `options.device` from
`#wbDevice`, falling back to the app setting `audioOutputDevice` (the `⚙` Settings dialog's
Audio output device, `null` = system default) when `#wbDevice` is left on `default output`.

**Threading.** The run lives on its own `owb-live` thread. `cpal::Stream` is not `Send`, so the
sink is opened and written on that one thread (`owb project play`'s single-thread rule); the render
worker never waits on a device. The thread publishes a snapshot after every frame and the frontend
polls `live_status` at ~15 Hz and renders the reported beat through the existing `project_render`
path, so the frame the device is playing and the frame on screen come from the same `Session` beat.
The loop is paced to the frame period (`n / 96000` s, 60 fps for the usual 1600-sample scan); the
CLI lets the ring alone pace it, which queues the first half-second as one repeated beat. While the
transport has no beat (stopped, or a MIDI clock that has not locked) a silence frame keeps the
device fed, as `owb project play` does.

**Frame stream.** Each frame is `ProjectEngine::frame_at(beat)` from the session's own engine —
the same call `owb project play` and `owb project render` make — with the project's own
`samples_per_frame` (`owb project play`'s rule). The on-screen preview stays bounded by issue #74
(8192 samples/frame), so a project authored past that ceiling plays frames longer than the preview
scans; no project in `tests/data` does.

**MIDI clock.** `clock: "midi"` opens `MidirSource` (a dead port is an error listing the ports the
host could hear) and drains it non-blocking every turn; every message goes to `Session::on_midi`,
so `Start`/`Continue`/`Stop`/`Clock` drive the follower (24 ppqn, lock after 24 ticks) and note/CC
presses fire the project's trigger map at `quantise`, exactly as `owb project play --clock midi`.
The `PORT` selector lists the host's ports; the scripted `ByteSource` test covers the pump without
hardware.

**OSC.** `oscPort` binds a non-blocking UDP socket on **127.0.0.1** (loopback only — a controller
on another machine would need the bind address changed, deliberately not a UI option). Each turn
drains up to 64 datagrams, decodes each with `owb_control::osc::decode` and feeds
`Session::on_osc` at the turn's instant:

| address | argument | effect |
|---|---|---|
| `/owb/session/next`, `/prev`, `/hold`, `/resume` | — | the session's button, quantised by `quantise` |
| `/owb/session/goto` | cue index | jump to that cue (out of range ignored) |
| `/owb/session/transport` | `0` stop, `1` start, `2` continue; bare = start | the host transport buttons |
| `/owb/session/tempo` | bpm | the internal clock's tempo, clamped 20..=300; inert under a MIDI clock |

`live_status.oscMessages` counts the datagrams the session acted on and `lastMessage` names the
last one. There is no `/owb/session/quantise` (the quantise a press lands on is the `quantise` the
run was started with).

**Dry mode.** With `dry` checked (or `dry: true`) there is no device and no MIDI input: the thread
steps the internal clock by exactly `dt` per frame and samples frame `k` at the frame start,
beat `k . dt . bpm / 60` (while `owb project render`, `owb project play --dry` and the mix
plugin sample the frame centre `(k + 0.5) . dt . bpm / 60`), OSC still works, and frames are
rendered and dropped.
That is the whole glue with no hardware, and what the six `issue_31_*` tests drive: the dry
transport's frames/beat/cue (including the one-frame cut offset), every OSC verb over a real
datagram to the listener's ephemeral loopback port, the no-device refusal (naming the device and
offering dry), start/stop/restart and the clean stopped state, the contradictory-option refusals,
and a scripted 120 bpm MIDI clock.

**Hardware pass on a Windows test laptop (2026-12-26, Windows 11, `owb-gui.exe` release).**
Driven in the real window over the WebView2 CDP port; the showcase opened through the native
*Open .owb* dialog. Raw numbers: `docs/windows.md` §11; screenshot:
`docs/images/owb-gui-live-windows.png`.

- **Dry + OSC on 127.0.0.1:9123** (quantise `now`): beat 0.20 → 4.90 in 2.35 s (120.00 bpm),
  frames 7 → 148 (60.0 fps), cue 0 → 1 (`badge`) — beat and frames step as the dry mapping says.
- **OSC verbs** (real UDP datagrams, 8 in a row): `goto 5` → cue 5 `raster-scan` beat 36.47;
  `next` → cue 6 `waypoints` (44.47); `prev` → cue 5; `hold` → `held` and the beat frozen
  (36.5 → 36.5 over 0.6 s); `resume` → `playing`; `tempo 140` → bpm 140.0; `transport 0` →
  `stopped`; `transport 1` → playing from 0 (120 bpm). `oscMessages` reached 8 and `lastMessage`
  named each verb as it landed.
- **Audio device (WASAPI)**: `live_devices` lists only `"Speakers (Realtek(R) Audio)"
  (wasapi:{0.0.0.00000000}.{d7217a31-…})`, default. *Go live* opened it: `underruns` 0, `error`
  null, 176 frames in 2.94 s (60.0 fps), beat 0.07 → 5.93 (119.9 bpm); the strip read
  `PLAYING · device · internal clock · 120.0 bpm · cue 1 boot-title · B1.83 · 56 frames ·
  "Speakers (Realtek(R) Audio)" (wasapi:…)` and the OSD followed (`BOOT-TITLE` / `B1.83`);
  *Stop* left the last snapshot (`stopped`, 69 frames, 0 underruns).
- **MIDI**: `live_ports` is empty on this laptop (no MIDI interface). *Go live* with
  `CLOCK = MIDI` is refused — `live: cannot follow the MIDI clock: no MIDI input ports: no MIDI
  device is connected / available MIDI input ports: (none) / live_ports lists them; clock
  "internal" plays without one` — and the state stays off.

Audible: confirmed by ear on the laptop speakers (2026-12-26, `cold-start-showcase` looping in the
Show surface, `PLAYING · device · 120.0 bpm`, 0 underruns). Still open from the issue's acceptance: a
DAW's MIDI clock 120 → 130 bpm (needs a MIDI port), Linux/ALSA audible playback.

## Verified behaviour

- `cd app/src-tauri && cargo test --lib`: the app crate's unit suite (76 `#[test]` functions:
  64 in `src/lib.rs`, 2 in `src/params.rs`, 10 in `src/settings.rs`) — scope PNG + debug stats,
  oracle gray, missing
  import error, sway/off restore, skipped-frame == sequential parity, last PNG export, raw
  preview response, save-after-preview full-resolution PNG, preview→paused byte parity with a
  fresh sequential render, reflect module, the `#28` CRT-table and `#45` look tests, the `#29`
  raw-payload tests, the `#30` project tests (showcase cue table, beat framing against
  `ProjectEngine::frame_at`, save→reload round trip), the `#31` live tests, the `#46`–`#76`
  cache/ceiling/export/worker tests, the registry-view tests, the `seed_params` gate and
  `reset_params` tests and the `settings.rs` load/save/normalize tests. CI executes the suite in both
  the `windows` and `app-linux` jobs (`cd app/src-tauri && cargo test --no-fail-fast`).
- `cargo test --workspace`: green, including the `owb-sim` suite after the row-band parallel CRT
  and bloom changes (outputs pinned by the CRT/bloom/graticule tests).
- Release binary exercised under Xvfb at 1440×880: fresh boot, Space play (40 frames/4 s, live
  raw-canvas preview), pause back to 512² with no replay, OWB upright in Scope and Debug views,
  timing/CLIENT strip rendering, clean final screenshot captured to `docs/images/owb-gui.png`.
- Live desktop XWayland re-run: screen capture recorded the real window and `xdotool` drove Space
  play/pause; 41 frames in 4.2 s at 256² preview, pause restored 512² with `advance_ms` 0.
- Chromium/Playwright mock smoke test verified DOM wiring (source tabs, view tabs, inspector tabs,
  transport) with zero console errors.
- **UI surfaces (07–25 Dec 2026, static checks only — no browser in the build environment):**
  `node --check app/web/app.js` exit 0; scripted selector audit resolves every `$('#…')` /
  `setText('#…')` id in `app.js` against `index.html` (0 missing after the dead-id cleanup); 0
  duplicate ids (194 static id attributes); every id `perf/gui_profile.py` reads exists. Rendering,
  layout at 1440×880 / 1120×720, runtime key routing, the stage fullscreen API and the `D` drawer
  scroll are verified on a real desktop, not by static checks.

## GUI acceptance

Acceptance checklist for the three-surface UI. `ok` = checked in the static tree; `real WebView` =
needs a real WebView (no browser in the static environment).

| Criterion | Status | Evidence |
|---|---|---|
| control list == registry groups | ok | `RACK_LAYOUT`, `RACK_3D_IDS`, `RACK_ADVANCED_IDS` and `SCENE_LAYOUT` drive `buildRackControls()` / `buildSceneControls()` from `param_registry()`; every `PARAM_DOM_ID` legacy id is in `index.html` or built by `buildParamRow()`. |
| screenshots 1440×880 and 1120×720 | real WebView | The six-file set is in `docs/images/`, listed under *Screenshots* and in `docs/laptop-test.md` `### UI pass`. |
| #31/#107–#110 live behaviour preserved on new ids | real WebView | `#wbLiveStart`, `#wbLiveStop`, `#wbLiveState`, `#wbLiveRead`, `#wbDry`, `#wbClock`, `#wbMidiPort`, `#wbOscPort`, `#wbQuantise`, `#wbDevice`, `#wbPlay`, `#wbRewind`, `#wbBeat`, `#wbBpm`, `#wbLoop` exist and `liveControlsDisabled()` is unchanged; behaviour in WebKit not exercised by the static checks. |
| keys `Esc F G H Space ←/→ 1..9 1/2 D ?` | real WebView | Key branches present in the `keydown` handler (Stage branch before Show/Rack) and the `?` overlay's `Key │ Rack │ Show │ Stage` table matches; routing needs the real window. |
| nothing developer-only visible with the drawer closed | ok | Static DOM check: `#devDrawer` carries `hidden`, `[hidden]{display:none!important}` in `styles.css`, all developer-only ids (68, including `#devDrawer`) sit inside `#devDrawer`. |
| dead ids removed + `docs/gui.md` rewritten | ok | The dead/unwired controls removed by the cleanup (see CHANGELOG) are absent from `index.html`, `app.js` and `styles.css`; this design section describes the cleaned-up three-surface UI. |
| `node --check app/web/app.js` | ok | Exit 0, no output. |
| Selector audit: 0 missing, 0 duplicate ids | ok | Every JS `$('#…')` / `$$('#…')` / `setText('#…')` id selector resolves (static or runtime-created), 0 missing; `getElementById` count 0; `index.html` 194 static ids, 0 duplicates, tags balanced. |

**Follow-up (Rack wiring).** The Rack graph and settings follow-up landed after the UI pass: the
graph is now built by the backend per request (`owb_project::rack::rack_graph`, the `rack_graph`
command) from the registry values — `source → reflect → fit → xform (12-param transform stack) →
warp → project (camera) → scan`, with `motion.preset` tracks evaluated at the frame's beat and no
morph node — so the `▸ 3D transform` disclosure (`RACK_3D_IDS`: `xform.rx/ry/tz/sz`, `xform.sh_*`,
`warp.kind/amount/axis`, `cam.mode/yaw/pitch/dist/fov/ortho_h`) and `motion.preset`/`motion.amp`
are live. The same follow-up added the `⚙` Settings dialog (`#btnSettings` → `#settingsDialog`,
audio output device + preview raster/fps persisted in `settings.json`) and the Rack `Reset` button
(`#rackReset` → `reset_params`). The UI cleanup that followed removed the dead/unwired controls
(see CHANGELOG): the Rack Morph group (morph is a Show cue transition), the Show scene signal
rows and `▸ Edit scene`, the Show header `Open .owb` / `Save` buttons, the Export menu's
WAV/MP4 items, the Rack `selRes` / `selPlayFps` copies (Settings is the only control) and the
drawer's Raw camera section. The table above records the UI state as it was signed off.

## Known limits / next steps

- Rack UI covers the curated linear pipeline, now assembled by the backend per request
  (`owb_project::rack::rack_graph`: `source → reflect → fit → xform → warp → project →
  scan`, `motion.preset` tracks evaluated at the frame's beat, no morph node); custom graphs are
  edited as JSON. Its rows come from the registry (see "Parameters") and the 3D transform /
  camera rows and `motion.*` are live. There is no Morph group: morph is a Show cue transition,
  not an instrument operator, and `rack_graph` ignores `morph.*` ids. A future node canvas could
  expose arbitrary DAG wiring.
- **Live playback is wired; verified on Windows for WASAPI output and the OSC verbs
  (2026-12-26, `docs/windows.md` §11).** The Show *preview* transport still runs on the frontend's
  beat clock when you are not live; **Go live** hands the beat to `owb_project::Session` on an
  `owb-live` thread and drives the cpal sink (`owb-audio`), a MIDI clock (`MidirSource`) and the
  OSC session surface (see "Live playback" above). Verified on a Windows test laptop on 2026-12-26 (WASAPI
  `Speakers (Realtek(R) Audio)`, 0 underruns, 60.0 fps, 119.9 bpm measured; every OSC verb over
  real UDP; `docs/windows.md` §11, screenshot `docs/images/owb-gui-live-windows.png`). Audible:
  confirmed by ear on the laptop speakers (2026-12-26, the showcase looping live,
  `PLAYING · device · 120.0 bpm`, 0 underruns). Still unobserved: a DAW's MIDI clock 120 → 130 bpm
  change (the test machine has no MIDI port: `live_ports` is empty and `CLOCK = MIDI` is refused with
  the message that names the missing port), and Linux/ALSA audible playback. The dry path (no
  device, no MIDI) is covered by the six `issue_31_*` tests.
- The live configuration is deliberately modest: the OSC listener is loopback-only (127.0.0.1), a
  run's clock/bpm/device/quantise are fixed at **Go live** (change them and start again — the
  preview's BPM field edits the document, it does not re-tempo a running session), `oscPort` 0
  means off, and there is no live control-track recording or scene triggering. `live_stop` keeps
  the last snapshot, so the readout still shows where the playhead stopped. `G` toggles Go live /
  Stop in Show and Stage; the Show transport keeps its `#wbLiveStart`/`#wbLiveStop` buttons.
- The Show surface is the *timeline* view only: cue lengths/bpm/loop and the trigger map are
  editable and saved (rows the table cannot represent are kept verbatim as read-only
  pass-through rows), and the Look rows edit preview-only per-cue overrides. There is no control
  in the UI for adding, reordering or deleting cues, for Show scene signal overrides, or for
  `▸ Edit scene` (morph target/mode/sweep/ease) — the `.owb` cue/override engine commands are
  follow-ups, so those controls were removed rather than shown disabled. The cue's oscillation
  (graph, tube look, motion) is read-only in the drawer's Show facts.
- The Show/Stage preview always plays the photoreal CRT composite; the grayscale oracle raster
  stays an editor-only look (no `look` switch on `project_render`).
- Preview and pause call the uncached `CrtLook::render`, so the per-look tables are rebuilt
  every frame; wiring `CrtTables` / `render_with` into the `Engine` and the raw-bytes IPC path
  remain performance follow-ups.
- Native file dialogs and Wayland GPU compositing were not exercised in this locked, headless
  session; they use the standard Tauri dialog plugin and WebKitGTK stack. The GUI cannot run in a
  headless Linux build environment without GTK/WebKit, so graphical verification relies on the
  manual test run-sheet (`docs/laptop-test.md`) and the screenshots in `docs/images/`.
