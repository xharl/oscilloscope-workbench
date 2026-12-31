# Manual test run-sheet — the workbench on Linux and Windows

A hand-test procedure for the desktop app and the CLI on a real machine. The scripted steps run
end to end; the lines a human must look at or listen to are marked **human**.

At the last full gate `cargo test --workspace` reported **1,323 passed, 0 failed**, `owb selftest`
**ALL PASS (9/9)**, and the `windows` + `app-linux` CI jobs run the GUI crate's own tests
(`grep -c '#\[test\]' app/src-tauri/src/*.rs` counts the tests in the tree; quote the jobs'
`test result:` lines on the commit you test — the count only grows). `perf/gui_profile.py
--self-test` exits 0 on the same tree.

The GUI is the TEK-2400 plate: three surfaces — **Rack**, **Sequencer (SEQ)** and **Stage** —
plus the Render and Settings sheets, the `?` key map and the `D` developer drawer. The current
`docs/images/` captures were taken in headless Chromium at 1440×880 with the mock bridge feeding
a real engine frame (`owb render --text OWB`); the hardware pass replaces them with real captures
(see §6). `owb scope` and the live show have their checklist in `docs/live.md`.

## 0. Who does what

**Authoritative evidence per platform:** the GitHub Actions job `windows` is the Windows
build/test evidence in this repo, `app-linux` the Linux app evidence, and the root `test` job
covers the workspace suite on ubuntu. The run sheet from the machine you are testing is the
evidence there.

| step | scripted / CLI / DOM | human |
|---|---|---|
| build, clean clone, `git log -1` | ✔ | |
| `cargo test --workspace`, `owb selftest`, CLI smokes | ✔ (quote the output lines) | |
| launch the app, open `showcase.owb`, read the WebView console | ✔ | |
| drag/type on the plate and say whether the trace follows | | ✔ |
| audio out (speakers/headphones), MIDI controller, file dialogs, ffmpeg render | | ✔ |
| fill the run sheet (§8) and file issues for failures | ✔ | |

Record every scripted step verbatim (command + tail of the output + the commit). A failure
without the command output is not a finding.

## 1. Get the tree (both platforms)

```sh
git clone https://github.com/xharl/oscilloscope-workbench.git owb
cd owb
git log -1 --oneline   # record the SHA you are testing
```

Requirements: Windows — `docs/windows.md` §1 (MSVC Build Tools, WebView2, `rustup default
stable-msvc`), plus `ffmpeg` on `PATH` for the video export check. Linux — `rustc`/`cargo`
stable, `node` for the JS check, `ffmpeg`, and for the app `libwebkit2gtk-4.1-dev libgtk-3-dev
libayatana-appindicator3-dev librsvg2-dev libsoup-3.0-dev` on Debian/Ubuntu.

## 2. Automated gates (headless, both platforms)

```sh
cargo build --release --workspace
cargo test --workspace
cargo run --release -p owb-cli -- selftest
node --check app/web/app.js && node --check app/web/plate.js && node --check app/web/preview-worker.js
cargo metadata --locked > /dev/null && echo metadata-locked-ok
python3 perf/gui_profile.py --self-test
python3 perf/gui_profile.py --step-ids
```

Expected: workspace tests **1,323 passed, 0 failed**; selftest **ALL PASS (9/9)**; `node --check`
silent exit 0; `perf/gui_profile.py --self-test` prints `self-test: ok` and exits 0; `--step-ids`
lists the plate control ids (`#btnPlay`, `[data-param="look.exposure"] .pl-knob`, `#rackGlyphSlot`,
`#settingsDialog`, …). Quote the `test result:` lines and the selftest summary.

The GUI crate is a separate workspace (`app/src-tauri`, own `Cargo.lock`):

```sh
# Linux
cd app/src-tauri && cargo test --no-fail-fast && cargo build --release

# Windows (PowerShell)
cd app\src-tauri; cargo test --no-fail-fast; cargo build --release
```

The binary lands at `app/src-tauri/target/release/owb-gui` (Linux) or
`app\src-tauri\target\release\owb-gui.exe` (Windows). Quote the GUI `test result:` line; a GUI
test failure is a finding even when the workspace suite is green.

## 3. CLI smokes (both platforms)

Run deterministic smokes twice and byte-compare the outputs.

