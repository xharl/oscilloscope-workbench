# OWB GUI review — `feat/gui-refactor` @ `c936338`

Date: 2026-12-28
Host: ThinkPad T530, EndeavourOS (Arch), kernel 7.3.11-arch1-2, rustc 1.101.0 (4fe83d837 2026-12-22)
Commit: `c936338` ("merge task/showcase: w11"), `feat/gui-refactor` = `origin/feat/gui-refactor`
Scope: UI only (layout, rendering, keyboard, state/feedback, accessibility). Backend/code review is
out of scope except where a UI defect is caused by the command layer.

## Build & gates (all green at c936338)

`cargo fmt --all -- --check`, `cargo build --workspace`, `cargo test --workspace` (1481 passed, 0 failed),
`cargo test -p owb-control --features link` (191 passed, 1 ignored), `owb selftest` (ALL PASS 9/9),
`crt_profile --quick` at 256² and 512² (max |Δ| = 1 LSB), CLI determinism smokes (byte-identical across runs),
`app/src-tauri cargo test` (124 passed), release + debug `owb-gui` build OK (2 warnings).
The scripted rows of `docs/laptop-test.md` all pass. The defects below are UI quality issues that the gates do
not cover.

## Method

Two harnesses, every finding tagged with where it was reproduced:

- **REAL** — release `owb-gui` (WebKitGTK) on the live X session (`DISPLAY=:1`, 1440×872, window resized with
  `xdotool windowsize` to 1240 / 1120 wide), driven with xdotool clicks/keys and `import` screenshots, read back
  with vision + tesseract OCR.
- **HARNESS** — Playwright Chromium against `app/web` with a mock Tauri bridge (`~/.hermes/cache/scratch/owb-qa/mock_bridge.js`)
  modelling every `invoke` command with the real payload shapes. Viewports 1440×872, 1440×720, 1366×768,
  1240×872, 1120×720. ~90 scripted probes (`probes_*.py`), all recorded in `res_*.json`.
- **CODE-READ** — source inspection only, not reproduced in a UI run (clearly marked).

Severity: **S1** blocks/unusable, **S2** major, **S3** minor, **S4** cosmetic.

Evidence directory: `~/.hermes/cache/scratch/owb-qa/` (scripts, JSON results, real-app PNGs).

## Summary

