# OWB GUI refactor — consolidated bug report

Date: 2026-12-28
Branch: `feat/gui-refactor` — **tested tree: `c936338`** ("merge task/showcase: w11")
Published at `798691e` (which adds `docs/ui-review-gui-refactor-c936338.md`; docs only — no code change
between the tested tree and this report).

This is the single consolidated list of every defect open on the refactored GUI at `c936338`. It merges two
independent passes on the same tree:

| pass | host | GUI stack | how it was driven | findings |
|---|---|---|---|---|
| **Windows hardware pass** (this report, §3 + §4) | LAPTOP-R0OJE6FS, Windows 11, 125 % display scaling, rustc 1.101.0 stable-msvc | real `owb-gui.exe` release, WebView2 | WebView2 CDP (DOM clicks, keys, Emulation 1440×880 screenshots), native Win32 Open/Save dialogs, real loopMIDI port, real UDP OSC, real ffmpeg, real WASAPI | 1 new (B49) + 3 confirmed on Windows + 2 build warnings |
| **UI review** (full detail: `docs/ui-review-gui-refactor-c936338.md`, reproduced verbatim in Annexe A) | ThinkPad T530, EndeavourOS, WebKitGTK | real `owb-gui` (WebKitGTK) + Playwright Chromium with a mock bridge | xdotool/OCR on the real app, ~90 scripted probes at 1440×872 … 1120×720 | 48 findings (B01–B48) |

Severity: **S1** blocks/unusable, **S2** major, **S3** minor, **S4** cosmetic. "Win ✓" = reproduced in this
Windows pass (WebView2, real app).

## 1. Gates — all green on this tree

| gate | Windows pass | UI review |
|---|---|---|
| `cargo test --workspace` | **1481 passed, 0 failed** (36 suites, incl. 250 `owb-project`) | 1481 passed |
| `cargo test -p owb-control --features link` | — | 191 passed, 1 ignored |
| `cargo fmt --all -- --check` | — | clean |
| `cd app/src-tauri && cargo test --no-fail-fast` | **124 passed, 0 failed** | 124 passed |
| `cargo build --release --workspace` | OK (59 s) | OK |
| `cd app/src-tauri && cargo build --release` | OK (1 min 40) — **2 warnings** (§4.2) | OK |
| `owb selftest` | **ALL PASS (9/9)** | ALL PASS (9/9) |
| `node --check app/web/{app,plate,preview-worker}.js` | exit 0 | — |
| `perf/gui_profile.py --self-test` | `self-test: ok` | — |
| CLI smokes (`owb show --dry` ×2, `owb project render --beat 8` ×2) | 3 files each, SHA-256 identical across runs | byte-identical |
| `owb play --list-devices` / `owb project play --list-ports` | `Speakers (Realtek(R) Audio) … wasapi:…` / `loopMIDI Port 0` | — |

The defects below are quality issues the gates do not cover.

## 2. Consolidated bug list (B01–B49)