```sh
# a headless show: WAV + PNG + JSONL control track
target/release/owb show tests/data/showcase/showcase.owb --dry --clock internal \
    --bpm 120 --length 2 --wav a.wav --out a.png --control a.jsonl
#   (Linux: target/release/owb …) — re-run to b.* and compare hashes

# whole-timeline WAV + one beat frame
target/release/owb project render tests/data/showcase/showcase.owb \
    --wav proj.wav --out frame.png --beat 8

# what the box can drive
target/release/owb play --list-devices
target/release/owb project play --list-ports
```

Expected: files exist with non-zero size, PNG starts with the PNG signature, two runs hash
identically, `--list-devices` names the default output (ALSA/PulseAudio on Linux, WASAPI on
Windows — `docs/windows.md` §10 shows a Windows line). `--list-ports` may print `no MIDI input
ports reported by the host`; that is not a failure unless a controller is plugged in.

## 4. Launch the app

Linux: `app/src-tauri/target/release/owb-gui`; Windows:
`app\src-tauri\target\release\owb-gui.exe`. Give the first WebView2 paint a few seconds on
Windows. The window is 1440×880 by default; check once at 100 % and once with Windows display
scaling at **125 %** (see §5). There is no top bar and no bottom status bar — the nameplate
carries `RACK │ SEQ` and the keys, and each surface has its own 26 px status strip.

Open `tests/data/showcase/showcase.owb` with the nameplate **OPEN** key (or switch the rocker to
`SEQ` and open it there). The showcase is 9 cues / 68 beats, so the SEQ deck fills with cue
modules (the deck pages beyond nine).

## 5. Per-surface checks

### 5.1 Rack (the instrument plate)

1. **Boot / layout.** Nameplate `OWB 2400 · XY SCOPE · P31`, LCD `FRAME 000 / 119 · 512² ·
   IDEAL-DC`, panels A SOURCE, B SHAPE, C MOTION, D SCAN, E SCREEN · LOOK, F OUTPUT, G MIXER
   around the CRT, transport row and flow strip. Status strip reads `READY · LOOP ON · 120 FR`
   (or `READY · NO SOURCE` with an empty text) and shows the source + `120.0 BPM · 4/4 · 1600
   SMP/FRAME @ 96 KHZ`. No page scrollbars at 1440×880; every text ≥ 9 px.
2. **Source.** Click the glyph slot (`TEXT`) → the LCD opens an editor; type `ABCD`, Enter →
   the preview follows and the glyph readout updates. Switch the `TEXT │ FILE` rocker to FILE,
   pick an SVG/PNG with an obvious orientation: it renders **upright** (the source passes
   through `reflect`), the kind badge and path show, and the glyph slot hides. Drop a file on
   the panel A drop target — same result.
3. **Shape / 3D.** Drag `FIT MARGIN`, `ROTATE`, `SCALE X/Y`, `OFFSET X/Y`; double-click a knob
   to type an exact value in the LCD; arrow keys and PageUp/PageDown/Home/End work too. Offset
   X/Y translate only — width and height unchanged. Open `▸ 3D TRANSFORM`: `xform.rx/ry` tilt,
   `cam.mode → persp` + yaw/pitch orbit, `warp.kind` + `warp.amount` deform (`amount = 0` is the
   identity); `xform.tz/sz` stay inert under ortho (expected).
4. **Motion / Scan.** `motion.preset` → `sway` then `spin_z`, press `Space`: the trace animates
   and the loop is `motion.loop` frames; `off` is static and disables amp/period/phase.
   `scan.samples` changes trace resolution; `order` and `budget` change the scan allocation.
5. **Edit classes / fast seek.** Drag a signal knob (e.g. `ROTATE`): it prints immediately and
   the `MOD · SEEK` chip appears while the fast-seek frame is on screen; release/wait → the
   exact frame replaces it and the chip clears. Edit a Look knob (`EXPOSURE`): no fast-seek; a
   drag coalesces for 30 ms while the knob is down, and the release renders one exact frame at
   once.
6. **G MIXER.** `SOURCE B` rocker `OFF │ FILE │ STREAM` (`STREAM` appears only on a host with a
   capture device); pick a stereo WAV bed; `A`/`B` gain knobs and `XFADE` change the readout
   (`A 1.000 · B 0.000`); `LAW` cycles `Linear · Equal pwr · Smooth` (the full names show in
   the LCD while editing). `STREAM`: the `Input` select lists `default input` plus every
   capture device (loopback endpoints on Windows/macOS); `↻` re-lists; playing feeds channel
   B through the 40 ms ring (HW16) and `#rackMixStreamStat` shows `48 kHz · 2 ch · … ms
   buffer · dropouts N`; the playing preview draws the captured mix while the paused preview
   stays channel A only (`preview shows channel A only while paused`). `M`/`MUTE` toggles the
   monitor mute (badge `MUTED` in the strip).