| # | Sev | Title | Status |
|---|---|---|---|
| 1 | S2 | Rack D/E/F right column clipped below ~1400 px (minWidth 1120) | REAL + HARNESS |
| 2 | S2 | Rack left column overflows into the status strip in FILE source / Mixer FILE (1440×872); vertical overflow at ≤768 height | REAL/HARNESS |
| 3 | S2 | SEQ readouts freeze during preview playback (beat readout, slider, carriage, OSD) | HARNESS + CODE |
| 4 | S2 | SEQ at 1120 wide clips the right column and the last cue card | REAL |
| 5 | S2 | SEQ "AFTER THIS CUE" list clipped in the real app at 1440×872 (last 2 rows cut) | REAL |
| 6 | S2 | Trigger Map sheet does not own the keyboard (Space/1/D/L leak behind it) | HARNESS + CODE |
| 7 | S2 | `?` stacks Key Map over Settings/Render; Esc closes the wrong layer | REAL + HARNESS |
| 8 | S2 | Right-click on SEQ Len/Beats/BPM knobs resets to build-time placeholders and mutates the project | SUBAGENT + CODE |
| 9 | S2 | Opening .osc / graph JSON while Rack is audibly playing leaves the play thread running | CODE-READ |
| 10 | S2 | In-flight cue-edit reply wipes concurrent BPM/LOOP/trigger edits and clears dirty | CODE-READ |
| 11 | S3 | SEQ header LCD text overlaps CUE metadata on WebKit | REAL |
| 12 | S3 | SEQ brand badge dark-on-dark (contrast 1.16:1) | REAL + HARNESS |
| 13 | S3 | SEQ fonts below the documented ≥ 9 px minimum (7.5 / 8 / 8.5 px) | HARNESS + CODE |
| 14 | S3 | "Shift = 10× finer" undone by the set_param reply snapping to spec.step | HARNESS |
| 15 | S3 | Focused range scrubbers swallow every surface shortcut | HARNESS + CODE |
| 16 | S3 | Space on a focused Rack LCD/glyph opens the editor AND toggles playback | HARNESS + CODE |
| 17 | S3 | Cancelling MIDI learn leaves the Rack LCD stuck on "… / move a CC" | HARNESS |
| 18 | S3 | Knob contract gaps: Enter / value-slot click / horizontal drag do nothing | HARNESS + CODE |
| 19 | S3 | Modal sheets neither take focus nor trap Tab | HARNESS |
| 20 | S3 | SEQ upper-deck knobs overlap/overflow at 1120 wide | SUBAGENT |
| 21 | S3 | 3D Transform disclosure overlaps the status strip at ≤768 height | SUBAGENT |
| 22 | S3 | Nameplate LCD overflows under the header keys at 1120 wide | SUBAGENT + REAL |
| 23 | S3 | Disabled SEQ Play / Go Live / disabled fields look fully active | HARNESS + CODE |
| 24 | S3 | LCD editor loses focus to `<body>` when it closes | HARNESS + CODE |
| 25 | S3 | Live run not locked: Prev/Next, arrows, L and rail clicks still act during LIVE | CODE-READ |
| 26 | S3 | BPM/LOOP edits are not applied to SEQ preview until SAVE | CODE-READ |
| 27 | S3 | confirmDiscard() accepted but the old dirty SEQ document is kept (loading .osc/JSON from SEQ) | CODE-READ |
| 28 | S3 | SEQ SAVE accepts a `.osc` path and writes an `.owb` project into it | CODE-READ |
| 29 | S3 | Transition BEATS knob max 64 silently truncates longer loaded transitions | CODE-READ |
| 30 | S3 | Custom/loaded graph ignored by audible play, rack_play_update and the Rack render job | CODE-READ |
| 31 | S3 | MIDI learn leaves a stale backend arm after a refused/unbound context-menu click | CODE-READ |
| 32 | S3 | Failed live_stop leaves the UI stuck in LIVE | CODE-READ |
| 33 | S3 | Trigger-map inputs have no accessible names | HARNESS |
| 34 | S3 | Click targets below 24×24 px (WCAG 2.5.8) | HARNESS |
| 35 | S3 | "Music bed" summary has no focus indicator | HARNESS |
| 36 | S4 | +ROW in the trigger map works with no project and marks dirty → spurious discard prompt | HARNESS |
| 37 | S4 | SEQ bar readout off-by-one at beat == total (`BAR 18.1 / 17` at 68 beats) | HARNESS + CODE |
| 38 | S4 | Stage HUD hardcodes 4 beats per bar (differs from `doc.meter`) | HARNESS + CODE |
| 39 | S4 | Rack surface rocker ArrowRight drops focus to `<body>` | HARNESS |
| 40 | S4 | LCD editor input stays 5ch wide for long values (Rack source text) | HARNESS + CODE |
| 41 | S4 | Knob `setValueSilent` can store a value above `max` after snapping | SUBAGENT |
| 42 | S4 | Min-anchored snapping drifts registry defaults (`resample.max_step` 0.0101, `source.height` 1.01) | SUBAGENT |
| 43 | S4 | Knob `End` stops short of max when range is not a multiple of step | SUBAGENT |
| 44 | S4 | `lcd.typeValue()` permanently replaces the LCD's own onCommit | SUBAGENT |
| 45 | S4 | `parseNumber` accepts leading-number prefixes (`12abc` → 12), rejects comma decimals | CODE-READ |
| 46 | S4 | Dead CSS selectors (`.rk-panel--scr`, `.rk-plate`, `.sd-look-span`, `.pl-lcd--wide`) | SUBAGENT |
| 47 | S4 | Drawer Session Log misses banner-only errors (e.g. failed .owb open) | HARNESS |
| 48 | S4 | Rocker visual state not rolled back when onChange refuses (cancel discard) | CODE-READ |

## Layout & rendering

### 1. Rack right column clipped below ~1400 px (S2) — REAL
Rack at 1240 wide: D SCAN / E SCREEN·LOOK / F OUTPUT are cut off mid-panel (~half the column missing);
at 1120 (Tauri `minWidth`) only slivers are visible. No horizontal scrollbar — clipped by
`.rk-surface { overflow: hidden }`.
Cause: `app/web/rack.css:68` fixed `grid-template-columns: 340px 668px 330px` (1378 px of tracks + gaps),
no width media query anywhere in CSS.
Evidence: `real-rack-1240.png`, `real-rack-1120.png`; Chromium at 1240 measured `.rk-col--right` left 1079 →
right 1409 (40 offscreen nodes).