| # | Sev | Finding | Where reproduced | Win ✓ |
|---|---|---|---|---|
| B01 | S2 | Rack D/E/F right column clipped below ~1400 px (minWidth 1120) | Real + harness | |
| B02 | S2 | Rack left column overflows into the status strip in FILE source / Mixer FILE; vertical overflow at ≤768 height | Real/harness | |
| B03 | S2 | **SEQ readouts freeze during preview playback** (beat readout, slider, carriage, OSD, cue selection, Stage HUD) | Harness + code | **✓** |
| B04 | S2 | SEQ at 1120 wide clips the right column and the last cue card | Real | |
| B05 | S2 | SEQ "AFTER THIS CUE" list clipped in the real app at 1440×872 (last rows cut) | Real (WebKit) | |
| B06 | S2 | Trigger Map sheet does not own the keyboard (Space/1/D/L leak behind it) | Harness + code | |
| B07 | S2 | `?` stacks Key Map over Settings/Render; Esc closes the wrong layer | Real + harness | |
| B08 | S2 | Right-click on SEQ Len/Beats/BPM knobs resets to build-time placeholders and mutates the project | Subagent + code | |
| B09 | S2 | Opening .osc / graph JSON while Rack is audibly playing leaves the play thread running | Code-read | |
| B10 | S2 | In-flight cue-edit reply wipes concurrent BPM/LOOP/trigger edits and clears dirty | Code-read | |
| B11 | S3 | **SEQ header LCD text overlaps the CUE metadata** (WebKit *and* WebView2) | Real (WebKit) + **Win real** | **✓** |
| B12 | S3 | SEQ brand badge dark-on-dark (contrast 1.16:1) | Real + harness | |
| B13 | S3 | SEQ fonts below the documented ≥ 9 px minimum (7.5 / 8 / 8.5 px) | Harness + code | |
| B14 | S3 | "Shift = 10× finer" undone by the `set_param` reply snapping to `spec.step` | Harness | |
| B15 | S3 | Focused range scrubbers swallow every surface shortcut | Harness + code | |
| B16 | S3 | Space on a focused Rack LCD/glyph opens the editor AND toggles playback | Harness + code | |
| B17 | S3 | **Cancelling (or refusing) a MIDI learn leaves the Rack LCD stuck on "… move a CC"** | Harness + code | **✓** |
| B18 | S3 | Knob entry contract gaps: Enter / value-slot click / horizontal drag do nothing | Harness + code | |
| B19 | S3 | Modal sheets neither take focus nor trap Tab | Harness | |
| B20 | S3 | SEQ upper-deck knobs overlap/overflow at 1120 wide | Subagent | |
| B21 | S3 | 3D Transform disclosure overlaps the status strip at ≤768 height | Subagent | |
| B22 | S3 | Nameplate LCD overflows under the header keys at 1120 wide | Subagent + real | |
| B23 | S3 | Disabled SEQ Play / Go Live / disabled fields look fully active | Harness + code | |
| B24 | S3 | LCD editor loses focus to `<body>` when it closes | Harness + code | |
| B25 | S3 | Live run not locked: Prev/Next, arrows, L and rail clicks still act during LIVE | Code-read | |
| B26 | S3 | BPM/LOOP edits are not applied to the SEQ preview until SAVE | Code-read | |
| B27 | S3 | `confirmDiscard()` accepted but the old dirty SEQ document is kept (loading .osc/JSON from SEQ) | Code-read | |
| B28 | S3 | SEQ SAVE accepts a `.osc` path and writes an `.owb` project into it | Code-read | |
| B29 | S3 | Transition BEATS knob max 64 silently truncates longer loaded transitions | Code-read | |
| B30 | S3 | Custom/loaded graph ignored by audible play, `rack_play_update` and the Rack render job | Code-read | |
| B31 | S3 | MIDI learn leaves a stale backend arm after a refused/unbound context-menu click | Code-read | |
| B32 | S3 | Failed `live_stop` leaves the UI stuck in LIVE | Code-read | |
| B33 | S3 | Trigger-map inputs have no accessible names | Harness | |
| B34 | S3 | Click targets below 24×24 px (WCAG 2.5.8) | Harness | |
| B35 | S3 | "Music bed" summary has no focus indicator | Harness + code | |
| B36 | S4 | +ROW in the trigger map works with no project and marks dirty → spurious discard prompt | Harness | |
| B37 | S4 | SEQ bar readout off-by-one at beat == total (`BAR 18.1 / 17` at 68 beats) | Harness + code | |
| B38 | S4 | Stage HUD hardcodes 4 beats per bar (differs from `doc.meter`) | Harness + code | |
| B39 | S4 | Rack surface rocker ArrowRight drops focus to `<body>` | Harness | |
| B40 | S4 | LCD editor input stays 5ch wide for long values (Rack source text) | Harness + code | |
| B41 | S4 | Knob `setValueSilent` can store a value above `max` after snapping | Subagent | |
| B42 | S4 | Min-anchored snapping drifts registry defaults (`resample.max_step` 0.0101, `source.height` 1.01) | Subagent | |
| B43 | S4 | Knob `End` stops short of max when range is not a multiple of step | Subagent | |
| B44 | S4 | `lcd.typeValue()` permanently replaces the LCD's own `onCommit` | Subagent | |
| B45 | S4 | `parseNumber` accepts leading-number prefixes (`12abc` → 12), rejects comma decimals | Code-read | |
| B46 | S4 | Dead CSS selectors (`.rk-panel--scr`, `.rk-plate`, `.sd-look-span`, `.pl-lcd--wide`) | Subagent | |
| B47 | S4 | Drawer Session Log misses banner-only errors (e.g. failed .owb open) | Harness | |
| B48 | S4 | Rocker visual state not rolled back when `onChange` refuses (cancel discard) | Code-read | |
| **B49** | **S3** | **SEQ status strip overflows on a long flash message (`OPENED <long path>`) — new in this pass** | **Real (WebView2, Windows)** | **new** |

Mapping to the UI review's numbering is 1:1: B0n = review item n (1–48), except that B49 is new. The two
build warnings are listed in §4.2 (not a UI defect).

## 3. Detail — new and Windows-confirmed findings

### B49 (new, S3) — SEQ status strip overflows when a long flash message is shown

- **Repro** (real app, WebView2, 1440×844 CSS @ 125 %): SEQ surface → OPEN a project reached by a long path
  (e.g. the flagship from a scratch folder) → the flash reads
  `OPENED C:\Users\…\SHOWCASE-COPY\OWB-SHOWCASE.OWB — 17 CUES, 292 BEATS`.