7. **Audible Play.** With a real output device and `SOURCE B` off or a bed loaded, press
   `Space`/Play: the preview plays and the audible play thread starts (`PLAYING · …` in the
   strip, the audio line shows `audio: <device> · <fps> fps`). Listen for a clean tone; no
   clicks/dropouts, `underruns` stays 0 in the play-thread status (`rack_play_status`).
   `M` mutes/unmutes with **no click** (5 ms ramp); `Space` stops; the line returns to
   `audio: preview only · <fps> fps`.
8. **Reset.** Change `ROTATE`, `motion.preset`, `warp.amount`; press the plate `RESET` key →
   every registry control returns to its default and the frame re-renders. `LOOK DEFAULTS`
   (panel E / Settings) resets only the four `look.*` ids. The audio device and `settings.json`
   are untouched.
9. **MIDI CC learn.** Right-click a signal knob (e.g. `ROTATE`) → the value slot shows `LEARN …`,
   the LCD says `move a CC`, the strip says `<id> · move a CC`. Move a controller knob → the
   binding completes (`MIDI learn: CC n → id`), the knob gets a `CC n` mark, the `D` drawer's
   `CC BINDINGS` lists it. Move the controller again: the arc/value follows (the `MOD · SEEK`
   chip while moving, clears ~300 ms after the last CC); while playing, the audio follows
   through the 5 ms ramp. Right-click a bound knob → unbind. Try to bind **CC 20–23** → refused
   with `MIDI refused · CC nn reserved for the mixer` (full message in the developer log);
   screen-class ids are refused as not signal-class. A second right-click or `Esc` cancels a
   learn. Save a `.osc` with a binding, reopen it → the binding and mark come back.
10. **Export PNG.** `E` → pick a path → the current frame is written as PNG; `file` shows the
    PNG signature and a sensible size. On SEQ/Stage it exports the shown project frame.
11. **Render.** `R` opens the Render sheet (see §5.4).
12. **Settings.** `S` opens Settings (see §5.4).

### 5.2 Sequencer (SEQ)

1. **Open / header.** `OPEN` picks `tests/data/showcase/showcase.owb` → the rocker shows `SEQ`,
   the header LCD reads `BEAT 0.00 / 68.0 · CUE 01 / 09 · BOOT-TITLE · 120.0 BPM`, the status
   strip `READY · 9 CUES · 68.0 BEATS · LOOP ON`. The preview shows the lit frame.
2. **Sequence deck.** Nine modules on the proportional rail (starting 01 BOOT-TITLE `cut`
   16.0 b, 02 MORPH-MERGE `morph` 4.8 b, 03 SWEEP-OUT `blend` 2.0 b), ruler, scrubber,
   carriage and `CLOCK INTERNAL · QUANTISE BEAT · OSC OFF` foot. Click a module → selects +
   seeks; `Digit3`–`Digit9` jump to cues (Digit1/2 switch surfaces); `Space` plays/pauses,
   `←`/`→` step the beat ±1, `Home` beat 0, `L` loop, `BPM` knob 20–300.
3. **Cue field.** Edit `KIND` (cut/blend/morph), `EASE`, `BEATS`, `LEN` (double-click/click to
   type; 0.25–1024, 0.25 step); `+ CUE`, `×`, ◀ ▶ move; each edit saves through `project_save`
   (one batch per frame) — a refusal shows `ERROR · <message>` and snaps the value back. Dirty
   shows `•` in the status strip and leaving asks before discarding.
4. **Scene panels.** Signal knobs `FIT`, `WARP`, `MOTION`, `PERIOD` edit the selected cue's
   scene override; Look knobs `EXPOSURE`, `BLOOM`, `HALATION`, `PERSISTENCE` are preview-only
   (the panel says `PREVIEW ONLY · NEVER IN THE AUDIO`). The frame changes; the audio does not
   change for Look.
