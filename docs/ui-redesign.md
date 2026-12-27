# UI redesign — three surfaces (proposal)

**Status: v0.2 (2026-12-26) — all U1–U14 closed.** Companion to
[`live-design.md`](live-design.md) (§1 defines the three surfaces); this file is the interface
*proposal* — layout, control inventory, states, keys, implementation order. `U*` decisions are
recorded in §8. Existing element ids and labels are quoted so implementers can map the diff.

**Status note (2026-12-27):** the Rack Morph group (U13) was dropped because morph is a Show cue transition, and the dead/unwired controls have been removed from the app (see CHANGELOG).

**[`images/mockup-sheet.png`](images/mockup-sheet.png)** — contact sheet of all three surfaces (mockup v0.1):

![Rack surface](images/mockup-rack.png)

*01 Rack — Source · Shape · Scan · Look, one transport; Advanced collapsed; diagnostics behind `D`.*

![Show surface](images/mockup-show.png)

*02 Show — cue list, selected scene params, preview + beat transport, one Go live.*

![Stage output](images/mockup-stage.png)

*03 Stage — full-bleed output, one-line HUD (scene → next · bar · quantise · fps).*

## 0. Problems with the current UI

Measured on `app/web/index.html` (690 lines, 184 element ids; **36 buttons, 13 selects,
19 inputs/range sliders, 3 textareas** across the app) and the shipped screenshot:

- **Three products in one window** — the instrument, the sequencer (project workbench as a
  second full screen) and the diagnostics bench (Analyze tab: timings, budget bar, client
  telemetry, 6-metric grid, pipeline list, device profile card, session log, reading guide).
- **Everything visible at once, equal weight.** The Rack shows five numbered panels
  (`01 Source` … `05 Motion`) always expanded — 12 sliders, 5 selects, tabs — plus 3 view tabs,
  look tabs, profile and raster selects in the stage toolbar, three inspector tabs.
- **Two transports, two scope canvases, two OSD styles** — the editor and the workbench each
  carry their own transport, scope bezel, status lines and keyboard logic.
- **Configuration shown as primary controls** — the live strip exposes `dry`, `clock`,
  `MIDI port`, `OSC port`, `quantise`, `device`, `refresh` permanently; the normal action is
  one button.
- **Developer surfaces in user chrome** — graph JSON editor with Apply/Copy/Rebuild, trigger
  "Fire" buttons, pipeline DAG, session log, the "READING THE DISPLAY" guide, scope caption
  chips, numbered panel badges.
- **Naming drift** — `Project`/`Editor` toggle, `RACK`/`CUSTOM` chip, "workbench", "signal
  rack", "stage" (the centre column is called `stage` in HTML and holds debug views).
- **Dead or duplicate controls** — `selPlayFps` vs preview path, `wbRewind` vs `btnReset`,
  `projectNameSide` vs `projectName`, `factNodes` vs `pipelineCount`, `btnTubeReset` vs the
  defaults it never reflects.

Goal: **three surfaces, each with one spine and one primary action**, with *the Rack rendered
from the shared parameter registry* (live-design §4) so every visible control is automatable
by definition and nothing else is visible.

## 1. Principles

1. **One surface at a time.** Rack (play/author a picture), Show (run the `.owb` timeline),
   Stage (perform it, no chrome). Mode switch in the top bar: `Rack | Show`; Stage is entered
   from Show (or Rack) with one key/button.
2. **Only parameters and content.** Anything that is not a registry parameter, a source, a
   scene/cue/trigger, or a transport control is either *Advanced* (a disclosure) or the
   *Developer panel* (`D`), never a default view.
3. **One primary action per surface**: Rack → **Export**; Show → **Go live**; Stage → none
   (visuals only).
4. **The picture is the hero.** The scope keeps the largest area on every surface; the bezel
   and OSD stay (instrument identity), decorative chips and labels go.
5. **One transport.** Same widget, same keys, on Rack and Show — differing only in the time
   axis (frames vs beats).