### 2. Rack left column overflows the status strip (S2) — REAL (1440×872) + HARNESS
At 1440×872, switching Source to FILE and picking a file pushes Panel G's bottom to 827 px vs the status
slot top at 813; with Mixer FILE too it is 849 px and `elementFromPoint` at the status text returns
`rackPanelG` — the panel paints over the 30 px status strip.
At 1366×768, Panel G bottom 785 vs status top 709 (strip covered); at 1440×720, G bottom 785 vs status top 661
(the flow strip and transport row are clipped below the viewport too).
Cause: `rack.css:72-77` `.rk-col` flex column with no overflow/scroll; `rack.css:65-66` `.rk-grid` height
derived from viewport while column content is taller.
Repro: Rack → click FILE in panel A → Choose… a file. Or resize the window to 768/720 height.

### 3. SEQ readouts freeze during preview playback (S2) — HARNESS
Open showcase in SEQ, press Space: the scope animates, but `#wbBeatRead` stays `BEAT 10.00 / 68.00`,
`#wbBeat` slider stays 10, `#seqCarriage` left stays 205.984px, `#wbOsdBeat` stays `BEAT 10.00` for the whole
playback while the backend beat advances (mock preview beat 10 → 11.8).
Cause: `app.js:1463` `if (!header.playing) applyFrameHeaderToUi(header);` — while playing, project surface
updates only `wbp().beat/meta`; nothing calls the SEQ beat UI/HUD from the preview frame path (no SEQ
poll loop). Same class of problem on Rack preview-only play without the audible thread.

### 4. SEQ at 1120 wide clips the right column and the last cue card (S2) — REAL
TRIGGERS / GO LIVE / LIVE CONFIG cut at the right edge (EDIT, STOP, DEVICE unreachable); cue card 09
HATCH-PLATE clipped; no horizontal scrollbar. SEQ fits at 1240 in the real app.
Evidence: `real-seq-1120.png`.

### 5. SEQ "AFTER THIS CUE" list clipped in the real app at 1440×872 (S2) — REAL
Only rows 02–05 show; the "… 4 more cues" row and "↻ Loop → 01" row are cut off at the panel bottom
(OCR of the panel: 02 BADGE, 03 BLUEPRINT, 04 MACHINING, 05 CRYSTAL, then SEQUENCE DECK). Chromium fits
all 6 rows exactly (list 126 px, rows 21 px, panel bottom 500, last row ends 488) — WebKit metrics make the
fixed 21 px rows/list taller than the `flex:1` remainder.
Cause: `app/web/show.css:323 .sd-aft-list { min-height:0; overflow:hidden }` + fixed `height:21px` rows
(`show.css:327-339`), no scroll; any extra height silently clips.
Evidence: `real-seq2.png`; crop `real-leftcol.png` + OCR.

### 6. SEQ upper-deck knobs overflow at 1120 (S3) — SUBAGENT-verified
`show.css:100` `grid-template-columns: 296px 360px minmax(0,1fr) minmax(0,1fr)`; at 1120 the `1fr` columns are
180 px but `.sd-ucol` scrollWidth is 244 px; Scene Signal / Look rows overflow into the triggers column.

### 7. 3D Transform disclosure overlaps the status strip at short heights (S3) — SUBAGENT-verified
`.rk-3d-body { position:absolute; top:100%; z-index:30 }` (`rack.css:309-314`): at 1366×768 body bottom 760
vs status top 709; at 1120×720 body bottom 760 > 720, two controls below the viewport.

### 8. Nameplate LCD overflows under the header keys at minimum width (S3) — SUBAGENT + REAL
At 1120: `.rk-lcd-slot` 108 px wide / 209 px scrollWidth; `.sd-lcd-slot` 98 / 194; the LCD text spills under
OPEN/SAVE/RENDER/STAGE/DEV. Real screenshot at 1120 shows the Rack header readout colliding with a badge.