5. **Triggers.** `EDIT` opens the trigger sheet: `On / Value / Action / Target` rows, `+ row`,
   `SAVE TRIGGERS`, close. A row the table cannot edit stays as a disabled `read-only · kept
   as-is on save` row with its raw JSON in the title; save it untouched and confirm the file
   is byte-identical for that row. The jack bay shows up to six summary rows (`+N more rows`).
6. **Go live / live config.** `DRY`, `CLOCK internal|midi`, MIDI port + refresh, `OSC` port,
   `QUANTISE now|beat|bar`, `DEVICE`, live readout. `G` / **GO LIVE** starts the live run
   (status `● LIVE …`, `RUNNING`), `STOP` ends it. `Space` plays the SEQ preview. With an OSC
   port open, send `/owb/session/next` and watch the message counter.
7. **Save.** `SAVE` writes the `.owb` (bpm, loop, cue lengths, triggers) and the status flashes
   `saved <path> — bpm …, N cues, M trigger rows`. Refuses a `.owb` save over a graph JSON path.
8. **Stage.** `STAGE` or `F` enters Stage; `Esc` returns to SEQ with state intact.

### 5.3 Stage

1. Enter from Rack and from SEQ (`STAGE` key / `F`). Full-window dark ground with the centred
   590×602 bezel, 512×512 phosphor glass and the bottom-left HUD chip row (`● LIVE · boot-title
   → morph-merge · BEAT 0.00 · BAR 1.1 / 17 · Q beat · 60 FPS`) and bottom-right key hints
   (`H HUD · F FULLSCREEN · ESC BACK`).
2. `H` toggles the HUD; 5 s without input fades it; any other key or pointer move brings it
   back. `F` toggles fullscreen (the Tauri `set_fullscreen` command; fall back to browser
   fullscreen if the command is refused); `Esc` exits to the surface it came from. From Rack,
   `Space`/`←`/`→`/`Home`/`M` mirror the Rack transport; from SEQ, `Space`, cue steps, `G`,
   `Digit1`–`9`. With the mix muted, the HUD shows `MUTED`.
3. Error path: a failed render keeps the last frame on the glass and shows the red error
   badge; the HUD still reads live state.

### 5.4 Sheets and drawer

1. **Render (`R`).** Same eight sections and 36 ids as before, styled on the plate:
   `SOURCE` (`SEQ timeline (.owb)` / `Rack loop`; SEQ disabled + note when no saved project);
   `OUTPUT` (`Audio + video (WAV + MP4)` / `Audio only (WAV)`; AV disabled + note when
   `ffmpeg` is missing on `PATH`); `RASTER` 512² / 1024² / 2048² / 4096²; `FRAME RATE` 30 / 60
   / 120 fps; Rack `LOOP` repeats 1–8 with readout + motion-off note; read-only `MIXER` line
   (`B: off`, the live mixer summary, or `mix: per oscillation (document)`); `DESTINATION`
   (`Choose…` + derived `.wav`/`.mp4` list); `PROGRESS` bar/stage/elapsed/ETA/state tag/result/
   outputs; `RENDER` / `CANCEL` / `CLOSE` (close disabled while running; Esc/backdrop inert
   while running).
   - **Hardware:** run `Audio + video` on the Rack loop at 1024² / 60 fps → `<base>.wav` and
     `<base>.mp4` appear, `ffprobe` reads the expected duration/size and the WAV is 24-bit
     stereo at `fps × samples/frame`; repeat at 2048² and 4096² (120 fps for one of them) and
     for `SEQ timeline` on `showcase.owb`; run `Audio only` and confirm only `.wav` is written;
     hide `ffmpeg` (rename it / use a PATH without it) → the AV tab disables and the note says
     so; `CANCEL` mid-video leaves no partial file and shows `Cancelled — no files written`.
2. **Settings (`S`).** `AUDIO`: output device list + Refresh + note (`live_devices`); `MIDI IN`:
   enable checkbox, input device, Refresh + note (`midi_ports`), persisted in `settings.json`;
   `PLAYBACK`: preview raster 256/384/448/512/640/768, preview fps 1–60, replay tail/settle;
   `OUTPUT`: NDI output checkbox + source name + status note from `video_out_status` — on a
   base build the note reads "This build has no NDI output …"; on an `--features ndi` build
   with the NDI 6 runtime installed the note goes from `NDI armed` to `NDI live — "<name>" ·
   N frames sent` while Stage is up, and a missing runtime shows `NDI error — …`; `SCREEN`: look rows
   (`look.exposure/bloom/halo/persistence`), blanking, Look type Scope/Oracle, profile select,
   `RESET LOOK DEFAULTS`; `VERSION`; `SAVE` / `RESET TO DEFAULTS` / status. Save persists
   across restart; Reset returns `{System default, 512, 10}`; an old `previewRes: 1024` loads
   as 768 (nearest allowed raster). Enable MIDI IN with a real controller → `midi_ports` opens
   the port; after saving, move a bound knob's CC and confirm the arc/value follows in the
   preview and the audio thread. The SEQ `DEVICE` select defaults to the saved output device.