6. **Keyboard-first, discoverable**: shortcuts on a `?` overlay, hints not permanently in the
   status bar.
7. **States designed**: first run / empty, loading, error, running, live, off-air.
8. **Signal vs screen are separated — visibly and by contract.** The Rack's rail reads as two
   master blocks: **SIGNAL** (Source · Shape · Scan — these change the XY audio a host will
   automate) over a hairline, then **SCREEN · preview only** (Look — CRT appearance, never an
   audio sample). `live-design.md` §4.1 defines the class rules; the instrument plugin exposes
   signal-class parameters only. The UI makes the class obvious instead of hiding it.

## 2. App shell (all surfaces)

```
┌──────────────────────────────────────────────────────────────────────────────────────┐
│ ◉ OWB     [ Rack │ Show ]   untitled.owb                 Open   Save   Export ▾  ⬤   │ 40px
├──────────────────────────────────────────────────────────────────────────────────────┤
│                                                                                      │
│   surface content                                                                    │
│                                                                                      │
├──────────────────────────────────────────────────────────────────────────────────────┤
│ ● Ready · 512² · ideal-dc                                                       0.1.0 │ 26px
└──────────────────────────────────────────────────────────────────────────────────────┘
```

- **Top bar**: wordmark (mark only + `OWB`; drop the SVG logo block / eyebrow / `<h1>`),
  mode switch `Rack | Show` (replaces `btnProjectView`/`btnProjectViewLabel`), one context
  label (source name in Rack / `.owb` name in Show — replaces `projectName`,
  `projectState`, `wbName`, `wbPath`, `projectNameSide`), `Open`, `Save`, `Export ▾` (primary
  accent; replaces `btnExport` "Export PNG" and becomes a small menu: *PNG frame, WAV clip,
  MP4 clip…* — see U5), status pill (`statusPill`/`statusText`).
- **Status bar**: one message (`footMsg` + `footDot`), the context value that matters
  (`512² · ideal-dc` or `beat 5.25 · cue 2`), and the version (`footVersion`). Keyboard hints
  and the `owb-core · deterministic` tagline go behind `?`.
- **Drops**: brand eyebrow text, `RACK`/`CUSTOM` chip (`projectState`), footer kbd-hints row,
  footer tagline.

## 3. Surface A — Rack (instrument / author)

```
┌──────────────────────────────────────────────────────────────────────────────────────┐
│ ◉ OWB     [ Rack │ Show ]   text — "OWB"                              Open  Save  Export ▾│
├──────────────────────┬───────────────────────────────────────────────────────────────┤
│ SIGNAL               │                                                               │
│  SOURCE              │                    ┌──────────────────────┐                   │
│   [ Text │ File ]    │                    │                      │                   │
│  ┌────────────────┐  │                    │       S C O P E      │                   │
│  │ OWB            │  │                    │                      │                   │
│  └────────────────┘  │                    └──────────────────────┘                   │
│   Height     ▭──● 1.00│                  ● 512² · ideal-dc · frame 17 / 120          │
│                      │                                                               │
│  SHAPE               │                                                               │
│   Fit margin ▭──● 0.08                                                               │
│   Rotate     ▭──● 0°                                                                 │
│   Scale      ▭──● 1.00                                                               │
│   Offset X ▭──●   Y ▭──●                                                             │
│   ▸ 3D transform     Rx·Ry·Rz · Tz · Sz · shear · camera                             │
│                      │                                                               │
│  MOTION              │                                                               │
│   Preset    [ Tumble ▾ ]                                                             │
│   Amount     ▭──● 0.10                                                               │
│                      │                                                               │
│  MORPH               │                                                               │
│   t          ▭──● 0.00                                                               │
│   Target    [ variant ▾ ]                                                            │
│                      │                                                               │
│  SCAN                │                                                               │
│   Samples    ▭──● 1600                                                               │
│   Order     [ Solve ▾ ]                                                              │
│ ─────────────────────│                                                               │
│ SCREEN  preview only │                                                               │
│  LOOK                │                                                               │
│   Exposure   ▭──● 3.60                                                              │
│   Bloom      ▭──● 0.35                                                              │
│   Halation   ▭──● 0.06                                                              │
│   Persistence▭──● 0.04                                                              │
│                      │                                                               │
│ ▸ Advanced           │                                                               │
├──────────────────────┴───────────────────────────────────────────────────────────────┤
│  ▶  ─────────●────────────────────────────────   frame 17 / 120 · 0.283 s           │ 44px
└──────────────────────────────────────────────────────────────────────────────────────┘
```

