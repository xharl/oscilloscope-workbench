# app — Oscilloscope Workbench desktop GUI (Tauri v2)

The desktop workbench front end: a real-time, photoreal CRT scope view, a sample-level debug
trace, and an editable signal rack backed by the headless core (`owb-graph`, `owb-sim`, …).

![Oscilloscope Workbench GUI](../docs/images/owb-gui.png)

## Run

```sh
cd app/src-tauri
cargo run --release
```

Linux prerequisites (present on the ThinkPad): `webkit2gtk-4.1`, `gtk+-3.0`, `javascriptcoregtk-4.1`,
and a working display session. The app is excluded from the root cargo workspace and has its own
`Cargo.lock` / `target/`.

## Windows

Same commands, MSVC toolchain: rustup `stable-x86_64-pc-windows-msvc` + Visual Studio Build Tools
2022 (*Desktop development with C++*) + the WebView2 runtime (preinstalled on Windows 11).

```bat
cd app\src-tauri
cargo build --release
target\release\owb-gui.exe
```

`cargo run --release` does the same. `bundle.active` is `false` in `tauri.conf.json`, so there is
no installer and no `cargo tauri build` step: `owb-gui.exe` *is* the app (the `web/` frontend and
`icons/icon.ico` are embedded at build time; `tauri-build` needs the `.ico`, so keep it
committed). Audio-device playback and MIDI input are CLI-only for now — WASAPI output via
`owb play`, WinMM ports via `owb project play --list-ports`. Prerequisites, the CLI build, the
perf expectations and a troubleshooting table: [`../docs/windows.md`](../docs/windows.md).

## What it does

- **Scope view** — renders the graph's final frame through `ScopeSim::render_rgb` (photoreal P31
  CRT composite) or `ScopeSim::render` (grayscale oracle raster). A square screen bezel, graticule,
  OSD, and captions frame it as an instrument.
- **Debug view (canvas)** — draws the scanned frame (`Frame { n, xy, z, seam_jump }`) as polylines
  coloured by per-sample step speed (slow → slew → fast), subsampled sample dots, blanked Z
  transitions as dashed amber, and the closing seam highlighted with its jump distance. Hovering
  shows the nearest sample index and coordinates. Batched `Path2D` passes, a cached offscreen
  graticule and no per-segment `shadowBlur` keep 1 600-sample redraws cheap; playback redraws the
  debug canvas every second frame with every second sample while paused frames stay exact.
- **Signal rack** — Source (Hershey text with height, or an imported file), Fit margin, Transform
  (rotate/scale/X/Y offsets), Warp (bend/twist/taper/spherize with amount + axis), Scanner
  (samples, solve/preserve order, length/time/uniform budget, hard-jump/Z blank, blank samples) and
  Motion (sway/spin/pulse + loop length). Every rack edit rebuilds the project `Graph` JSON.
- **Looks and profiles** — five `ScopeProfile` presets (`ideal-dc`, `ac-soundcard-15.9hz`,
  `tek-2205-like`, `vectrex-like`, `dso-xy-like`), Scope vs Oracle look, raster 256–768, and Tube
  controls for CRT exposure, bloom, halation and persistence.
- **Transport** — frame-accurate timeline over the deterministic animation loop: play/pause
  (Space), step (←/→), Home reset, scrub, preview rate (6–24 fps), live frame/time readout.
  Playback composites a 256² preview while the simulator beam/analog state stays at the chosen
  raster, then re-composites full quality on pause without replaying frames.
- **Analyze panel** — wall-clock frame time split into graph/scanner eval, CRT composite and
  advance, the 16.7 ms builder budget, client IPC/apply/decode timings, samples/frame, scope rate,
  seam jump, node count, peak energy, lit-pixel fraction, pipeline order, device profile and a
  session log.
- **Project files** — Open/Save `.json` graph projects and Export PNG via native dialogs
  (`tauri-plugin-dialog`); the Project tab shows the live graph JSON with Apply JSON / Copy /
  Rebuild-from-rack. Loaded or applied JSON runs as a custom graph until a rack control changes.

## Architecture

- `web/index.html`, `web/styles.css`, `web/app.js` — zero-build static frontend (no framework, no
  npm step). Uses Tauri's global `core.invoke` bridge.
- `src-tauri/src/lib.rs` — Tauri commands plus the render `Engine`. A dedicated worker thread owns
  the compiled `Plan` and stateful `ScopeSim` (avoiding `Send` requirements and serialising
  frames). The engine caches the plan by graph JSON and the simulator by (profile, look, raster,
  fs, tube params), advances skipped frames through the analog chain + beam without compositing
  (exact state parity, tested), reuses existing beam energy when re-rendering the same frame,
  applies per-frame transform animation with `Plan::set_params` invalidation and returns PNG
  (paused) or raw RGB8 (live preview) plus metrics and debug samples. Live preview keeps the
  beam/analog state at full raster and composites the CRT look at `previewResolution` from a
  downsampled energy buffer; paused export recomposites full-res energy if needed. `profile_note`
  appends per-frame JSONL telemetry when `OWB_GUI_PROFILE_LOG` is set (batched by the frontend).
- A `reflect` graph module (Y negation) turns the Y-up Hershey text generator into the frame's
  screen-down coordinates before `fit`; built-in `transform` clamps scale to positive values, so
  reflection needs its own node. It is a built-in of `owb-graph`'s registry (the GUI registry
  re-registers the same module).
- Generation is deterministic: frame `k` is `f(graph, k)`; the preview cap only changes the CRT
  composite raster, not the simulator state or geometry.
- The shared core `CrtLook::render` splits composite rows and bloom blur passes into row bands
  (up to 8 threads via `available_parallelism`) with byte-identical output; `CrtLook::render_with`
  + `CrtTables` cache the per-look tables for a look that does not change. `cargo test -p owb-sim`
  (58 tests) pins exposure/chroma/graticule/bloom/vignette behaviour, the CRT ≤ 2 LSB delta
  against the pre-optimisation replica, and the f32 blur accuracy.

## Tests

```sh
cd app/src-tauri && cargo test --lib      # 9 engine tests (render, oracle, imports, animation, seek parity, preview raw/export/parity, reflect)
cargo test --workspace                   # core crates
```

The frontend was smoke-tested in Chromium with Playwright against a mock bridge (layout and
control wiring) and the built Tauri binary was exercised under Xvfb at 1440×880 and 1240×840:
first paint, Space playback (40 frames in 4 s at 256² raw-canvas preview, ~10 fps), pause and 512²
restore with no frame replay, text editing (`OWB` → `HI` re-render), Scope→Oracle look switch,
Tube tab, Project tab with live graph JSON. Profiling on the headless software path: paused 512²
frame render 54–75 ms (CRT 52–61 ms after parallel core rendering, down from ~125 ms), playback
10 fps on Xvfb; re-run on the live desktop via XWayland (compositing on) held 41 frames in 4.2 s
with pause at 512² and zero `advance_ms`. Native file dialogs and native-Wayland capture were not
exercised (cua-driver's Wayland backend is opt-in).

## Known limits

- The rack edits a curated linear pipeline (`source → [reflect] → fit → transform → [warp] → scan`);
  arbitrary DAG editing uses the Project JSON tab, not drag-and-drop wiring.
- Audio device output, MIDI/OSC input and scenes are implemented in the core/CLI but not wired to
  GUI controls yet.
- Imported-file orientation is passed through as the importer produced it; text gets the explicit
  reflect node. DXF/G-code Y-up sources may need a custom graph node or rotation until an importer
  screen-orientation convention lands.