3. **`?` key map.** `?` opens `Key │ Rack │ SEQ │ Stage`; `Esc`, the `×` button and a backdrop
   click close it; while open, transport/global keys are swallowed.
4. **`D` drawer.** Closed ⇒ nothing developer-only visible. `D` / the plate `DEV` key opens
   the 420 px right drawer with 12 collapsible sections: Timings, Budget, Client, Metrics,
   Pipeline, Profile, Session log, Reading guide, Debug trace (scope/split/debug canvas +
   tooltip + legend), Graph JSON (copy/apply/rebuild + facts), Show cue facts + trigger fire,
   and `CC BINDINGS`. Reopen `Debug trace` → canvas re-measures/draws; `Graph JSON` →
   textarea refreshes; `Session log` → log redraws. `×` / `D` / `Esc` closes it.
5. **Error banner.** A bad `.owb` load, a refused `project_save` or a failed render shows the
   shared banner over SEQ/Stage and the red panel chip + `ERROR · …` strip text on Rack — never
   a modal on Rack. `#errorClose` dismisses it.

### 5.5 Keyboard map (expected)

| key | Rack | SEQ | Stage |
|---|---|---|---|
| `1` / `2` | switch surface Rack / SEQ | switch surface Rack / SEQ | SEQ Stage: jump to cue 1 / 2 |
| `3`–`9` | — | jump to cue 3–9 | jump to cue 3–9 |
| `Space` | play/pause (preview + audible) | play/pause SEQ preview | Rack Stage: Rack transport; SEQ Stage: SEQ preview |
| `←` / `→` | step frame | step beat ±1 | Rack Stage: step frame; SEQ Stage: previous/next cue |
| `Home` | frame 0 | beat 0 | Rack Stage: frame 0; SEQ Stage: beat 0 |
| `E` | Export PNG | Export PNG | — |
| `R` | Render sheet | Render sheet | — |
| `S` | Settings | Settings | — |
| `D` | drawer | drawer | drawer |
| `L` | loop | loop | — |
| `M` | mute | — | Rack Stage mute |
| `G` | — | Go live / Stop | SEQ Stage Go live / Stop |
| `F` | enter Stage | enter Stage | fullscreen toggle |
| `H` | — | — | HUD toggle |
| `?` | key map | key map | key map |
| `Esc` | close sheet / open layer | close sheet / open layer | exit Stage (after closing a layer) |

On every surface a focused button/keycap must not swallow `Space`; `Esc` blurs a text field.

## 6. Windows scaling and fullscreen hardware checks

- **WebView2 at 125 %.** Set Windows display scaling to 125 % (or use `WEBVIEW2_ADDITIONAL_
  BROWSER_ARGUMENTS="--force-device-scale-factor=1.25"`), open the app at the maximum window
  size: the nameplate keys stay on one row, no surface scrolls sideways, the 26 px status strip
  stays visible, the Settings sheet scrolls only inside its card (its content is taller than
  880 px — measured 1057 px with OUTPUT, 943 px before it; the card keeps `overflow-y: auto`),
  and the drawer scrolls only vertically. Repeat at 100 %.
- **Fullscreen.** `F` in Stage on Windows and Linux: the window fills the monitor (no window
  title bar), the tube re-centres and the HUD/hints stay inside the screen; `Esc` restores the
  previous surface at windowed size. If `set_fullscreen` is refused on the platform, the
  browser `requestFullscreen()` fallback does the same.
- **125 % font minimum.** Every visible plate string stays readable (≥ 9 px CSS at 100 %,
  effectively larger at 125 %); no clipped values on the nameplate LCD or status strip.

## 7. Screenshots to capture

Replace the current harness captures (1440×880, mock bridge) with real-window captures at
**1440×880, device scale 1**, same names so the README and `docs/gui.md` links line up. Keep the
caption in the docs noting they are real app captures once replaced.

