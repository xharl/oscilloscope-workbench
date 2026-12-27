# Manual test run-sheet — the workbench on Linux and Windows

A hand-test procedure for the desktop app and the CLI on a real machine, written so the
scripted steps can run end to end and only the lines a human must look at or listen to
are handed back.

On the current tree CI runs `cargo test --workspace` **1343 passed, 0 failed**, `owb selftest`
**9/9**, and the `windows` + `app-linux` jobs run the GUI crate's own tests (76 tests —
`grep -c '#\[test\]' app/src-tauri/src/*.rs`). Re-check the number on the commit you test —
the count only grows.

The three-surface UI (shell, Rack / Show / Stage, developer drawer) is in; the `### UI pass`
under §4 covers it. The six-file screenshot set is in `docs/images/`. The live surfaces
(instrument `com.owb.owb-instrument`, show `com.owb.owb-show`, standalone `owb scope` preview,
audio-tap triggers `owb show --tap`) are in too — see `docs/instrument.md` and `docs/live.md`
for their hardware-only checklists.

## 0. Who does what

**Authoritative evidence per platform:** the GitHub Actions job named `windows` is the
Windows build/test evidence in this repo, and `app-linux` the Linux app evidence; the
root `test` job covers the workspace suite on ubuntu. A green job in CI says nothing about
the machine you are on — the run sheet from the machine you are testing is the evidence there.

| step | scripted / CLI / DOM | human |
|---|---|---|
| build, clean clone, `git log -1` | ✔ | |
| `cargo test --workspace`, `owb selftest`, `owb show` / `owb project render` smokes | ✔ (quote the output lines) | |
| launch the app, open `showcase.owb`, read the DOM / devtools console | ✔ | |
| "does the trace rotate when you drag `xform.rz`?" | | ✔ |
| audio out (speakers/headphones), MIDI controller, file dialogs | | ✔ |
| fill the run sheet (§7) and file issues for failures | ✔ | |

Record every scripted step verbatim (command + tail of the output + the commit). A failure
without the command output is not a finding.

## 1. Get the tree (both platforms)

```sh
git clone https://github.com/xharl/oscilloscope-workbench.git owb
cd owb
git log -1 --oneline   # record the SHA you are testing
```

Requirements: Windows — `docs/windows.md` §1 (MSVC Build Tools, WebView2, `rustup default
stable-msvc`). Linux — `rustc`/`cargo` stable, `node` for the JS check, and for the app
`webkit2gtk-4.1`, `gtk3`, `libayatana-appindicator3`, `librsvg2` dev packages
(`libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev` on
Debian/Ubuntu).

## 2. Automated gates (headless, both platforms)

```sh
cargo build --release --workspace
cargo test --workspace
cargo run --release -p owb-cli -- selftest
node --check app/web/app.js
cargo metadata --locked > /dev/null && echo metadata-locked-ok
```

Expected: workspace tests **1343 passed, 0 failed**; selftest **ALL PASS
(9/9)**; `node --check` silent exit 0. Quote the `test result:` lines and the selftest
summary.

The GUI crate is a **separate workspace** (`app/src-tauri`, own `Cargo.lock`):

```sh
# Linux
cd app/src-tauri && cargo test --no-fail-fast && cargo build --release

# Windows (PowerShell)
cd app\src-tauri; cargo test --no-fail-fast; cargo build --release
```

The binary lands at `app/src-tauri/target/release/owb-gui` (Linux) or
`app\src-tauri\target\release\owb-gui.exe` (Windows). Quote the GUI test `test result:`
line; a GUI test failure is a finding even when the workspace suite is green.

## 3. CLI smokes (both platforms)

Run each twice and byte-compare the outputs — these commands are deterministic.

```sh
# a headless show: WAV + PNG + JSONL control track
target/release/owb.exe show tests/data/showcase/showcase.owb --dry --clock internal \
    --bpm 120 --length 2 --wav a.wav --out a.png --control a.jsonl
#   (Linux: target/release/owb …)
#   record the summary line; re-run to b.* and compare hashes of a.* and b.*

# a project render at one beat, and a whole-timeline WAV
target/release/owb.exe project render tests/data/showcase/showcase.owb \
    --wav proj.wav --out frame.png --beat 8
#   re-run to proj2.wav / frame2.png and compare hashes

# what the box can drive
target/release/owb.exe play --list-devices
target/release/owb.exe project play --list-ports
```