### 9. Dead CSS selectors (S4) — SUBAGENT
`rack.css:699 .rk-panel--scr .rk-kv` never matches (`index.html:211` uses `pl-panel--scr`);
`.rk-plate`, `.sd-look-span`, `.pl-lcd--wide` are unused.

## Contrast, type, focus visibility

### 10. SEQ brand badge dark-on-dark (S3) — REAL + HARNESS
`index.html:263` uses `<span class="pl-badge">OWB</span>` (text) where Rack (`index.html:48`) uses the badge
`<img>`. Computed fg rgb(23,25,26) on bg rgb(35,38,42) = **1.16:1**; in the real screenshot the badge reads as an
empty dark square (OCR reads nothing). Evidence: `real-seq2.png`, `dom-states.json`.

### 11. SEQ fonts below the documented 9 px minimum (S3) — HARNESS + CODE
`docs/laptop-test.md:288` requires every visible plate string ≥ 9 px CSS. SEQ uses 7.5 px (5 spans),
8 px (`#seqLookCaption`, `#wbLiveRead`, "Music bed" summary, …) and 8.5 px (switch labels `.pl-swit`, `.pl-lg`,
`.pl-swsep`, `#seqTrigEdit`, `.pl-file`, `.pl-tempo`, `#seqFact*`, `.pl-mixread-t`, …) — 35–38 visible nodes.
Rack audit: 0 below 9 px. Sources: `show.css:218,250,402,426,444,460,495,540,605,623,663,719,726,858`.

### 12. "Music bed" summary has no focus indicator (S3) — HARNESS + CODE
`show.css:668-671 .sd-live-more summary { outline: none }` with no `:focus-visible` replacement; the only Tab
stop in the app without an outline/box-shadow.

## Keyboard, modal, state

### 13. Trigger Map sheet does not own the keyboard (S2) — HARNESS + CODE
With the sheet open: Space starts SEQ preview; `1` switches to Rack and the sheet disappears; `D` opens the
drawer on top; `L` toggles loop. Cause: `app.js:5812` guard is `helpOpen() || settingsOpen() || renderOpen()`
— `trigSheetOpen()` is missing from the modal guard (only the Esc chain at 5792 knows it). Probes K5/K6/K6b.

### 14. `?` stacks Key Map over Settings/Render; Esc closes the wrong layer (S2) — REAL + HARNESS
Press `S` then `?`: both sheets open, Key Map in front. One Esc closes Settings (underneath) and leaves the
Key Map open (second Esc closes it). Cause: `?` handled at `app.js:5806-5810` before the modal guard at 5812;
Esc order at 5787-5792 is render → settings → help. Real: `real-settings-help.png`, `real-settings-esc1.png`.

### 15. Right-click on SEQ Len/Beats/BPM knobs resets to placeholders (S2) — SUBAGENT-verified + CODE
SEQ knob descriptors (`app.js:3863,3880,3898`) omit `defaultValue`/`onContextMenu`; `plate.js:457` resets to the
descriptor's initial `value` (8 / 120) and fires `onInput`, which queues a project edit. On a doc with a 32-beat
cue / 140 bpm: right-click Len sends `cueLength = 8`, right-click BPM sets 120. On the stock showcase (all cues
8 b, 120 bpm) it happens to be a no-op.

### 16. Opening .osc / bare graph JSON while Rack is audibly playing leaves the play thread running (S2) — CODE-READ
`app.js:6226-6229, 6311-6314`: both paths set `state.playing = false; pushPlayingState('rack')` but never call
`stopPlay()/stopRackPlayAudio()`; `state.rackPlay.running` and its poll keep running, audio continues and
`state.frame` keeps advancing (applyRackPlayStatus). Repro: Rack Space (playing) → OPEN → pick .osc.

### 17. In-flight cue-edit reply wipes concurrent BPM/LOOP/trigger edits (S2) — CODE-READ
`app.js:7836-7844`: `flushSeqEdits` includes bpm/looping/triggers only when dirty at build time; the
`project_save` reply calls `applyProjectDoc`, which unconditionally resets bpm, looping, triggers and dirty from
the reply. Drag LEN (starts save) then drag BPM or press L before the reply lands → edit is reverted, dirty
dot clears.