**Left column** (≈ 300 px, one scroll, no numbers, no badges, no right inspector). Two
**master blocks**, per `live-design.md` §4.1 — **SIGNAL** = parameters that change the emitted
XY audio (the instrument's host params), **SCREEN** = parameters that only change the simulated
display (never host params of the instrument):

| Group | Ctrl class | Controls (visible) | Registry ids | Replaces |
|---|---|---|---|---|
| **SIGNAL → Source** | Scene state | `Text │ File` segmented (`sourceTabs`); text box (`srcText`, max 80); `Height` (`pHeight`) or the file drop (`fileDrop`, `filePath`, `btnPickSource`, `fileKindBadge`) | not parameters — Scene state | `01 Source` |
| **SIGNAL → Shape** | signal | Fit margin, Rotate, Scale, X offset, Y offset (`pMargin`, `pRot`, `pScale`, `pTx`, `pTy`); `▸ 3D transform` disclosure (closed): Rotate X/Y/Z, Translate Z, Scale Z, Shear XY/XZ/YZ, Warp kind/amount/axis, Camera (mode, yaw, pitch, dist, fov, ortho height) | `fit.margin`, `xform.rz/sx/sy/tx/ty`; disclosure: `xform.rx/ry/rz/tz/sz/sh_*`, `warp.*`, `cam.*` | `02 Geometry` + `03 Warp` (live-design §4.2) |
| **SIGNAL → Motion** | signal + Scene state | `Preset` select (`motionPreset`: off · sway · spin_x/y/z · tumble · orbit · bob · pulse · roll · flip_x/y · wobble); `Amount` slider (`pAnimAmt`) | `motion.preset` (Scene state), `motion.amp`; period/phase in Advanced | `05 Motion` (live-design §4.2.1) |
| **SIGNAL → Morph** | signal + Scene state | `t` slider (`morphT`); `Target` select (`morphTarget`: `variant` / oscillation name); `▸ mode · sweep` row (`morphMode`, `morphSweep`) | `morph.t`; `morph.target`, `morph.mode`, `morph.sweep` are Scene state | *new* (live-design §4.3) |
| **SIGNAL → Scan** | signal | Samples (`pSamples`), Order (`pOrder`) | `scan.samples`, `scan.order` | part of `04 Scanner` |
| — hairline — | | `SCREEN` master header + `preview only · never in the audio` caption | | *new* |
| **SCREEN → Look** | screen | Exposure, Bloom, Halation, Persistence (`pExposure`, `pBloom`, `pHalo`, `pPersist`) | `look.exposure`, `look.bloom`, `look.halo`, `look.persistence` | **moved out of the inspector `Tube` tab** |
| **▸ Advanced** (disclosure, closed by default) | mixed | **signal:** Motion period/phase (`motion.period_beats`, `motion.phase`) + Loop length (`pLoop`); Blank samples (`pBlankN`), Budget (`pAlloc`); camera raw vectors (`cam.eye/target/up`). **screen:** Blanking (`pBlank` — `HardJump`/`ZBlank` only toggles `Frame.z`), Look type `Scope │ Oracle` (`lookTabs`), Profile (`selProfile`), Raster (`selRes`), Preview fps (`selPlayFps`), Reset tube defaults (`btnTubeReset`) | `motion.period_beats/phase`, `motion.loop`, `scan.blank_samples`, `scan.budget`, `cam.eye/target/up` · `scan.blanking`, `look.kind`, `profile`, `render.raster`, `render.preview_fps` | `05 Motion` rows, rest of `04 Scanner`, stage toolbar selects, `Tube` facts/reset, raw camera |

`inst.*` parameters (output gain, glide, pitch mode) are not on this screen: the Rack authors
the picture; the instrument's audio settings live in the `owb-instrument` plugin editor/DAW.
Note that the prototype's `owb-plug` param currently named `exposure` is that audio gain
(`inst.gain`) — the real CRT exposure is the screen-class `look.exposure` above.

**Centre**: one scope canvas (`scopeScreen`/`scopeImg`/`scopeCanvas`), the bezel, the OSD
(`osdChannel`, `osdRes`, `osdFrame`, `osdProfile`, `osdLook`), and **one status line** under
it (`● 512² · ideal-dc · frame 17 / 120`). No caption chips (`capPhosphor`, `capEnergy`,
`10 × 8 graticule`), no pane-label row, no view tabs, no debug pane.

**Transport** (44 px): Play/Stop (`btnPlay`) + frame scrubber (`timeline`) + readout
(`frame N / M · seconds`). Step/reset become keyboard (`← → Home`); `btnReset`/`btnPrev`/
`btnNext` disappear from chrome (still in `?`), `rateReadout` folds into the scope status line.

**Developer panel (`D`, overlay drawer on the right, not a tab)**: timings (`mTotalMs`,
`mEvalMs`, `mCrtMs`, `mAdvanceMs`), budget bar (`mBudgetPct`), client strip (`mIpcMs`,
`mApplyMs`, `mDecodeMs`, `mLiveFps`), metric grid (`mSamples`, `mScopeFps`, `mSeam`, `mNodes`,
`mPeak`, `mLit`), pipeline (`pipeline`), device profile card (`profileName`…`profileTau`),
session log (`sessionLog`), reading guide, debug trace canvas (`debugCanvas`, legend,
`debugTooltip`), graph JSON editor (`projectJson`, `btnApplyJson`, `btnCopyJson`,
`btnRebuildRack`, project facts `factNodes`, `factSink`, `factPath`), `errorClose` detail
dump. Nothing here is on screen unless `D` is pressed.

## 4. Surface B — Show (`.owb` timeline / VJ)

```
┌──────────────────────────────────────────────────────────────────────────────────────┐
│ ◉ OWB     [ Rack │ Show ]   showcase.owb                       Open .owb  Save  Export ▾│
├───────────────────────────────┬───────────────────────────────────┬──────────────────┤
│ CUES                   + cue  │                                   │ SCENE  intro     │
│ ───────────────────────────── │                                   │ ──────────────── │
│ 1  intro     0.0    16   cut  │         ┌───────────────┐         │ Exposure  ▭──●   │
│ 2  morph    16.0     8   blend│         │   (preview)   │         │ Bloom     ▭──●   │
│ 3  outro    24.0     8   morph│         └───────────────┘         │ …                │
│                               │                                   │ ▸ Edit scene     │
│                               │    beat 5.25 / 40.0   cue 2 · 38% │ ▸ Triggers       │
│                               │                                   │ ▸ Advanced       │
├───────────────────────────────┴───────────────────────────────────┴──────────────────┤
│ ▶  ⟲  ───────────●───────────────────────────────────  3/3 ✎   │ ● LIVE · cue 2    │
│                                                        [ Go live ]  [ Stop ]         │
└──────────────────────────────────────────────────────────────────────────────────────┘
```

- **Cue list** (the only always-visible data): scene name, start beat, length, transition —
  the current `wbCueTable` minus the Ease column (shown in *Edit scene*), with `+ cue`,
  reorder via **Edit** (`✎`, U4) and click-to-select. The selected row highlights what the
  preview shows at the scrub position. A row would mark `◇` when its oscillation carries its own
  morph (live-design §4.3); no marker is drawn today.
- **Centre**: one preview scope (`wbCanvas`, bezel + OSD reused from Rack: cue name, resolution,
  beat, profile, ms) + one beat readout line (`beat 5.25 / 40.0 · cue 2 · transition 38%`).
  `wbMsg` explanatory paragraph is deleted; a first-run hint appears only while no `.owb` is
  open.
- **Right column**: `SCENE <name>` — the selected cue's parameters as the **same registry
  form** as Rack (source/look/motion overrides in `▸ Edit scene`), `▸ Triggers` disclosure
  (table: `on` (note/cc/osc/audio), value, action, target — editable, `+ row`, save; the per-row
  **Fire** buttons move to the developer panel), `▸ Advanced`. Overrides are shown with their
  class: **screen** (look) edits only the preview; **signal** (geometry, motion, samples,
  transition) would also change audio if the show emits any (live-design §4.1) — screen params
  are the show plugin's host params, since its output is the picture. Graph JSON textarea
  (`wbCueGraph`) and cue facts (`wbCueProfile`, `wbCueMotion`, `wbCueLook`, `wbCueBeats`,
  `wbCueOsc`, `wbCueNodes`) are removed from the default view (facts → dev panel).
  The scene form's signal rows include **`Morph t`** (when the oscillation has a morph) — the
  cue-local morph sweep and `target/mode` live under `▸ Edit scene`.
- **Transport row**: play/pause (`wbPlay`), rewind (`wbRewind` → key `Home`), beat scrub
  (`wbBeat`), readout (`wbBeatRead`, `wbCueRead`, `wbTransRead`), and the **one live control**:
  `Go live` / `Stop` + a 1-line status (`● LIVE · cue 2 · beat 5.25` or `off`). The eight
  configuration fields (`wbDry`, `wbClock`, `wbMidiPort`, `wbRefreshPorts`, `wbOscPort`,
  `wbQuantise`, `wbDevice`, `wbLiveRead` blurb) move into `▸ Advanced` (openable while live;
  the status line names the clock: `LIVE (MIDI, quantise bar)`).
- **Header**: `.owb` name, `BPM` and `loop` (both stay visible — they are the show's tempo
  contract; `wbBpm`, `wbLoop`), `Open .owb`, `Save` (`wbOpen`, `wbSave`).
- No `LIVE OFF` tag chip; the status line carries state.

## 5. Surface C — Stage (performance)

```
┌──────────────────────────────────────────────────────────────────────────────────────┐
│                                                                                      │
│                                                                                      │
│                           full-bleed scope (square or 16:9)                          │
│                                                                                      │
│                                                                                      │
│                                                                                      │
│  ● LIVE   intro → morph     bar 3.2 / 16    Q bar                                    │  HUD
└──────────────────────────────────────────────────────────────────────────────────────┘
```

- Full-bleed canvas, no bezel chrome, no top bar, no status bar; black background around the
  raster (letterbox for non-square rasters).
- **HUD** (one 12-px line, bottom-left, auto-fade after 5 s, `H` toggles): live dot, current
  scene → next scene, bar/beat, quantise mode, fps. `Esc` exits to the surface it was entered
  from (Show or Rack); `F` toggles OS
  fullscreen; `Space` play/pause; `→`/`←` next/previous cue (quantised); `G` Go live toggle;
  `1..9` jump to cue; `D` dev overlay (same drawer).
- Errors: a small red corner badge with the message (`alert` for screen readers only when the
  stage has focus); a dead render never blanks the screen silently — last good frame stays.

## 6. States

| State | Rack | Show |
|---|---|---|
| **First run** (no project) | Text `OWB` pre-filled and rendered (as today), focus in the text box; one hint line "Type text, or choose a file" | Empty preview with `Open a .owb` as the primary action; cue list empty state with one representative row + `+ cue` |
| **Loading / compiling** | Scope keeps last frame, status pill `Rendering…` | Same, `Loading cue…` on the selected row |
| **Error** | one shared `errorBanner` (kept, role=alert) fixed above the status bar, visible over Rack/Show/Stage, with the message + "Details" → dev drawer | Same; bad `.owb` names the file and the line |
| **Running** | Transport shows stop glyph, status pill `Rendering` | `Preview beat clock` label in transport |
| **Live** | (Rack has no live mode; `Go live` only exists in Show — U1) | Status `● LIVE (clock, quantise)`, `Stop` enabled, `Go live` disabled, advanced editable |
| **Stage** | — | HUD on top of full-bleed canvas |

## 7. Keyboard map

| Key | Rack | Show | Stage |
|---|---|---|---|
| `Space` | play/pause | play/pause preview | play/pause |
| `←` `→` | step frame ±1 | step beat ±1 | prev/next cue |
| `Home` | frame 0 | beat 0 | beat 0 |
| `1`/`2` | switch surface Rack/Show | switch surface Rack/Show | jump to cue 1..9 |
| `E` | Export menu | Export menu | — |
| `G` | — | Go live / Stop | Go live / Stop |
| `F` | enter Stage (Rack preview) | enter Stage | OS fullscreen toggle |
| `Esc` | close overlay / blur field | exit Stage | exit Stage |
| `D` | developer drawer | developer drawer | developer drawer |
| `?` | shortcut overlay | shortcut overlay | shortcut overlay |
| `S` (hold) | solo the font/field? — dropped | — | — |

(Implemented in one key handler shared by all surfaces; the current per-screen handlers are
combined.)

## 8. UI decisions — all DECIDED as recommended (2026-12-26; U12–U14 too)

| # | Question | Options | Recommendation | Status |
|---|---|---|---|---|
| U1 | Where does **Go live** live? | Show only / also a Rack button (play the rack live) | Show only in 0.2; Rack's play stays the preview transport; instrument live comes via the plugin | **DECIDED** |
| U2 | **Look** group placement | left column group `04 Look` (as drawn) / strip under the scope | left column (one column of parameters; keeps the scope + transport clean) | **DECIDED** |
| U3 | **Profile** selector (`ideal-dc` etc.) | Advanced / visible / scene parameter | Advanced (rarely changed; a scene may still pin it) | **DECIDED** |
| U4 | **Cue list editing** | inline edit + reorder / drag & drop | inline `+ cue`, delete, ◀ ▶ reorder buttons; drag later | **DECIDED** |
| U5 | **Export menu** | PNG only + CLI for the rest / menu with PNG, WAV, MP4, range | PNG frame + WAV clip first, MP4 via existing offline path; full dialog later | **DECIDED** |
| U6 | **First-run copy** | pre-filled `OWB` / empty + hint | as today (pre-filled `OWB`) — already an inviting screen | **DECIDED** |
| U7 | **Stage scope** | Show only / any surface with `F` | from Show; Rack `F` = full-screen preview too | **DECIDED** |
| U8 | **Developer drawer** in release builds | hidden toggle / menu item / absent | `D` always available; documented in `?`; hidden from menus | **DECIDED** |
| U9 | **Keep device look** as a host param in plugins? | yes (automatable) / scene-only | scene-only, exposed in `Advanced` | **DECIDED** |
| U10 | **Contrast / sizing** | WCAG AA target (4.5:1 body text) | yes — the earlier UI pass already raised the faint tokens to AA | **DECIDED** |
| U11 | **How loud is the signal/screen split in the Rack?** | master headers `SIGNAL` / `SCREEN preview only` + hairline (as mockup) / same rail unmarked, class only in the plugin / two sub-tabs inside the rail | master headers + hairline + caption — the split is a product rule (live-design §4.1), cost is ~24 px of rail | **DECIDED** |
| U12 | **Where do the 3D transform controls live?** | `▸ 3D transform` disclosure inside Shape (as mockup) / a fourth full group in SIGNAL / all in `▸ Advanced` | disclosure under Shape — 2D quick set stays; 3D stack is one click away, signal-class and automatable | **DECIDED** |
| U13 | **Where does Morph live on the Rack?** | SIGNAL group between Shape and Scan (as mockup) / inside Shape / Advanced only | own SIGNAL group — it is the headline new operator (§4.3), one slider + one target select | **DECIDED** |
| U14 | **Where does Motion live on the Rack?** | own SIGNAL group `Motion` (preset + amount) between Shape and Morph (as mockup) / inside Shape / Advanced only | own group — "animate a static input" is the core promise (§4.2.1); period/phase and custom tracks under Advanced | **DECIDED** |

## 9. What is kept (identity)

Brand mark + `OWB`; graphite panels with P31 green accent; the physical tube bezel, 10×8
graticule and in-screen OSD (font, phosphor glow, scanlines); the instrument feel of sliders
and numeric readouts; the segmented control look. The redesign removes *chrome and
telemetry*, not the identity.

## 10. Inventory → disposition (complete)

| Current element (id) | Disposition |
|---|---|
| `sourceTabs`, `srcText`, `pHeight`, `heightHint` | keep in **Source** (`heightHint` shows inside Advanced where Height lives when Fit present) |
| `fileDrop`, `fileKindBadge`, `filePath`, `btnPickSource` | keep in **Source** (file mode) |
| `pMargin`, `pRot`, `pScale`, `pTx`, `pTy` | keep in **Shape** |
| `pSamples`, `pOrder` | keep in **Scan** |
| `pWarp`, `pWarpAmt`, `warpAxis` (+ `warpAmountRow`, `warpAxisRow`) | **Advanced** |
| `pAlloc`, `pBlank`, `pBlankN` | **Advanced** |
| `pAnim`, `pLoop` (+ `panel-note`) | **Advanced** (note dropped; behaviour documented in `?`) |
| `viewTabs` (Scope/Split/Debug), `paneDebug`, `debugCanvas`, `debugLegend`, `debugTooltip`, `debugSamples`, `debugEmpty` | **Developer drawer** only |
| `selProfile`, `selLook`/`lookTabs`, `selRes` (stage toolbar) | **Advanced** (Look as `look.kind` in the Look group's advanced) |
| `scopeImgs`/`scopeScreen`/OSD (`osdChannel`, `osdRes`, `osdFrame`, `osdProfile`, `osdLook`), bezel, screen effects | keep (Rack + Show preview) |
| caption chips (`capPhosphor`, `capEnergy`, `10 × 8 graticule`) | removed |
| `pane-label` rows ("CH 1 XY", "DEBUG FRAME TRACE") | removed |
| `errorBanner`, `errorMsg`, `errorClose` | keep (Rack + Show + Stage; fixed above the status bar) |
| `btnReset`, `btnPrev`, `btnPlay`, `btnNext` | `btnPlay` kept; `btnReset`/`btnPrev`/`btnNext` removed from chrome (keys `Home`, `←`, `→`); `btnNext` removed |
| `timeline`, `frameReadout`, `timeReadout`, `rateReadout` | scrub + `frame N / M · s`; `rateReadout` → scope status line |
| `selPlayFps` | **Advanced** |
| Inspector: `inspTabs` (Analyze/Tube/Project) | tabs removed |
| `mTotalMs`, `mEvalMs`, `mCrtMs`, `mAdvanceMs`, `mBudgetPct`, `budgetFill`, `mIpcMs`, `mApplyMs`, `mDecodeMs`, `mLiveFps` | **Developer drawer** |
| `mSamples`, `mScopeFps`, `mSeam`, `mNodes`, `mPeak`, `mLit`, `pipeline`, `pipelineCount` | **Developer drawer** |
| `profileName`, `profileDesc`, `profileFs`, `profileCoupling`, `profileTau`, `profileTag` | **Developer drawer** |
| `sessionLog` | **Developer drawer** |
| `guide` ("Reading the display") | **Developer drawer** |
| Tube swatch, tube note, `factComposite`, `factGraticule`, `factVignette`, `factCurvature`, `factBloomSigma`, `factHaloSigma`, `lookTag` | **Developer drawer** (facts) |
| `pExposure`, `pBloom`, `pHalo`, `pPersist`, `btnTubeReset` | **Look** group (sliders); `btnTubeReset` → **Advanced** |
| `projectJson`, `btnApplyJson`, `btnCopyJson`, `btnRebuildRack`, project facts (`projectNameSide`, `factNodes`, `factSink`, `factPath`, `projectModeTag`, `projectHead`) | **Developer drawer** |
| `projectState` (`RACK`/`CUSTOM` chip), brand eyebrow, `h1` block | removed (identity mark only) |
| `btnProjectView`/`btnProjectViewLabel` | becomes the `Rack │ Show` mode switch |
| `btnOpen`, `btnSave`, `btnExport` | top bar `Open`, `Save`, `Export ▾` |
| `statusPill`/`statusText` | top bar status pill (kept) |
| Workbench: `wbOpen`, `wbSave`, `wbName`, `wbPath`, `wbBpm`, `wbLoop` | Show header (name, BPM, loop, Open, Save); `wbPath` → tooltip of the name |
| `wbCueTable`, `wbCueCount`, `wbBeat`, `wbBeatRead`, `wbCueRead`, `wbTransRead`, `wbPlay`, `wbRewind` | Show: cue list + transport (rewind = `Home` key instead) |
| `wbCanvas`, `wbScreen`, `wbEmpty`, OSD (`wbOsd*`), `wbMsg` | preview scope; `wbMsg` deleted (first-run hint only) |
| `wbLiveState`, `wbLiveRead`, `wbLiveStart`, `wbLiveStop` | transport: `Go live` / `Stop` + 1-line status (labels change per state) |
| `wbDry`, `wbClock`, `wbMidiPort`, `wbRefreshPorts`, `wbOscPort`, `wbQuantise`, `wbDevice` | **Advanced** (Show) |
| `wbCueOsc`, `wbCueProfile`, `wbCueMotion`, `wbCueLook`, `wbCueBeats`, `wbCueTrans`, `wbCueNodes`, `wbCueTag`, `wbCueGraph` | **Developer drawer** (cue facts + graph JSON), except beats/length shown in cue list |
| `wbTrigTable`, `wbTrigTag`, `wbAddTrigger`, `wbSaveTrig` (+ Fire buttons) | `▸ Triggers` disclosure; Fire buttons → developer drawer |
| `footDot`, `footMsg`, `footVersion` | status bar kept; kbd hints + tagline → `?` overlay |

## 11. Implementation order (align with `live-design.md` §11)

| Phase | Content | Exit |
|---|---|---|
| Shell | top bar, status bar, `Rack │ Show` switch, `?` overlay, `D` drawer skeleton (hidden panels moved, nothing deleted yet) | no visual regression in default views; old ids still reachable in the drawer |
| **Rack** per §3 | registry-driven left column, SIGNAL / SCREEN master blocks, 3D transform disclosure + Motion group (3D presets) + Morph group, Advanced disclosure, one transport, Look moved; remove dead chrome | default Rack shows only SIGNAL (Source/Shape▸3D/Motion/Morph/Scan) + SCREEN (Look) + scope + transport; `motion.preset = spin_x` visibly rotates the frame about X and changes the WAV; registry test proves no screen-class id in the instrument host list; `morph.t`, `xform.rx/tz/sz`, `cam.*` reachable as params; `cargo test` + `node --check`; screenshot at 1440×880 and 1120×720 |
| **Show** per §4 | cue list, scene form, Triggers disclosure, Go live + status line, Advanced (live config) | existing #31/#107–#110 behaviour preserved; live strip tests re-pointed to new ids |
| **Stage** per §5 + key handler unification + states (§6) | Stage surface, one key handler, states | full-bleed stage at 60 fps preview, keys work in all surfaces |
| Docs (`docs/gui.md` rewrite of design table), remove dead ids/CSS, screenshot refresh, CHANGELOG | docs and changelog update | docs match UI; no orphan CSS rules |

In the delivery order of `live-design.md` §11: the shell and Rack phases are Rack-side (shared
with the parameter-registry work), the Show phase is Timeline-side (show model / UI trim), and
the Stage phase is part of the UI trim.

## 12. Non-goals for this pass

Themes (light mode), mobile/touch layout, drag-and-drop timeline, an in-app graph editor,
plugin editor windows (see `live-design.md` §5.4), changing the visual identity tokens.