| file | surface / state | viewport |
|---|---|---|
| `docs/images/owb-gui.png` | Rack booted, text source `OWB`, `ideal-dc`, paused frame — also the README hero | 1440×880 |
| `docs/images/owb-gui-rack.png` | Rack, same default state | 1440×880 |
| `docs/images/owb-gui-sequencer.png` | SEQ, `tests/data/showcase/showcase.owb` open (cue field, scene panels, triggers, live config, three deck modules) | 1440×880 |
| `docs/images/owb-gui-stage.png` | Stage from SEQ with the HUD visible | 1440×880 |
| `docs/images/owb-gui-render.png` | Render sheet open over Rack (source Rack loop, AV output, destination/progress visible) | 1440×880 |
| `docs/images/owb-gui-settings.png` | Settings sheet open (AUDIO, MIDI IN, PLAYBACK, OUTPUT, SCREEN, VERSION) | 1440×880 |
| `docs/images/owb-gui-drawer.png` | Rack with `D` drawer open (Debug trace canvas visible) | 1440×880 |

Every image under `docs/images/` must be referenced by a doc: the set above plus
`owb-icon.png`, `owb-scope.png`, `owb-rotate.gif` (README) — do not add unreferenced files.

## 8. Live hardware checklist (needs the human, per platform)