- **Observed**: the message squeezes the `MIX` chip, runs over the legend and pushes the tempo cell past the
  right edge (`… 1600 SMP` cut). Capture: `seq-flagship.png` (Windows pass).
- **Measured** while the flash is up: `#seqStatus` box = 1378 px, `scrollWidth` **1514** (+136 px);
  `.pl-status-msg` = 850 px; `.pl-mixread` box shrunk to **18 px** while its content needs 45
  (`MIX mix: per oscillation (document)` → only `MIX` visible); `.pl-tempo` box = x 1329…1545 (beyond 1440).
  After the 3.2 s flash expires: `scrollWidth` = 1378 (clean).
- **Likely cause**: `.pl-status-msg` has no `min-width: 0` / ellipsis and the right-hand cells are not
  `flex: none`, so the flex line squeezes them; the file cell + tempo cell then overflow the strip.
- **Suggestion**: ellipsize/truncate the flash message (or flash only the file name), and pin the right cells
  (`flex: 0 0 auto`).

### Windows evidence added to existing findings

**B03 / review #3 — SEQ readouts freeze during preview playback (confirmed on Windows, WebView2)**
Real `owb-gui.exe` release, flagship 17-cue project (112 bpm): pressing Space flips the icon to pause and the
canvas animates (3 distinct frame hashes over 2.4 s: `19933fd6…`, `8e206b1a…`, `8c52baa6…`), while
`#wbBeatRead`, `#wbOsdBeat`, `#seqLcd`, `#seqCarTag` and the cue selection stay frozen at `BEAT 81.14`; on
pause they jump to `BEAT 87.37` (≈ 6.2 beats in 3.3 s ≈ 112 bpm — the backend beat really advanced).
Same in Stage from SEQ: HUD `BEAT 87.37` frozen during play → `BEAT 90.44` after stop. Cause as reviewed:
`app/web/app.js:1463` `if (!header.playing) applyFrameHeaderToUi(header);`, no internal-preview ticker (the
live path has `wbLivePoll` at 15 Hz; the internal preview has no equivalent).

**B11 / review #11 — SEQ header LCD overlaps the CUE metadata (not WebKit-only)**
Reproduced in the Windows WebView2 app at 1440×844: `#seqLcd` is 420 px wide; `.pl-lv` (`/ 284.3`) has
`scrollWidth` **88** vs `clientWidth` **62** (+26 px) and its box ends at x = 688 exactly where `.pl-lr`
(`CUE 01 / 17 · BOOT-TITLE · 112.0 BPM`) starts → the beat value paints over the first characters of the cue
text (`C` hidden). With `/ 68.0` (showcase): 76 vs 62 (+14 px). So the defect is not WebKit-specific; the
SEQ LCD simply lacks the `pl-lcd--440` class the Rack LCD gets (`app/web/app.js` buildSeqShell ~3746 vs
`#rackLcd` 3497) and `.pl-lv` has no ellipsis/shrink (`plate.css:1019`).

**B17 / review #17 — Rack LCD stuck on "move a CC" after a cancelled or refused MIDI learn (Windows)**
Reproduced with a real loopMIDI port: right-click `xform.sx` → LCD `XFORM.SX | move a CC`; Esc → status
`READY · MIDI learn cancelled` but the LCD still shows `XFORM.SX | move a CC` 4.5 s later (nothing restores
it short of touching another knob). Also after a **refused** learn (send CC 20 → status
`MIDI REFUSED · CC 20 RESERVED FOR THE MIXER`): the LCD stays `FIT.MARGIN | move a CC` (capture
`rack-file-source.png`). Cause as reviewed: `startCcLearn()` clears `rackUi.lcdIdle` + timer;
`cancelCcLearn()` / `finishCcLearn()` refusal path never restore the LCD or re-arm the timer.

## 4. Other observations from the Windows pass

### 4.1 Documentation drift (not app bugs, worth a follow-up commit)

- `docs/gui.md` §Rack: says the `▸ 3D TRANSFORM` disclosure holds `warp.amount`. Reality: the 3D body has
  `warp.kind` + `warp.axis`; **`warp.amount` is the "Warp" knob of the Shape grid (panel B)** — it exists and
  works, the doc is wrong.
- `docs/gui.md` §Settings: names `#settingsMidiPort`; the real id is **`#settingsMidiDevice`** (with
  `#settingsMidiRefresh`, `#settingsMidiNote`). The MIDI IN section does render (`loopMIDI Port 0` listed).
- `docs/gui.md` / `docs/laptop-test.md`: Stage hint described as `ESC BACK`; the app shows **`ESC BENCH`**
  (`app/web/index.html:506`).