### 18. Shift fine-step undone by the set_param reply snap (S3) — HARNESS
fit.margin at 0.11: Shift+ArrowRight computes 0.111; the `set_param` reply calls `setParamUiValue` →
`handle.setValue(v)` without `{raw:true}` (`app.js:2591`), which snaps to spec.step (`plate.js:357-364`) back to
0.11. Two presses: `aria-valuenow` stays 0.11. Same for Shift-drag (`plate.js:376-381, 404-406`).

### 19. Focused range scrubbers swallow every surface shortcut (S3) — HARNESS + CODE
After clicking/dragging `#timeline` (Rack) or `#wbBeat` (SEQ), the global guard at `app.js:5798` treats the
focused `<input type=range>` as a typing field: Space, ?, F, E, R, S, D, L, M, G and digits all return early.
Probe: `#timeline` focused → `?` does not open help, Space does not play. Only Esc (blur) restores shortcuts.

### 20. Space on a focused Rack LCD/glyph opens the editor AND toggles playback (S3) — HARNESS + CODE
`#rackLcd` / `#rackGlyphSlot` keydown handlers call `preventDefault()` but not `stopPropagation()`; the event
bubbles to the window handler where `e.target` is the DIV, so the INPUT guard does not fire and Rack Space runs
`togglePlay()`. Probe: Space on `#rackLcd` → editor open = true, playing = true.

### 21. Cancelling MIDI learn leaves the Rack LCD stuck on "move a CC" (S3) — HARNESS
Right-click `fit.margin` (LCD: `FIT.MARGINmove a CC`), press Esc: UI cancels, value slot returns, but LCD stays
`FIT.MARGINmove a CC` indefinitely. Cause: `startCcLearn` clears `rackUi.lcdIdle`; `cancelCcLearn` never
restores it or the frame readout (`app.js:4710-4716, 4752-4764`).

### 22. Knob entry contract gaps (S3) — HARNESS + CODE
`docs/gui.md:57-61`: "drag vertically or horizontally (fine with Shift) … double-click/click the value slot
(or Enter) opens exact entry". Verified missing: Enter on focused knob does not open the editor; clicking the
value slot does not; horizontal drag (60 px) does not change the value (`plate.js:399-406` uses only clientY);
only double-click works. Keyboard-only users cannot type a knob value.

### 23. Modal sheets neither take focus nor trap Tab (S3) — HARNESS
Settings (S) and Render (R): focus stays on BODY; Tab walks into background controls (rack rocker button).
Key Map and Trigger Map focus their close button, but Tab leaves the overlay. Probes F3–F6.

### 24. Disabled SEQ controls look active (S3) — HARNESS + CODE
No-project SEQ: `#wbPlay` and `#wbLiveStart` are `disabled` but computed opacity 1 and cursor pointer; during
LIVE, disabled `.sd-num`/`.sd-sel` fields keep full opacity (`plate.css:930,1212`; `show.css:630`).

### 25. LCD editor loses focus to `<body>` when it closes (S3) — HARNESS + CODE
`plate.js:982 input.remove()` — after Enter/Esc `document.activeElement === BODY`; the next Tab restarts from
the top of the page instead of the LCD/knob.

### 26. Live run not locked (S3) — CODE-READ
`liveControlsDisabled()` omits `#wbPrev/#wbNext` and `#seqRail` modules; keydown handlers do not check
`liveActive()`. During LIVE, Prev/Next, ArrowLeft/Right, `L` (loop toggle + dirty) still act; clicking a rail
module stops the live run (the keep-seeked-beat behaviour matches the earlier #107 fix — the inconsistency is
that Prev/Next/arrows/L remain enabled while docs/gui.md:407-409 says SEQ transport is disabled).

### 27. BPM/LOOP edits not applied to SEQ preview until SAVE (S3) — CODE-READ
`app.js:6740-6761, 6542-6550`: onSeqBpmInput/toggleWbLoop mutate only `wbp().bpm/looping`; the preview request
carries no bpm/looping and the backend renders the last opened/saved project. Deck shows 60 bpm while preview
runs at 120 until SAVE/Go Live.

