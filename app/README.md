# app — Oscilloscope Workbench desktop GUI (Tauri v2)

The desktop workbench: one window, three surfaces — **RACK** (the TEK-2400 instrument plate and
its CRT), **SEQ** (the `.owb` sequencer deck) and **Stage** (the full-bleed tube) — driven by the
headless core (`owb-graph`, `owb-sim`, `owb-project`, `owb-audio`, `owb-control`).

The full UI reference (every panel, id, dialog and bridge command) is [`../docs/gui.md`](../docs/gui.md).
The manual test sheet is [`../docs/laptop-test.md`](../docs/laptop-test.md); Windows prerequisites
and troubleshooting are in [`../docs/windows.md`](../docs/windows.md).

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

`cargo run --release` does the same. `bundle.active` is `true` in `tauri.conf.json`, so `cargo
tauri build` (Tauri CLI 2.13.x, matching the `tauri` crate) also produces the installers — NSIS
`.exe` on Windows, `.deb`/`.AppImage` on Linux — which is what `release.yml` publishes; plain
`cargo build --release` still builds just `owb-gui`, with the `web/` frontend and `icons/icon.ico`
embedded at build time (`tauri-build` needs the `.ico`, so keep it committed). Prerequisites, the
CLI build, the perf expectations and a troubleshooting table:
[`../docs/windows.md`](../docs/windows.md).

## What it does

- **Rack** — source (Hershey text or an imported SVG/DXF/G-code/STL/OBJ/GLB/PNG/JPG/CSV), shape
  (fit, rotate, scale, offset, warp, hatch, resample), motion presets, scan, screen/look, output
  facts and the channel-B mixer; a 512² CRT preview pushed from the backend preview thread;
  audible Play through the audio device with a 5 ms mute ramp; MIDI CC learn on any continuous
  knob; Reset, Export PNG, Save/Open `.osc`.
- **Sequencer (SEQ)** — the `.owb` deck: cue field (kind, ease, beats, length, start/end,
  after-this-cue), scene-signal and screen-look panels, triggers, Go live (dry, OSC, MIDI clock),
  transport, ruler and the 9-module rail.
- **Stage** — the full-bleed tube with the HUD chip (`H`), fullscreen (`F`), `Esc` back.
- **Render sheet** — Rack loop WAV / audio+video MP4 jobs through the same engine (`render_*`).
- **Settings** — audio output device, MIDI IN, preview raster/fps, screen defaults.
- **Developer drawer (`D`)** — diagnostic sections (debug trace, cue graph, session log, perf).

## Frontend (`web/`)

Zero-build static files, no framework and no npm step; the bridge is Tauri's global
`core.invoke`.

| file | role |
|---|---|
| `index.html` | the three surfaces' markup and the dialogs (`?`, Settings, Render, drawer) |
| `app.js` | state, the bridge, the preview-frame transport (worker + `OffscreenCanvas`), the surfaces |
| `plate.js` | the plate component library: knob, switch, rocker, LCD, CRT bezel, keys, panels |
| `plate.css` | the plate tokens and component styles |
| `rack.css`, `show.css`, `stage.css`, `dialogs.css` | per-surface layout |
| `preview-worker.js` | draws the pushed RGBA frames on the per-target `OffscreenCanvas` |
| `fonts/` | vendored Archivo + JetBrains Mono (OFL) |

## Backend (`src-tauri/src/`)

| file | role |
|---|---|
| `lib.rs` | Tauri commands and the render `Engine` (worker thread, plan/sim caches, CC overrides) |
| `preview.rs` | the preview thread: pushes `[u32 header_len][header JSON][RGBA8]` over a Tauri channel |
| `rack_play.rs` | the audible Rack play thread (cpal ring sink, 5 ms ramp, dry mode) |
| `params.rs`, `render.rs`, `settings.rs` | registry store, render job sheet, persisted app settings |

## Tests

```sh
cd app/src-tauri && cargo test --no-fail-fast   # the app crate (excluded from the workspace)
cargo test --workspace                         # core crates
node --check web/app.js && node --check web/plate.js && node --check web/preview-worker.js
```

On a host without WebKitGTK/GTK the app crate is type-checked for Windows instead:
`cargo check --target x86_64-pc-windows-gnu --tests`; its tests run in CI (`app-linux`, `windows`).
The JS was exercised in headless Chromium against a mock bridge (kept out of tree); the real-app
checks are the laptop runs in `docs/laptop-test.md`.

## Known limits

- The Rack edits the curated plate graph; arbitrary graphs use the custom-graph JSON path (preview
  only — audible play and the Rack render job refuse a custom graph).
- Stream channel B (`source = stream`) needs a real capture device: `audio_inputs` lists the host's
  inputs (plus WASAPI/macOS loopback endpoints); a device-less host keeps `OFF │ FILE`. Real-device
  operation is the laptop checklist (`docs/laptop-test.md` HW16–HW17).
- Hardware-only paths (audible devices, real MIDI ports, real oscilloscope) are verified by the
  laptop checklist, not in CI.