| # | check | pass criteria | Windows | Linux |
|---|---|---|---|---|
| HW1 | Rack audible play (`Space`), default output | audible stereo trace; `PLAYING · …`; `underruns` 0 in `rack_play_status`; preview follows the play thread | | |
| HW2 | Rack mute `M` while playing | instant mute, **no click**; unmute no click; `MUTED` badge; frame counter keeps rising | | |
| HW3 | Rack mixer with a WAV bed (`SOURCE B` + gains/law/xfade) | audible balance changes; no click on gain/xfade/law moves; `A … · B …` readout follows; `MIXER` line in Render matches | | |
| HW4 | Real MIDI controller → CC learn | right-click knob, move CC → `CC n → id`; knob arc/value follows; `MOD · SEEK` clears ~300 ms after the last CC; audio follows with no zipper; CC 20–23 refused | | |
| HW5 | Settings → MIDI IN | enable + pick the controller port, Save → survives restart; move a bound CC → knob follows; Disable closes it | | |
| HW6 | Render sheet `Audio + video` (Rack loop, 1024² / 60 fps) | `<base>.wav` + `<base>.mp4` written and playable (`ffprobe`: 24-bit stereo at `fps × samples`, expected duration); result summary matches | | |
| HW7 | Render sheet `Audio + video` at 2048² and 4096², 30 / 60 / 120 fps | files valid; progress/ETA advance; no memory blow-up; CPU/GPU not wedged | | |
| HW8 | Render sheet `SEQ timeline` on `showcase.owb` | `kind:project` job writes both files; `MIXER` line reads `mix: per oscillation (document)` | | |
| HW9 | Render sheet `Audio only` and ffmpeg missing | audio-only writes `.wav` only; with `ffmpeg` off `PATH` the AV tab disables + note; `CANCEL` leaves no partial file | | |
| HW10 | Stage `F` fullscreen + `Esc` + `H` | native fullscreen fills the monitor; Esc returns to previous surface; HUD fades ~5 s and `H` toggles | | |
| HW11 | WebView2 / WebKit at 125 % scaling | no clipping or sideways scroll; sheets fit; status strip visible | | |
| HW12 | SEQ Go live (dry / internal / MIDI if port / OSC port) | status `● LIVE`, beat advances, cue follows, OSC verb counted, `STOP` clean; MIDI clock follows the controller when a port exists | | |
| HW13 | SEQ trigger sheet save | edited rows save; read-only pass-through rows stay byte-identical; file reload shows them | | |
| HW14 | Export PNG (`E`) on Rack and SEQ | file written, correct surface frame, PNG signature; reopens in an image viewer | | |
| HW15 | Console | no uncaught JS error, no failed Tauri command during HW1–HW14 | | | |
| HW16 | Rack `STREAM`: `SOURCE B` → `STREAM`, pick an input/loopback device, play | `#rackMixStreamStat` shows rate/channels/buffered ms, dropouts stay low; mixing another source into the device is audible in channel B; the scope shows the captured trace while playing | | |
| HW17 | Rack `STREAM`: unplug the device mid-run / reopen a `.osc` naming a missing device | play thread reports the error in the `#rackAudioLine` title or `#mixStreamStat` note; a missing saved device falls back to the default input with `saved device not found — using default input`; no crash | | |
| HW18 | Rack audible play latency (#35): play, then move a gain/fader knob | `rack_play_status.bufferedMs` sits at 1–2 frames (≈ 17–33 ms at 60 fps / 96 kHz, not the 682.7 ms ring capacity); `latencyMs` ≈ fill + device buffer (> 0, tens of ms) and the audio line shows `· <ms> ms`; the knob change is heard within a frame or two (no ~0.1 s lag); `underruns` stays flat after startup; with `n = 4096` the ring is 170.7 ms of capacity and the readout says so | | |
| HW19 | Stage NDI output (issue #28; build with `--features ndi`, NDI 6 runtime installed) | enable Settings **OUTPUT**, enter Stage → an NDI receiver on the LAN (Studio Monitor) shows the Stage frame at the preview rate; `video_out_status` shows `active` with frames rising; exiting Stage stops output; a build without `ndi` or with the runtime removed reports the note/error and Stage still works | | |
| HW20 | Latency + glitch telemetry (issue #49): Rack play and SEQ Go live on a real output | `rack_play_status` / `live_status` report `underrunsStartup` > 0 from the device open and `underrunsXrun` 0 over a clean minute; `latencyMs` > 0 (tens of ms); `realtimeDenied` false on a host that grants `rtprio`/`CAP_SYS_NICE` (Linux) or on Windows (MMCSS) — a default desktop user or container may show true and still play; `owb play` prints `silence N samples (startup A, drain D, xrun X)` with `D` > 0 and `X` 0 | | |

## 9. What is NOT expected to work yet — do not file these

- **Stream capture needs a real input device** (`STREAM` source): on a host with no capture
  device the mixer keeps `OFF │ FILE` and an `.osc` whose `mix.source` is `"stream"` falls back
  to off; offline renders refuse `stream` and project playback runs channel B silent
  (`docs/mix.md`). Real-device behaviour (WASAPI loopback, PipeWire monitor, hotplug) is
  HW16–HW17.
- **MIDI CC is signal-class only**: screen and verb ids are refused; **CC 20–23** are reserved
  for the mixer. A loaded `.osc`/custom graph follows a CC on the audible play thread and the
  knob echo, but the preview frame does not rebuild the custom graph.
- **One oscillation in Rack**: there is no `morph` node in the Rack graph; morph is a SEQ cue
  transition. Importing an `.osc` into an open project and opening an embedded oscillation
  from a SEQ cue module in the Rack editor are not wired.
- **Paused look edit latency**: inside the 20 ms UI budget in the headless measurement after the
  commit-path fix (15.1 ms median, p95 19.9 ms); signal-class fast-seek stays inside 40 ms.
- **Render hardware** needs `ffmpeg` on `PATH` for the MP4; without it the sheet offers audio
  only. The mock harness proves the flow; the real encoder is HW6–HW9.
- **Stage** is the window surface only: NDI/Spout and recording are later work; `owb scope` is
  the standalone preview.
- `--clock midi` together with `--dry` is a usage error by design; a machine with no MIDI
  interface reports no ports (expected).
- `owb show --dry` without `--events` writes an empty control log (zero lines is correct).

## 10. Run sheet (fill in, one per machine)

```
machine:            <hostname>
OS / rustc:         <windows 11 / ubuntu 24.04 ; rustc --version>
commit:             <git log -1 --oneline>
```

| # | check | expected | observed | pass |
|---|---|---|---|---|
| 2.1 | `cargo test --workspace` | 1,323 passed, 0 failed | | |
| 2.2 | `owb selftest` | ALL PASS (9/9) | | |
| 2.3 | `node --check app/web/*.js` | exit 0 | | |
| 2.4 | `perf/gui_profile.py --self-test` | `self-test: ok`, exit 0 | | |
| 2.5 | `app/src-tauri` `cargo test --no-fail-fast` | all pass (quote count) | | |
| 2.6 | `cargo build --release` (app) | `owb-gui` built | | |
| 3.1 | `owb show … --dry` | summary line; 3 files; 2 runs identical | | |
| 3.2 | `owb project render … --beat 8` | WAV+PNG; 2 runs identical | | |
| 3.3 | `play --list-devices` | default device named | | |
| 3.4 | `project play --list-ports` | port or clean `no ports` | | |
| 5.1.1 | Rack boot / layout / status strip | nameplate + A–G, READY, no scroll | | |
| 5.1.2 | Rack source: LCD text edit + file pick/drop upright | preview follows | | |
| 5.1.3 | Rack shape/3D: drag, LCD, keys, 3D rows | trace follows, offset no stretch | | |
| 5.1.4 | Rack motion/scan | preset animates, off static | | |
| 5.1.5 | Rack fast-seek chip + exact replay | MOD · SEEK then clears | | |
| 5.1.6 | Rack G MIXER + MUTE | readout/law/mute follow | | |
| 5.1.7 | Rack audible play (`Space`) | HW1 | | |
| 5.1.8 | Rack RESET / LOOK DEFAULTS | defaults restored | | |
| 5.1.9 | Rack MIDI CC learn + echo + unbind + `.osc` round-trip | HW4 | | |
| 5.1.10 | Export PNG (`E`) | HW14 | | |
| 5.1.11 | Render sheet (`R`) | HW6–HW9 | | |
| 5.1.12 | Settings (`S`) | HW5 / persistence | | |
| 5.2.1 | SEQ open showcase → header + status | 9 cues, 68 beats | | |
| 5.2.2 | SEQ deck + transport keys | modules, scrub, `Digit3`–`9` | | |
| 5.2.3 | SEQ cue field edit + save + rollback | `project_save` batch | | |
| 5.2.4 | SEQ scene signal / Look | preview follows, audio unchanged (Look) | | |
| 5.2.5 | SEQ trigger sheet + pass-through rows | save verbatim | | |
| 5.2.6 | SEQ GO LIVE / live config | HW12 | | |
| 5.2.7 | SEQ SAVE `.owb` | status `saved …` | | |
| 5.2.8 | SEQ STAGE / Esc return | state intact | | |
| 5.3.1 | Stage layout from Rack and SEQ | tube + HUD + hints | | |
| 5.3.2 | Stage `H` fade, `F`, `Esc`, MUTED | HW10 | | |
| 5.3.3 | Stage error badge keeps last frame | badge + frame | | |
| 5.4.1 | Render sheet fields + cancel + ffmpeg-missing | HW6–HW9 | | |
| 5.4.2 | Settings fields + reset + old raster clamp | HW5 | | |
| 5.4.3 | `?` key map open/close | columns Rack/SEQ/Stage | | |
| 5.4.4 | `D` drawer: 12 sections, debug/graph/log refresh | all present, scrolls | | |
| 5.4.5 | Error banner over SEQ/Stage + Rack chip | no modal on Rack | | |
| 5.5 | Keyboard map (Space/arrows/Home/E/R/S/D/L/M/G/F/H/?/Esc/1–2/3–9) | every row | | |
| 6.1 | Windows 125 % scaling | HW11 | | |
| 6.2 | Fullscreen native + fallback | HW10 | | |
| 7 | Screenshots captured / refreshed | files present, every image referenced | | |
| 8 | Console clean | HW15 | | |

File one issue per failure: what you ran, the verbatim output (or the DOM state / step number
and console text), the commit, the OS and rustc version.

## 11. Defect-pass re-check (laptop reports at c936338)

The B01–B49 fixes are merged; these items can only be confirmed on real WebKitGTK (Linux) /
WebView2 (Windows) or with hardware:

| # | check | pass criteria | Windows | Linux |
|---|---|---|---|---|
| R1 | B03 — SEQ/Stage readouts while the preview plays (beat, OSD, cue, bar) | values move during playback and match on pause; no stale beat | | |
| R2 | B05 / B11 — SEQ after-list and SEQ LCD at ≤1320 px and narrow widths | after-list scrolls, LCD ellipsizes, no overlap with the tempo cell | | |
| R3 | B49 — long status-strip flash message | message ellipsizes inside the strip, no overflow | | |
| R4 | B17 — MIDI CC learn cancel (Esc / right-click) with a real controller or loopMIDI | LCD returns to the idle readout; next CC does not bind the old knob | | |
| R5 | B26 — audible tempo change before SAVE | playing Rack follows the BPM knob; the `.osc`/`.owb` file changes only on SAVE | | |
| R6 | W3/W4 keyboard and state flows — modal Tab trap, `?` from base layer, range slider shortcuts, custom-graph Play/Render refusal, live lock | behave as in `docs/gui.md` | | |