### 28. confirmDiscard accepted but old dirty SEQ doc kept (S3) — CODE-READ
`app.js:6225, 6258-6259, 6293, 6315` — openOsc / bare graph JSON ask to discard unsaved SEQ edits, then only
`setWorkbench(false)`; `wbp().doc`, bpm, looping, triggers, dirty are never reset; returning to SEQ shows the
old dirty project. Repro: SEQ showcase, change BPM (dirty •), OPEN a .osc, accept discard, press 2 — old doc.

### 29. SEQ SAVE accepts a `.osc` path (S3) — CODE-READ
`app.js:8328-8332` refuses only `.json`/`.owbproj`; choosing `show.osc` in the save picker passes ext `osc` and
`project_save` writes the .owb project JSON into it.

### 30. Transition BEATS knob max 64 truncates longer loaded transitions (S3) — CODE-READ
`app.js:3862-3873` (max 64) + `7379` (setValue clamps) + `7889-7907` (reads getValue and sends cueTransition):
a cue with an 80-beat morph loads, then changing EASE/KIND sends 64 and saves the shortened transition.

### 31. Custom/loaded graph ignored by audible play, rack_play_update and Rack render (S3) — CODE-READ
`rackGraphRequest()` has no graph field; preview builds from `state.customGraph` (`app.js:739-743`) but
`rack_play_start` / `syncRackPlayRequest` / rack RenderJob send only source+values, so preview and audible/offline
output diverge for a custom graph.

### 32. MIDI learn stale backend arm (S3) — CODE-READ
`cancelCcLearn(true)` (silent) skips `midi_learn {id:null}`; handleKnobContextMenu calls it before validating
the new target (`app.js:4680-4697, 4737-4746`). Right-click signal knob A to arm, then right-click Exposure
(screen-class) → refusal, backend stays armed for A; a later CC can bind A with no UI polling.

### 33. Failed live_stop leaves the UI stuck in LIVE (S3) — CODE-READ
`app.js:6941-6974`: on `live_stop` rejection the error banner shows but `wbp().live` keeps the running snapshot,
so `updateWbLiveUi()` keeps LIVE/lamp, Start disabled, Stop enabled.

### 34. +ROW works with no project; marks dirty (S4) — HARNESS
Empty SEQ → EDIT → + ROW adds a row and sets dirty; opening a .owb then shows "Discard unsaved changes?"
even though no project was ever open.

### 35. SEQ bar readout off-by-one at beat == total (S4) — HARNESS + CODE
`app.js:7088-7093` `barNo = floor(b/barLen)+1`: at beat 68/68 (showcase, 4/4) `#seqBarRead` shows `BAR 18.1 / 17`.

### 36. Stage HUD hardcodes 4 beats per bar (S4) — HARNESS + CODE
`app.js:8537-8538` uses `/4` while SEQ uses `doc.meter[0]`. With a 3/4 doc at beat 6: SEQ `BAR 3.1 / 23`,
Stage `BAR 2.3 / 17`.

### 37. Rack rocker ArrowRight drops focus to BODY (S4) — HARNESS
`rocker` keydown calls `buttons[next].focus()` after `switchSurface`, but `buttons` belongs to the surface that
just became hidden (`[hidden]`), so activeElement falls to BODY. SEQ rocker itself has the right tabindex.

### 38. Rack LCD editor input stays 5ch wide (S4) — HARNESS + CODE
`plate.js:947` sets width once to `max(start.length,4)+1` ch: editing the Rack source text "OWB" gives a 65 px
input inside a 426 px LCD — typing 80 chars scrolls a 5-character window.

### 39. Knob `setValueSilent` can exceed max (S4) — SUBAGENT-verified
`plate.js:357-364` clamps before snapping but not after (`snapTo` anchored at min can round up past max);
primitive `knob({min:0.01,max:64,step:0.05}).setValue(64)` → 64.01.

### 40. Min-anchored snapping drifts registry defaults (S4) — SUBAGENT-verified
`plate.js:126` anchors the snap grid at `min`: at boot `resample.max_step` sits at 0.0101 (not 0.01) and the
no-fit `source.height` row shows 1.01 (not 1.00); arrow steps and right-click reset keep the offset.

### 41. Knob `End` can stop short of max (S4) — SUBAGENT-verified
`plate.js:448` `snapTo(jump, min, step)`: for `{min:0,max:1,step:0.3}` End lands on 0.9.