- `docs/gui.md` §Backend: after a `settings.json` with `previewRes: 1024`, `get_settings` still returns
  **1024** (raw value) while the UI loads **768** and logs
  `settings: previewRes 1024 is not a registry raster — using 768` (the documented "loads as 768" holds in
  the UI only).
- `docs/gui.md` §Rack panel G: the audio line reads `audio: default output · 60 fps`; the doc describes
  `audio: <device> · 60.0 fps · 0 underruns`. Functionally the play thread runs (WASAPI, `underruns: 0`).
- `app/README.md` is pre-refactor (mentions `web/styles.css`, "audio device playback and MIDI input are
  CLI-only", `styles.css` files, old views) — stale, should point at `docs/gui.md`.
- Trigger sheet stays open after `SAVE TRIGGERS` (the 15 rows are written and re-read) — confirm intended.
- Cue-field edits (LEN/KIND/EASE…) save immediately through `project_save`, so no `•` dirty dot appears for
  them; the `•` is for edited bpm/loop/triggers. Consistent with the code; `docs/laptop-test.md` §5.2.3
  wording ("Dirty shows •") suggests otherwise.
- Out-of-range LEN (`-3`) is clamped to 0.25 (no refusal/rollback) — matches the 0.25–1024 knob contract.

### 4.2 Build warnings (S4, non-blocking)

`cargo build --release` in `app/src-tauri` reports 2 warnings:

- `src/preview.rs:615` — `type Job is more private than the item PreviewHandle::new` (`Job` is `pub(crate)`
  in `lib.rs:4249`, the method is `pub`).
- `src/lib.rs:4348` — `associated function EngineHandle::start is never used` (dead code).

## 5. Verified working on Windows (WebView2, real exe, real devices)

0 uncaught JS exceptions and 0 `console.error` across the whole pass.

- **Rack** — boot (panels A–G, `READY · LOOP ON · 120 FR`, 512² ideal-dc, no scroll at 1440×844, min text
  9 px), text edit `ABCD` (LCD + frame), FILE rocker + SVG import through the native dialog (renders upright),
  knob LCD entry (`fit.margin` 0.2, `xform.rz` 45) + arrow step, 3D rows (16, warp.kind, cam.mode→PERSP),
  motion preset + Space (60 fps, WASAPI, 0 underruns), `MOD · SEEK` on a drag then cleared, mixer (rockers,
  law, xfade readout, WAV bed loaded), `M` mute, RESET (defaults restored), Export PNG (native dialog → PNG
  140 KB), MIDI CC 74 learn via loopMIDI (bind → knob follows → unbind; CC 20 refused), error banner on a bad
  `.owb`, `?` (Rack/SEQ/Stage columns), `D` (12 sections, debug canvas), Settings (AUDIO / MIDI IN /
  PLAYBACK / SCREEN / VERSION; save persists to `settings.json`; RESET TO DEFAULTS; legacy `previewRes:1024`
  → 768; fps clamps to 60).
- **SEQ** — OPEN showcase (9 cues / 68 b) and flagship `owb-showcase.owb` (17 cues / 292 b, paging 01–09),
  deck (9 modules), selection/seek, `Digit5`, ←/→/Home, Space (canvas animates — readouts issue = B03),
  LEN edit → written to disk, SAVE flash, scene-signal edit, Trigger sheet (+row → 15 triggers written),
  **Go live dry + OSC** (goto / hold / resume; counters), **Go live MIDI clock** through loopMIDI
  (beat 4.29 → 9.28 in 2.5 s ⇒ 119.9 bpm; clean stop).
- **Stage** — enter from SEQ and from Rack (512² canvas, full HUD, RACK/SCENE tag), `H` toggle + 5 s fade,
  `F` native fullscreen (window 82…1536×882 → 0…1536×864) and restore on exit, `Esc` back to origin surface
  with state intact, Space playback.
- **Render** — `Audio only` (Rack 512² / 30 fps / 120 frames → RIFF WAV 48 kHz / 24-bit stereo, DONE) and
  **`Audio + video`** (MP4 H.264 512×512 @ 30 fps, 4.000 s, 33 KB — ffprobe OK); `render_capabilities`
  reports ffmpeg = true.

## 6. Not covered on Windows

- "Audible by ear" (speakers): only the WASAPI counters (`underruns: 0`) and 60 fps cadence were measured.
- Render `SEQ timeline (.owb)` on a long project (only the Rack loop, 120 frames, WAV + MP4).
- Stage error badge keeping the last frame; 100 % vs 125 % display scaling comparison (this host is at 125 %
  only); `window.confirm` "Discard unsaved changes?" flows; the `docs/images/` captures are unchanged.

---

## Annexe A — Détail complet des 48 constats de la revue UI (verbatim)

The full text of `docs/ui-review-gui-refactor-c936338.md` at commit `798691e` follows unchanged.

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