Expected: the files exist with non-zero size, PNG starts with the PNG signature, two runs
hash identically, `--list-devices` names the default output (ALSA/PulseAudio on Linux,
WASAPI on Windows — `docs/windows.md` §10 shows a Windows device line). `--list-ports` may print
"no MIDI input ports reported by the host" — that is not a failure unless a controller
is plugged in.

The two runs must be **byte-identical**; if they differ, keep both hashes in the report.

## 4. The app window (scripted DOM steps, human looks)

Linux: `app/src-tauri/target/release/owb-gui`; Windows:
`app\src-tauri\target\release\owb-gui.exe`. Give the first WebView2 paint a few seconds
on Windows.

DOM steps (real DOM events through the devtools/CDP port, not synthetic API calls):

1. Window opens; the scope canvas shows a lit trace; the status pill leaves `BOOTING`.
2. **Open** the showcase: `tests/data/showcase/showcase.owb` (9 cues, 68 beats; the file
   dialog can be filled with `WM_SETTEXT` or the CDP file input). The top-bar `Open`
   dialog asks for graph JSON; a picked `.owb` routes to the Show loader and switches the
   surface to Show. The cue list shows 9 rows and the status strip reports the loaded
   project.
3. **Rack — SIGNAL.** The groups are built from the `owb-params` registry
   (`buildRackControls()`), not hand-written:
   - `Shape`: `fit.margin`, `xform.rz`, `xform.sx`, `xform.sy`, `xform.tx`, `xform.ty`.
     Move each one; the preview must change and the value readout must follow the
     clamped reply from `set_param` (drag past the end → the readout stops at the
     registry min/max).
   - **Offset X / Offset Y** (`xform.tx` / `xform.ty`): each translates the shape
     only — Offset X left/right, Offset Y up/down — with the shape's width **and
     height unchanged** (no stretching/squashing; this is the regression check for
     the reported deformation).
   - **File source orientation**: switch the source to a file (`Rack ▸ Source ▸ File…`)
     and pick a PNG or SVG with an obvious orientation (text, or an up-pointing shape):
     the picture renders **upright**, not vertically mirrored — every source goes
     through the `reflect` node (`source → reflect → fit → …`), the same as text.
   - `Scan`: `scan.samples`, `scan.order` — `samples` changes the trace resolution.
   - `Motion`: `motion.preset` is enabled. Pick `sway` then `spin_z` and press play:
     the trace animates (the backend renders the motion in each frame's beat) and the
     loop length is `motion.loop` (`Rack ▸ Advanced ▸ Signal`, default 120 frames).
     Set the preset back to `off` → the trace is static and identical to before, and the
     `motion.amp` / `motion.period_beats` / `motion.phase` rows are disabled (nothing
     drives them while the preset is `off`).
     `motion.amp` scales the chosen preset and clamps through `set_param`.
   - There is no **Morph** group: the Rack SIGNAL groups are Shape, Motion and Scan (the
     Rack graph has no morph node — morph is a Show cue transition). An enabled control
     that does nothing is a bug.
   - `▸ 3D transform` disclosure: every row is now enabled.
     - `xform.rx` / `xform.ry` tilt the flat shape (it goes edge-on near 90°).
     - `xform.tz` / `xform.sz` do nothing visible or audible while the camera is
       `ortho` (the default).
     - `cam.mode` → `persp`, then `cam.yaw` / `cam.pitch` orbit the projection.
     - `warp.kind` + `warp.amount` deform the shape — try `bend`, `twist`, `taper`
       and `spherize` with amount ≠ 0 (`amount = 0` is the identity).
4. **Rack `Reset`** (`#rackReset`): change a handful of rows (e.g. `xform.tx`,
   `motion.preset` = `spin_z`, `warp.amount`), press `Reset` → every row returns to
   its registry default and the picture re-renders. `render.raster` / `render.preview_fps`
   are registry params too, so the `⚙` PLAYBACK values (`#settingsPreviewRes`,
   `#settingsPreviewFps`) and the Rack `▸ Advanced` `#lookTabs` / `#selProfile` follow the
   reset; the audio device and `settings.json` are untouched.
5. **Settings** (`⚙`, `#btnSettings` → `#settingsDialog`):
   - `Output device` (`#settingsAudioDevice`) lists the host devices returned by
     `live_devices()` plus `System default` (always present); `Refresh` re-lists the
     devices. Pick a non-default device where one exists.
   - `Save` writes `settings.json` (app config dir) and survives an app restart
     (quit the app, relaunch, reopen `⚙`: the device is still selected).
   - `Preview raster` (`#settingsPreviewRes`) is the registry `render.raster` list —
     256 / 384 / 448 / 512 / 640 / 768 — and `Preview fps` (`#settingsPreviewFps`) is a
     range 1–60; these dialog controls are the only ones for `render.raster` /
     `render.preview_fps`. Saving applies them through `set_param` and the visible surface
     re-renders at the new raster/rate.
   - `Reset to defaults` restores `{System default, 512, 10}` and saves them.
   - An old `settings.json` with `previewRes: 1024` loads as 768 (the nearest allowed
     raster).
   - The workbench live-strip device select (`#wbDevice`, Show `▸ Advanced`) defaults
     to the saved device on open/refresh.
6. **Settings — SCREEN.** Open `⚙` Settings → **SCREEN**: `look.exposure`, `look.bloom`,
   `look.halo`, `look.persistence`: the trace's glow changes; nothing in the audio changes
   (these are screen-class). `exposure`/`bloom`/`halo` change the paused frame 0;
   `persistence` does not at frame 0 (multiplying one frame's energy is the same for every
   value) — compare from frame 1 on (e.g. frame 5: 0.04 / 0.10 / 0.25 give three distinct
   previews). The Rack rail itself no longer shows a SCREEN block — it is
   Source / Shape / Motion / Scan plus `▸ Advanced`; the look type (Scope │ Oracle), the
   profile select and `Reset Look defaults` are in the same SCREEN section.
7. **Source.** Type in the text box → preview follows. The `Height` row (`#heightRow`,
   `#pHeight`) is hidden while the Rack graph has a `fit` node (it normalises `source.height`
   away); load a custom graph without Fit and it shows, clamping 0.01–64 (the `source.height`
   registry spec). Switch the source tab to File, pick a file → the filename shows and the
   geometry changes.
8. **Show surface.** Flip the `Rack │ Show` switch (or press `2`) to Show: 5-column cue table
   `# / Scene / Start / Len / Transition` (click a row to seek; the `Len` cell is an editable
   number input — `<= 0` reverts; there is no `+ cue`, reorder or delete button), preview and
   beat readout line, `SCENE` panel (only the Look rows exist, as preview-only overrides; the
   signal rows and `▸ Edit scene` were removed), `▸ Triggers` / `▸ Advanced`, transport with
   `Go live` / `Stop` (`G` toggles them too) and the one-line live status. In `▸ Triggers`,
   rows the table cannot edit (a `scene`/`param` action, an `osc`/`audio` source, `cc`
   thresholds, `quantise`, other extra keys) show as read-only `read-only · kept as-is on
   save` rows and must survive Save verbatim. Change a cue length / bpm / a trigger → the
   top-bar context label ends in ` •`; leaving Show, opening another `.owb` or loading graph
   JSON asks before discarding; Go live saves first. Scrub across a cue boundary → the
   selected cue follows. Switch back to the Rack with `1` (confirm if dirty).
9. **Live control.** `dry` checked, OSC port 9123, quantise select in Show `▸ Advanced`;
   `Go live` → the beat advances at the project tempo and the cue follows the beat;
   `Stop` ends cleanly. Send one OSC verb to the port (`/owb/session/next`) and watch the
   message counter.
10. **Save / Export.** Save routes by surface: on Show (or a Show Stage) it writes the `.owb`
    (bpm, loop, cue lengths, trigger map) — the cue lengths and `Start`/`Transition` cells
    refresh from the reply; on Rack it writes the graph JSON and refuses an `.owb` path.
    `Export PNG` (`#btnExport`, `E`) exports what the surface shows: the shown project frame
    on Show/Show-Stage, the Rack frame on Rack/Rack-Stage.
11. **Render…** (`#btnRender`, `R`): on Rack with `Audio only (WAV)` and destination
    `<dir>/clip` → progress walks `Audio · n / total frames`, the summary reads
    `N frames · clip s · 60 fps · 1024² · ideal-dc`, and `<dir>/clip.wav` plays the loop
    (24-bit stereo at 60 fps × samples per frame). With `Audio + video` (ffmpeg on PATH) the
    same run writes `<dir>/clip.mp4`; without ffmpeg the AV option is disabled and the note
    says so. On Show with a saved `.owb` the SOURCE defaults to `Show timeline (.owb)` and
    the music bed block appears; `Cancel` mid-video stops within a frame and leaves no
    partial file (`Cancelled — no files written`). `Render` refuses to start a second job
    while one runs, and Esc/Close are inert while running.
12. **Console.** No uncaught JS error, no failed Tauri command in the WebView console
    during 1–11. Record any that appear, with the step number.

Human checks:

- The trace really rotates / scales / shifts for the controls in step 3 (by eye), animates
  on play with a motion preset, and tilts / orbits / warps under the 3D transform rows.
- The Offset X / Offset Y controls move the shape without changing its width or height.
- An imported PNG/SVG file (step 3, file source) appears upright, not vertically mirrored.
- The Look controls in step 6 change the display only.
- The live strip in step 9 moves the preview smoothly and the beat readout matches what
  you see.
- Stage from Rack (`F`) shows the Rack's frame (not a black screen) and the HUD names the
  source and frame; from Show it shows the project frame and cue HUD.
- Window title-bar icon visible on Windows (`docs/images/owb-gui-windows.png`).

### UI pass

Run inside the same real WebView (layout, key routing and the drawer scroll are not covered
by synthetic DOM calls). Record pass/fail per line in §7.

1. **Three surfaces at both viewports.** With the window at 1440×880 and 1120×720, visit
   Rack (`Rack │ Show` switch on Rack: scope + one 44 px transport, Source / Shape /
   Scan rail with `▸ 3D transform` and `▸ Advanced` closed, no SCREEN block, one
   `#scopeStatus` line under the bezel),
   Show (open `tests/data/showcase/showcase.owb`: cue list, preview + beat readout line,
   `SCENE` panel — the 3-column grid still holds at 1120×720) and Stage (`F` from either
   surface: full-bleed canvas + HUD — from Rack it shows the Rack frame, from Show the project
   frame; an empty Rack / no open `.owb` shows a hint badge; `Esc` returns to the surface it
   came from). The top bar
   stays on one row and the status bar shows message, context value and version.
2. **`?` overlay.** `?` opens it: `Key │ Rack │ Show │ Stage` table, footer
   `owb-core · deterministic`; `Esc`, the `×` button and a backdrop click close it; while it
   is open `Space`, arrows and `D` do nothing.
3. **`D` drawer (closed ⇒ clean).** Closed: nothing developer-only on screen (no timings,
   profile card, debug canvas, graph JSON or Show facts). `D` opens the 392 px
   right drawer with the 11 collapsible sections (`Debug trace` and `Show` open, the rest
   closed); reopening `Debug trace` re-measures and redraws the canvas, reopening `Graph
   JSON` refreshes the textarea, reopening `Session log` redraws the log; `Esc` and `×` close it.
4. **Stage keys + HUD fade.** On the showcase in Stage (playing or live): `Space` toggles
   play/pause, `←` / `→` step cues, `1`–`9` jump to a cue, `G` starts/stops live, `F`
   toggles browser fullscreen, `H` toggles the HUD; any other key or pointer move brings
   the HUD back and it fades after ~5 s without input. `Esc` closes an open shell layer
   first, then exits Stage. From Rack, Stage mirrors the Rack transport (`Space`, `←`/`→`
   step the frame, `Home` frame 0) and the HUD shows the source + frame; `G` toggles Go
   live / Stop in Show too.
5. **`Rack │ Show` switch.** The active half follows the surface and the `1` / `2` keys do the
   same; the top-bar context label shows the source name in Rack and the open `.owb` name in
   Show (with ` •` while there are unsaved Show edits); returning from Stage
   restores the surface it was entered from with its state intact.
6. **Screenshots.** Capture this six-file set and place it under `docs/images/` with exactly
   these names (the README and `docs/gui.md` links line up with them):

   | File | Surface / state | Viewport |
   |---|---|---|
   | `docs/images/owb-gui.png` | Rack, default project (`OWB` text, `ideal-dc`, paused frame; Source / Shape / Motion / Scan rail — no SCREEN block) — refreshes the existing file | 1440×880 |
   | `docs/images/owb-gui-rack-1120.png` | Rack at the smaller breakpoint | 1120×720 |
   | `docs/images/owb-gui-show.png` | Show, `tests/data/showcase/showcase.owb` open (cue list, preview, SCENE panel, transport) | 1440×880 |
   | `docs/images/owb-gui-stage.png` | Stage full-bleed with the HUD visible (play or live on showcase) | 1440×880 |
   | `docs/images/owb-gui-drawer.png` | Rack with the `D` developer drawer open (Debug trace + Show sections open) | 1440×880 |
   | `docs/images/owb-gui-show-1120.png` | Show at the smaller breakpoint (optional; covers the 3-column rule) | 1120×720 |

## 5. Live hardware (needs the human, per platform)

- **Audio out.** `owb project play tests/data/showcase/showcase.owb --clock internal
  --seconds 5` (pick the device from `--list-devices`): audible XY stereo, no clicks.
  On Windows this is WASAPI (`docs/windows.md` §4); on Linux ALSA/PulseAudio.
- **MIDI.** With a controller or a virtual cable (loopMIDI on Windows):
  `owb project play --clock midi --list-ports` first, then
  `owb project play tests/data/showcase/showcase.owb --clock midi --midi-port <name>` and
  press play on the controller — the project follows the controller's clock. Without a
  port the expected result is the clean error `cannot follow the MIDI clock: no MIDI
  input ports …` (exit 1).
- **Playback in the app** through the same device, if the live strip offers it.

## 6. What is NOT expected to work yet — do not file these

- Show cue editing is limited: cue lengths are editable (the `Len` cell) and saved with the
  project, but there is no control in the UI for `+ cue`, `◀ ▶` reorder or `×` delete
  (`project_save` has no cue add/reorder/delete command). The `SCENE` form shows only the
  Look rows (preview-only overrides); Show scene signal overrides and `▸ Edit scene`
  (target/mode/sweep/ease) have no engine command yet and were removed rather than shown
  disabled. Trigger rows the table cannot edit are read-only pass-through rows (kept as-is on
  save) — that is not a bug.
- The Rack has no Morph group: morph is a Show cue transition, not an instrument operator,
  and the Rack graph has no morph node (`rack_graph` ignores `morph.*` ids).
- The embedded in-plugin editor windows are deferred (decisions D7/D9): the plugins ship
  the host-free editor preview core plus `owb scope` as the standalone preview window.
- Export: `Export PNG` writes the shown preview frame; the **Render…** dialog writes the
  full-definition WAV (and with ffmpeg on PATH the MP4 of the same frames) for the saved
  `.owb` or the Rack loop. Without `ffmpeg` on PATH the dialog offers audio only.
- `--clock midi` together with `--dry` is a usage error by design.
- Windows with no MIDI interface reports no ports — expected.
- `owb show --dry` without `--events` writes an empty control log (no triggers fired):
  zero lines is the right answer, not a bug.

## 7. Run sheet (fill in, one per machine)

```
machine:            <hostname>
OS / rustc:         <windows 11 / ubuntu 24.04 ; rustc --version>
commit:             <git log -1 --oneline>
```

| # | check | expected | observed | pass |
|---|---|---|---|---|
| 2.1 | `cargo test --workspace` | 1343 passed, 0 failed | | |
| 2.2 | `owb selftest` | ALL PASS (9/9) | | |
| 2.3 | `node --check app/web/app.js` | exit 0 | | |
| 2.4 | `app/src-tauri` `cargo test --no-fail-fast` | all pass, 76 tests | | |
| 2.5 | `cargo build --release` (app) | `owb-gui` built | | |
| 3.1 | `owb show … --dry` | summary line; 3 files; 2 runs identical | | |
| 3.2 | `owb project render … --beat 8` | WAV+PNG; 2 runs identical | | |
| 3.3 | `play --list-devices` | default device named | | |
| 3.4 | `project play --list-ports` | port or clean "no ports" | | |
| 4.1 | window opens, trace lit, status leaves BOOTING | ✔ | | |
| 4.2 | open showcase → 9 cues | ✔ | | |
| 4.3 | `xform.rz` slider rotates the trace, clamps | ✔ | | |
| 4.4 | `motion.preset` pick `sway`/`spin_z` + play animates (loop = `motion.loop`); `off` static; `motion.amp` scales | ✔ | | |
| 4.5 | `▸ 3D transform`: `xform.rx`/`ry` tilt, `tz`/`sz` inert under ortho, `cam.mode = persp` + yaw/pitch orbit, `warp.kind` + `warp.amount` deform | ✔ | | |
| 4.6 | Offset X/Y (`xform.tx`/`ty`) translate only — width and height unchanged | ✔ | | |
| 4.7 | `⚙ Settings`: device list + Refresh + `System default`, Save persists to `settings.json` across restart, raster 256/384/448/512/640/768 + fps 1–60 apply (the only controls for `render.raster`/`render.preview_fps`), Reset → `{System default, 512, 10}`, old `previewRes: 1024` loads as 768, live-strip `#wbDevice` defaults to saved device | ✔ | | |
| 4.8 | Rack `Reset` (`#rackReset`) restores every registry row to its default (incl. `render.raster`/`render.preview_fps`, so the `⚙` PLAYBACK values follow), re-renders, leaves the audio device / `settings.json` untouched | ✔ | | |
| 4.9 | Look rows change display only | ✔ | | |
| 4.10 | text source edits update preview | ✔ | | |
| 4.11 | Show surface: 5-column cue table, cue `Len` editing, scrub, play/pause, Look-only SCENE panel, pass-through trigger rows kept verbatim on Save, ` •` dirty marker + discard confirm, Go live saves first | ✔ | | |
| 4.12 | live control: Go live/Stop, beat advances, OSC verb counts | ✔ | | |
| 4.13 | Save routes by surface (`.owb` on Show, graph JSON on Rack) / `Export PNG` exports the shown frame (project frame on Show/Stage, Rack frame on Rack) | ✔ | | |
| 4.14 | no JS/Tauri errors in console | ✔ | | |
| 4.15 | UI pass: Rack / Show / Stage at 1440×880 and 1120×720 | layout holds, no clipping | | |
| 4.16 | UI pass: `?` overlay opens/closes, surface keys swallowed | ✔ | | |
| 4.17 | UI pass: `D` drawer closed ⇒ no developer panel visible; 11 sections on open | ✔ | | |
| 4.18 | UI pass: Stage keys (`Esc F G H Space ←/→ 1..9 D ?`; Rack Stage mirrors Rack transport; `G` in Show too) + HUD fade | ✔ | | |
| 4.19 | UI pass: `Rack │ Show` switch + `1`/`2` keys + context label (` •` when dirty) | ✔ | | |
| 4.20 | UI pass: six screenshots under `docs/images/` (names per §4) | files present | | |
| 4.21 | file source (PNG/SVG with obvious orientation) renders upright, not vertically mirrored | ✔ | | |
| 4.22 | Stage from Rack (`F`): shows the Rack frame, HUD source + frame, empty Rack / no `.owb` shows a hint; `Esc` returns to Rack | ✔ | | |
| 4.23 | error banner visible over Rack, Show and Stage; a Show/live/trigger/param failure shows it | ✔ | | |
| 4.24 | top-bar `Open`: picks `.json`/`.owbproj` as graph or routes a picked `.owb` to Show | ✔ | | |
| 4.25 | Render… (`R`): source Show/Rack, audio-only vs audio+video (ffmpeg probe), raster + fps choices, Rack loop readout, music bed on Show, destination → `.wav`/`.mp4`, progress + ETA + Cancel, summary line, no partial files after Cancel | | | |
| 4.26 | `⚙ Settings → SCREEN`: Look rows, blanking, Look type, profile, `Reset Look defaults`; the Rack rail has no SCREEN block | | | |
| 5.1 | audible output (human) | sound, no clicks | | |
| 5.2 | MIDI clock (human, if a device) | follows the controller | | |

File one issue per failure: what you ran, the verbatim output (or the DOM state / step
number and console text), the commit, the OS and rustc version.