### 42. `lcd.typeValue()` permanently replaces onCommit (S4) — SUBAGENT-verified
`plate.js:1000` overwrites the closure's commitHandler; later LCD edits use the last typeValue handler.

### 43. `parseNumber` accepts prefixes (S4) — CODE-READ
`plate.js:136` regex is not end-anchored: `"12abc"` → 12; `"1,5"` → 1 (Rack's parseParamText handles commas,
SEQ knob LCD commits do not).

### 44. Drawer Session Log misses banner-only errors (S4) — HARNESS
Failed .owb open (bad path / unsupported ext) shows the banner/chip but the Session Log still says
"— No renders yet" (those paths call showError without pushLogError).

### 45. Rocker visual state not rolled back on refused change (S4) — CODE-READ
`plate.js:763` selects/renders/focuses before calling onChange and ignores refusal: cancelling the discard
confirm from the SEQ rocker leaves both rockers showing RACK while SEQ stays visible.

### 46. Trigger-map inputs have no accessible names (S3) — HARNESS
`#wbTrigTable` number/target inputs (12 in the 6-row sheet) have no aria-label/label association; header cells
are plain `<th>`. (`#wbDry` was a false positive — wrapped in `<label>`.)

### 47. Click targets below 24×24 px (S3) — HARNESS
Rack: RACK/SEQ rockers 21.5 px high, TEXT/FILE 18.5, OFF/FILE 14, `#rack3dSummary` 13, `#rackMixPick/Clear` ~15.
SEQ: +CUE 22, cue arrows 22×22, EDIT 20, DRY checkbox 11×11, selects/Osc port 20, refresh 20×20,
"Music bed" summary 8. Per-state counts in `dom-states.json` (rack 7–12, SEQ 15–21).

## Ruled out (false positives)

- Closed `<details id="rack3d">`: computed `display:grid` on the body but `checkVisibility()` is false and Tab
  skips its knobs — no keyboard trap, not painted.
- SEQ LCD / after-list "overlap" in Chromium vision crops: DOM geometry showed no overlap in Chromium at
  1440×872 (the real WebKit issues are #11 and #5 above).
- `#timeline` opacity:0 is intentional — it is the real range input layered under the custom scrub (but see
  #19 for its focus/shortcut issue).
- `?` typed into number inputs is dropped by the browser, not by the app.
- `#wbDry` "unnamed" — wrapped by `<label>`.

## Passed / verified working

~90 scripted UI probes covering: boot/offline, text/file sources, unsupported extension + drop errors, knob
drag/LCD edit/clamp/garbage, MIDI learn arm/complete/cancel/reserved-CC refusal, RESET and LOOK DEFAULTS,
LOOP/MUTE keys, play/audio line/frame stepping, E export, SAVE as .osc and refusal over .owb, graph JSON
edit/apply/CUSTOM/rebuild, rack_graph failure + recovery, Render sheet (source gating, destination, loop clamp
99→8 / 0→1 / abc→1, run to DONE, cancel mid-run with close disabled and Esc inert, ffmpeg-missing state),
Settings (legacy raster 1024→768, fps 999→60, missing saved device, save/reset, refresh buttons, no hidden Rack
render when saved from SEQ), drawer (12 sections, view tabs, cue graph, trigger Fire), SEQ (open showcase,
rail/digit/arrow navigation, cue kind/len/add/delete/move, scene create, sceneLook vs preview-only override,
trigger map round-trip incl. pass-through row, project_save refusal snap-back, BPM clamp 20–300, loop, live
dry/internal start/stop, dry+MIDI refusal, OSC port clamp, live stop on rail seek), Stage (no-source /
no-project errors, HUD, MUTE via M, HUD fade after 5 s and return on key, fullscreen toggle, preview error
badge, exit to origin surface), adversarial clamps/truncation. Results in `res_*.json`.

## Notes for fixing

Highest-value fixes, in order: (1) Rack grid/column layout and vertical overflow (items 1, 2, 21, 22);
(2) SEQ readout updates during playback (item 3) and keyboard guards (items 6, 7, 14, 15, 16);
(3) WebKit layout: LCD overlap and AFTER-list clipping (items 5, 11);
(4) shift-step snap and SEQ knob right-click (items 18, 15/8);
(5) modal focus handling (item 19) and disabled-state styling (item 24).
