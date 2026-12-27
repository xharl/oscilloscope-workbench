# Oscilloscope Workbench

[![CI](https://github.com/xharl/oscilloscope-workbench/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/xharl/oscilloscope-workbench/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![Release](https://img.shields.io/github/v/release/xharl/oscilloscope-workbench?include_prereleases&label=release)](https://github.com/xharl/oscilloscope-workbench/releases)

<p align="center">
  <img src="docs/images/owb-icon.png" alt="owb — the 3D wordmark on the virtual scope" width="128">
</p>

A modular workbench that turns digital files (text, 2D vector, 3D meshes, trajectories/G-code,
parametric math) into a stereo audio signal whose XY trace redraws the content on an oscilloscope —
with transforms, warps, morphing, beat-synced animation and external MIDI/OSC control. It runs
headless (`owb` CLI), in a Tauri v2 desktop workbench (`owb-gui`) and as CLAP plugins for the
live instrument and show.

*The mark is the project itself: an extruded `owb` wordmark, hidden-line wireframed and drawn
by the scanner on the virtual scope in phosphor green.*

![owb render --text OWB on the virtual scope (ideal-dc, 1024×1024)](docs/images/owb-scope.png)

![3D owb turntable on the virtual scope](docs/images/owb-rotate.gif)

![Oscilloscope Workbench desktop GUI](docs/images/owb-gui.png)

*The simulator is the display: `owb render --text OWB` on the virtual scope (`ideal-dc`); the
extruded `owb` 3D model as a 60-frame turntable (STL → hidden-line wireframe → the same scan and
CRT look); and the Tauri v2 desktop GUI in `app/` showing the same frame beside its sample-level
debug trace.*

**Status: v0.2.0-beta.1** — headless core, audio output, the desktop GUI and the project layer
are working. `cargo test --workspace` is green (1343 tests), the GUI crate adds 76 tests on the
Linux and Windows CI runners, `owb selftest` passes 9/9 against `tests/data/numbers.json`, and
the CRT accuracy gate holds at 1 LSB @ 512² / 2 LSB @ 1024². The live surfaces are implemented
too: the **instrument** (`owb-instrument`, the 41 registry host parameters), the **show**
(`owb-show-plug` + `owb-react`, triggers and an audio tap) and the standalone `owb scope`
preview. CI runs the whole gate on Linux and on Windows (`test`, `windows` and `app-linux`
jobs: workspace tests, selftest, smokes and the GUI crate's tests; the Windows GUI exe builds
on manual dispatch and both exes on tags in `release.yml`). The GUI is wired to audio-device
playback, MIDI clock input, OSC session verbs, the `.owb` project workbench and a
registry-built Rack (3D transform/camera/warp stack, motion presets, settings dialog, Rack
Reset). See [docs/instrument.md](docs/instrument.md) and [docs/live.md](docs/live.md) for the
live surfaces; design in [docs/live-design.md](docs/live-design.md), roadmap in [ROADMAP.md](ROADMAP.md).

## Download (beta)

Prebuilt binaries for the current beta are on the
[Releases page](https://github.com/xharl/oscilloscope-workbench/releases) (prerelease):
`owb-0.2.0-beta.1-linux-x86_64.tar.gz` and `owb-0.2.0-beta.1-windows-x86_64.zip`, each with a
`.sha256` checksum. Each archive contains the `owb` CLI, the `owb-gui` desktop app and the
licenses.

| platform | `owb` (CLI) needs | `owb-gui` needs |
|---|---|---|
| Linux x86_64 | glibc; `libasound2` for `owb play` | WebKitGTK 4.1 + GTK 3 (`libwebkit2gtk-4.1-0`, `libgtk-3-0`, `libayatana-appindicator3-1`, `librsvg2-2`) |
| Windows x86_64 | nothing extra | WebView2 runtime (present on Windows 11 / recent Windows 10) |

```sh
# Linux
tar -xzf owb-0.2.0-beta.1-linux-x86_64.tar.gz && cd owb-0.2.0-beta.1-linux-x86_64
sha256sum -c ../owb-0.2.0-beta.1-linux-x86_64.tar.gz.sha256   # if you kept the file next to it
./owb selftest
./owb render --text HELLO --out /tmp/hello.png --wav /tmp/hello.wav
./owb-gui
```

```powershell
# Windows (after extracting the zip)
.\owb.exe selftest
.\owb.exe render --text HELLO --out hello.png --wav hello.wav
.\owb-gui.exe
```

## Build from source

Rust 1.80+ is required (`rust-toolchain.toml` pins stable).

**Linux (Debian/Ubuntu)**

```sh
sudo apt-get install -y build-essential pkg-config libasound2-dev \
  libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
  librsvg2-dev libsoup-3.0-dev

cargo build --release -p owb-cli                      # -> target/release/owb
cd app/src-tauri && cargo build --release             # -> target/release/owb-gui
```

No root? `scripts/alsa-dev.sh` extracts the ALSA dev headers into a user prefix and prints the
`PKG_CONFIG_PATH` line to export (CLI only).

**Windows** — MSVC toolchain, Build Tools, WebView2: step-by-step in
[docs/windows.md](docs/windows.md).

**The gate** (what CI checks):

```sh
cargo fmt --all -- --check
cargo test --workspace
cargo test -p owb-control --features link
cargo run -q -p owb-cli -- selftest
cargo run -q -p owb-cli --example crt_profile -- --res 256 --reps 1 --quick
( cd app/src-tauri && cargo test --no-fail-fast )
```

## What it does

```
file → Geo (strokes) → scanner → Frame (N samples/frame) → DSP → WAV / audio device → scope
                              │                                │
                              └─ owb-graph: typed DAG of modules ┘
```

- **Importers** (`owb-import`): Hershey single-stroke text, SVG (`usvg`), DXF (layers → groups),
  STL/OBJ/GLB (feature-edge wireframe), G-code (modal parser, arcs, feed → time weight),
  raster (threshold + marching squares), parametric curves (Lissajous, harmonograph,
  superformula — the `import-parametric` graph node, spec on the node text, and `owb convert`
  `.param` files), CSV waypoints; content-keyed `.owbgeo` cache.
- **Geometry** (`owb-geom`): arc-length resample, RDP, Chaikin, affine transforms, camera
  projection, warps (bend/twist/taper/spherize/polar/noise), morph correspondence plans, fit,
  group select, hatch fill.
- **Scanner** (`owb-scan`): stroke ordering (NN + 2-opt), budget allocation (largest remainder),
  arc-length resampling, transitions (hard jump / Z blank), slew limit / prefilter, seam probe,
  frame metrics.
- **Simulator** (`owb-sim`): the virtual scope — analog chain (quantization, ZOH/sinc, AC
  coupling, skew, gain, amp bandwidth, noise — state carries across frames), beam/phosphor energy
  model, PNG render, 9-case self-calibration suite, five profiles (`ideal-dc`,
  `ac-soundcard-15.9hz`, `tek-2205-like`, `vectrex-like`, `dso-xy-like`), photoreal CRT look.
- **DSP** (`owb-dsp`): RBJ biquads, DC blocker, gain, sum, limiter, audio-rate rotate, frame delay.
- **Graph** (`owb-graph`): `Value` (Geo/Frame/Scalar), `Module` trait, `Registry` with the
  built-in modules (text, fit, scan, transform, project (camera), resample, merge, morph,
  reflect, import-*, warp-*, hatch, select-group), `Graph::compile` (topo sort, cycle/type
  checks), `Plan::eval_frame` with memoisation, `Scene`, JSON serialisation.
- **Control** (`owb-control`): tempo map + internal clock, SPSC event queue, MIDI parser +
  ControlMap, OSC codec, SMF import/export + control-track lines, modulators (keyframes, LFO,
  envelope).
- **Audio** (`owb-audio`): frame ring, output chain (trim/DC blocker/limiter), crossfade,
  `AudioSink` trait + `NullSink`, and the real `CpalSink` device binding (ALSA on Linux, WASAPI
  on Windows: wait-free SPSC sample ring feeding the output callback, automatic f32/i16/…
  format choice, underrun/stream-error counters, device listing). Rate negotiation: a device
  that offers no 2-channel configuration at the requested rate gets the device default (or
  nearest) rate and a producer-side, stereo-linked `StereoResampler` (`owb-dsp`) converts the
  stream — the L/R relation is never touched; `with_strict_rate` restores the error. Fixed
  device buffer (`with_buffer_frames`) and ring size (`with_ring_ms`) are settable, and the
  `owb play` summary reports the rate played, buffer and ring latency.
- **Project layer** (`owb-project`): `.osc`/`.owb` documents, `ProjectEngine` (cues in beats,
  cut/blend/morph transitions, beat-driven motion), `Session` (trigger map, quantise,
  hold/resume, `/owb/session/*` OSC verbs), `MidiClockFollower`, `ShowRuntime` (scenes,
  trigger table, quantised launches, JSONL control log) and the tap modulators (`TapModulator`).
- **Instrument** (`owb-instrument`): the live CLAP instrument — 41 host parameters from the
  registry (34 continuous + 7 stepped selectors; screen and verb ids excluded), MIDI note →
  scan-loop rate with velocity, gate, sustain/choke and glide, a 17-bank windowed-sinc loop
  voice, embedded-`.owb` state, CC-learn with host-automation takeover, free-run/follow-host
  transport and the host-free editor preview core (`PreviewSettings`, `ScopePreview`) —
  [`docs/instrument.md`](docs/instrument.md).
- **Show plugin + audio tap** (`owb-show-plug`, `owb-react`): a bitwise stereo pass-through
  CLAP effect that copies the DAW track into a lock-free SPSC ring, and the visual-thread tap
  that turns each ring frame (or a replayed WAV) into level, low/mid/high band energy,
  flux/onset and tempo/phase features for the show's audio trigger rows and tap modulators —
  [`docs/live.md`](docs/live.md).
- **Mixer** (`owb-mix-plug`): the shape × music mixer as a CLAP effect — one stereo input
  (the music) summed with the `.owb` shape timeline into the stereo output, per-channel
  gains as host parameters (`mix.shape_x/y`, `mix.music_l/r`), host transport as the
  timeline clock, post-mix tap for the preview — [`docs/mix.md`](docs/mix.md).

## Command line

Once built (or with the release `owb` in `PATH`):

```
cargo run --release -p owb-cli -- selftest --golden tests/golden/sim
cargo run --release -p owb-cli -- render --text HELLO --out /tmp/hello.png --wav /tmp/hello.wav
cargo run --release -p owb-cli -- sim /tmp/hello.wav --out /tmp/hello-sim.png
cargo run --release -p owb-cli -- run project.json --frames 4 --out /tmp/frames --wav /tmp/p.wav
cargo run --release -p owb-cli -- bench --frames 10
cargo run --release -p owb-cli -- play /tmp/hello.wav          # -> default ALSA/WASAPI device
cargo run --release -p owb-cli -- play --list-devices
cargo run --release -p owb-cli -- view /tmp/hello.wav           # live CRT preview, http://127.0.0.1:8099/
cargo run --release -p owb-cli -- convert star.svg --out star.png --wav star.wav   # any importer
cargo run --release -p owb-cli -- osc render demo.osc --out osc.png --wav osc.wav  # one oscillation
cargo run --release -p owb-cli -- project render demo.owb --out beat.png --wav show.wav --beat 10
cargo run --release -p owb-cli -- project play demo.owb --dry --frames 240        # timeline dry-run
cargo run --release -p owb-cli -- project play demo.owb --music bed.wav          # live shape + music bed
cargo run --release -p owb-cli -- project play demo.owb --clock midi --midi-port "loopMIDI Port 0"
cargo run --release -p owb-cli -- show demo.owb --dry --out show.png --control show.jsonl   # headless show
cargo run --release -p owb-cli -- scope demo.owb --port 8099                     # live show preview, http://127.0.0.1:8099/
```

`tests/data/showcase/showcase.owb` is a complete project to try; `demo.osc`, `demo.owb`,
`project.json` and `star.svg` in the examples above stand for your own files.

`render` also takes `--profile`, `--fs`, `--fps`, `--frames`, `--video out.mp4`, `--look`,
`--param id=value`.
`convert <file>` autodetects SVG / DXF / G-code / mesh / raster / CSV / parametric / text and
renders WAV/PNG in one step (`--wav`, `--out`, `--frames`, `--res`, `--look`, `--profile`,
`--fit`). A `.param` file holds one curve spec line — `lissajous a=2 b=3 phase=0 n=720`,
`harmonograph f1=1 … damping=0.002 n=2048`, `superformula m=5 n1=1 n2=7 n3=7 n=1024` — the same
encoding the `import-parametric` node carries.
`osc render <file.osc>` wraps one oscillation in a one-cue project and renders it (`--beat`,
`--beats`, `--bpm`, `--fs`, `--res`, `--look`, `--wav`, `--out`, `--video`), honouring the look
stored in the file.
`project render <file.owb>` renders a whole project timeline (cues in beats, cut/blend/morph
transitions, beat-driven motion) to `--wav`, a PNG at `--beat`, and/or `--video`; `project play`
runs it live on an internal or MIDI clock (`--clock midi --midi-port …`, `--dry` for a
device-free dry run, `--list-ports` for the MIDI ports). Formats and engine semantics:
[`docs/project.md`](docs/project.md).
`show <file.owb> --dry` renders the headless **show** through `ShowRuntime` (scenes, the
trigger table, quantised launches and a JSONL control log): `--clock internal|midi`, `--bpm`,
`--length` in bars, `--wav`, `--out`, `--control <file.jsonl>`, `--events <note script>`,
`--tap <wav>` (drives the audio tap in lockstep), `--fs`, `--res`, `--look`, `--param`.
`scope <file.owb>` is the standalone live show preview over HTTP MJPEG: the show engine runs on
the internal clock at `--fps` (30) and every frame is rasterised at `--res` (512) and served as
`/`, `/stream.mjpg` and `/frame.jpg` on `--bind` (127.0.0.1) `--port` (8099); `--seconds` bounds
the run, `--look` picks `scope` (photoreal RGB, default) or `oracle`.
`--param <registry-id>=<value>` is repeatable on `render`, `project render`, `osc render` and
`show` and clamps through the registry per its spec (`docs/live.md` §CLI `--param id=value`).
`run` takes a `Graph` JSON (`Graph::to_json`; see `owb-graph` tests for a project example),
`--frames`, `--out DIR`, `--wav`, `--profile`, `--look`.
`play` takes a stereo WAV (left = X, right = Y), `--fps`, `--device`, `--trim-db`, `--dc`,
`--loops`; it streams the frames through the output chain to a real output device.
`view` takes a WAV plus `--profile`, `--fps` (30), `--res` (512), `--port` (8099), `--bind`
(127.0.0.1): it renders the CRT look in real time and serves a browser page (`/`), an MJPEG
stream (`/stream.mjpg`) and a still (`/frame.jpg`).

## Live surfaces

The live program (`docs/live-design.md`) is built in three pieces:

| piece | what it is | reference |
|---|---|---|
| instrument | `owb-instrument` — CLAP id `com.owb.owb-instrument`: 41 registry host parameters, MIDI note → scan-loop rate/gate, 17-bank loop voice, embedded `.owb` loaded through the host state compiled to the loop on `initialize`, CC-learn | [`docs/instrument.md`](docs/instrument.md) |
| show plugin + tap | `owb-show-plug` — CLAP id `com.owb.owb-show`: stereo pass-through + lock-free tap ring; `owb-react` — the visual-thread tap (level, bands, flux/onset, tempo/phase) | [`docs/live.md`](docs/live.md) §tap, §Audio tap acceptance |
| mixer | `owb-mix-plug` — CLAP id `com.owb.owb-mix`: the `.owb` timeline summed with the stereo input (the music) into the stereo output, 4 gain params, post-mix tap; `owb project render --music` is the offline twin of the same rule | [`docs/mix.md`](docs/mix.md) |
| standalone preview | `owb scope <file.owb>` — HTTP MJPEG of the running show (D9 standalone preview); `owb show --dry` renders the same show headless | [`docs/instrument.md`](docs/instrument.md) §Standalone preview |

```sh
cargo build --release -p owb-instrument      # -> target/release/libowb_instrument.so
cargo build --release -p owb-show-plug       # -> target/release/libowb_show_plug.so
cargo build --release -p owb-mix-plug        # -> target/release/libowb_mix_plug.so
```

Copy each shared library to `~/.clap/<name>.clap` (Windows: rename the `.dll` to `.clap`) and
rescan in the host. The instrument has no audio input and one stereo output (left = X,
right = Y); an embedded `.owb` loaded through the host state is compiled to the loop on
`initialize` (and again after a host state load), so a loaded project plays, and with no
document it stays silent. The show plugin passes audio
through bit-identically. The mix plugin takes one stereo input (the music) and outputs the
sum of it and the shape timeline, with `mix.shape_x`, `mix.shape_y`, `mix.music_l`,
`mix.music_r` as host parameters; `OWB_MIX_OWB=<file.owb>` loads a show on activation (see
[`docs/mix.md`](docs/mix.md)). Real CLAP-host loading, MIDI hardware and audible output are
the hardware-only checklist in [`docs/instrument.md`](docs/instrument.md).

## Desktop GUI

```sh
cd app/src-tauri && cargo run --release
```

The Tauri v2 app is a zero-build static frontend (`app/web/`) over a Rust engine backend
(`app/src-tauri/`). Three surfaces ride one shell (40 px top bar, 26 px status bar, `?` keyboard
overlay, `D` developer drawer):

- **Rack** (instrument / author) — Scope (photoreal CRT / Oracle) + debug trace, the
  registry-driven SIGNAL / SCREEN rail (source, fit/transform/warp/scan/motion, look), five
  profiles, CRT tube controls (exposure, bloom, halation, persistence), deterministic transport,
  open/save project and export PNG, live telemetry. The graph is built per request from the
  registry values by `owb_project::rack::rack_graph` — source → (reflect) → fit → 12-param 3D
  transform stack → warp → camera → scan, with the motion presets evaluated at the frame's
  beat — so the `▸ 3D transform` disclosure (transform, warp, camera rows) and the motion rows
  are live; the Rack `Reset` button restores every parameter to its registry default, and the
  `⚙ Settings` dialog edits the audio output device, the preview raster (256/512/1024) and the
  playback fps (1–30), persisted in `settings.json` under the app config directory. Live
  preview is composited at 256² from full-raster simulator state over a raw-RGB binary IPC
  path; paused frames composite at full raster without replaying frames. Rows whose consumer
  is not wired yet (the morph rows: `morph.mode`, target, sweep; the Show scene signal rows)
  still render disabled with a `not wired yet` note.
- **Show** (the `.owb` workbench / timeline) — open a `.owb` project: cue list (name, start
  beat, length, transition), beat scrub and preview at the chosen bpm, SCENE panel (preview-only
  per-cue Look overrides, editable trigger table), live configuration (clock, MIDI port, OSC
  port, quantise, device — the device defaults to the saved settings output device) and
  **Go live** on the cpal sink, a MIDI clock or dry mode; the
  trigger map and bpm/loop save back to the `.owb`.
- **Stage** (performance) — full-bleed canvas + HUD (`F` from Rack or Show, `Esc` exits), drawn
  through the `createCanvasSurface` output seam (window output today).

Architecture, unit tests, measured timings and verified behaviour: [`docs/gui.md`](docs/gui.md).
The standalone `owb scope` preview of a show (no GUI) is
[`docs/instrument.md`](docs/instrument.md) §Standalone preview.
On Windows (MSVC, Build Tools, WebView2, WASAPI/WinMM): [`docs/windows.md`](docs/windows.md).
Offline use: the GUI does not need network access.

### The photoreal CRT look

`--look scope` (the default for `render` / `sim` / `run`) draws the tube instead of the debug
raster: P31 green phosphor (measured chromaticity 0.287, 0.521 → sRGB 61,255,111), a soft
shoulder tone map, bloom + wide halation, hot-pixel desaturation, an internal 10 × 8 division
graticule with 0.2-div centre ticks, vignette, rounded corners, barrel-curved faceplate and a
faint glass veil. The beam model underneath is unchanged and physical — energy per sample along
the segment (brightness ∝ 1/speed), `z` blanking gating, P31 fast decay (0.15 ms) plus a 4 % /
50 ms tail. `--look oracle` gives the grayscale defect-model raster the self-tests compare.
Sources, formulas and calibrated defaults: [`docs/crt-display.md`](docs/crt-display.md).

## Layout

| crate | role |
|---|---|
| `owb-core` | `Geo`/`Stroke`, `Frame`, `FrameSpec` |
| `owb-params` | parameter registry: the one table (58 entries: 43 `signal`, 9 `screen`, 6 `verb`), validation, layered precedence resolver, CC-learn |
| `owb-sim` | virtual scope: profiles, analog chain, beam/phosphor, selftests, PNG, photoreal CRT look |
| `owb-scan` | `Geo → Frame`: order, allocate, scan, filter, seam, probe |
| `owb-import` | text, SVG, DXF, mesh, G-code, raster, parametric, CSV, cache |
| `owb-geom` | resample, transform (3D), project (camera), warp, morph (2D/3D), fit, select, hatch |
| `owb-dsp` | biquad, DC block, gain, sum, limit, rotate, delay |
| `owb-graph` | DAG model, compile, eval, registry, scenes |
| `owb-control` | time, events, queue, MIDI (+ 24-ppqn clock follower), OSC, SMF, modulators |
| `owb-audio` | ring, output chain, crossfade, AudioSink, cpal device sink (ALSA / WASAPI) |
| `owb-cli` | `owb` binary: selftest, render, sim, run, bench, view, play, convert, osc render, project render/play, show, scope |
| `owb-instrument` | live CLAP instrument shell: 41 registry host parameters, MIDI → rate/gate, 17-bank loop voice, state, CC-learn, editor preview core (`docs/instrument.md`) |
| `owb-show-plug` | live CLAP show effect: bitwise stereo pass-through + lock-free audio tap ring |
| `owb-mix-plug` | live CLAP mixer effect: the `.owb` timeline summed with the stereo music input, 4 gain params, post-mix tap (`docs/mix.md`) |
| `owb-react` | visual-thread audio tap: level, low/mid/high bands, flux/onset, tempo/phase; WAV replay |
| `owb-plug` | the original CLAP instrument prototype: the renderer as a host-synced stereo XY instrument (nih-plug, git rev); `owb-instrument` is the live instrument |
| `owb-project` | `.osc`/`.owb` documents, `ProjectEngine` (cut/blend/morph, beat-driven), `Session` (triggers, quantise, hold/resume, `/owb/session/*`), `ShowRuntime` (scenes, triggers, quantised launches), tap modulators |
| `app/` | Tauri v2 desktop workbench: static web UI + Rust engine worker (`src-tauri/`) |

`tests/data/numbers.json` is the calibration oracle; `tests/golden/sim/` holds the simulator
goldens; `tests/data/showcase/` is a 9-cue / 68-beat showcase project hitting every built-in
module, importer, profile, motion and transition. Also in the tree: `examples/` (a full live
showcase project), `perf/` (benchmarks and measured baselines), `scripts/` (build and test
helpers), `assets/` (test fixtures).

## Docs

The docs map — every file in `docs/`:

- [docs/instrument.md](docs/instrument.md) — `owb-instrument` reference: crate layout, the 41 host parameters, MIDI mapping, voice engine, state, CC-learn, transport, real-time rules, `owb scope`, CI coverage and the **instrument acceptance** table + hardware-only checklist.
- [docs/mix.md](docs/mix.md) — `owb-mix-plug` reference: the shape × music mixer as a CLAP effect, offline parity rule, signal flow, install/load in a DAW, headroom, tests.
- [docs/live.md](docs/live.md) — live surfaces reference: Stage output path (D7), 3D geometry / morph / motion and `--param`, the audio tap, the **audio tap acceptance** and **show plugin acceptance** tables, and the real-time loopback acceptance.
- [docs/gui.md](docs/gui.md) — desktop GUI: three surfaces (Rack / Show / Stage), backend contract, optimisations, verification and the **GUI acceptance** table.
- [docs/laptop-test.md](docs/laptop-test.md) — manual test procedure and run sheet for the app and CLI on a Linux or Windows laptop.
- [docs/live-design.md](docs/live-design.md) — design spec for the live **instrument** and **show**: one core, three surfaces, signal/screen split, 3D geometry, motion, oscillation morph; decisions D1–D22 closed.
- [docs/ui-redesign.md](docs/ui-redesign.md) — interface redesign: Rack / Show / Stage wireframes, control inventory → disposition, keyboard map, UI decisions U1–U14 closed.
- [docs/project.md](docs/project.md) — oscillation/project vocabulary, `.osc`/`.owb` formats, project engine + workbench contract.
- [docs/architecture.md](docs/architecture.md) — the full design.
- [docs/calibration.md](docs/calibration.md) — calibration protocol and self-test mapping.
- [docs/crt-display.md](docs/crt-display.md) — the photoreal CRT look: sources, formulas, defaults.
- [docs/link.md](docs/link.md) — the optional Ableton Link backend (`--features link`): `ablink`, API, measurements.
- [docs/release.md](docs/release.md) — how releases are built and published.
- [docs/windows.md](docs/windows.md) — Windows build: MSVC toolchain, WebView2, WASAPI audio, WinMM MIDI, troubleshooting.
- [docs/images/](docs/images/) — README images, UI screenshots and design mockups.
- [CHANGELOG.md](CHANGELOG.md) · [ROADMAP.md](ROADMAP.md) · [CONTRIBUTING.md](CONTRIBUTING.md)

## Known limits (beta)

- **Live instrument** — `owb-instrument` has no in-plugin editor window yet (D9): the host-free
  editor preview core (`PreviewSettings`, `ScopePreview`) is in the crate, its settings ride in
  `StateOptions.preview`, and the standalone `owb scope` (HTTP MJPEG) is the preview surface
  today. CC-learn writes live in the plugin-side override layer (the pinned nih-plug exposes no
  public parameter setter), so the host UI does not follow a CC-written value; one `Voice` is
  one mono legato voice (no polyphony yet); the embedded-document loop build is covered
  host-free and through a real `Plugin::initialize` call, with a live CLAP-host re-run
  pending. Real CLAP-host load, MIDI hardware and audible output are the
  hardware-only checklist in [`docs/instrument.md`](docs/instrument.md).
- **Live show** — Stage output is the window surface only: NDI/Spout and recording are
  documented later work ([`docs/live.md`](docs/live.md) §Stage output path). The audio tap has
  no live visual-thread loop yet (`ShowHost` has no audio door): the tested paths are the
  replay (`owb show --dry --tap`) and the plugin's ring → `TapConsumer` consumer; band-scoped
  onset rows do not fire from the full-band tap; a real audio device feeding the tap is a
  hardware run. A real CLAP host and a browser for `owb scope` are in the hardware-only
  checklist of [`docs/instrument.md`](docs/instrument.md).
- GUI live playback (audio device, MIDI clock, OSC verbs) is wired behind **Go live** in the
  project workbench; WASAPI output and the OSC verbs were verified on Windows (2026-12-26,
  `docs/windows.md` §11). The DAW MIDI-clock path awaits a host with a MIDI port.
- **GUI Rack** — one oscillation: there is no `morph` node in the Rack graph (morph is a Show
  cue transition, so the Rack has no morph controls). The Show scene form shows the
  screen-class Look rows only (cue-local signal overrides await an engine command), and cue
  add / reorder / delete await `project_save` commands. `Export PNG` writes the preview frame;
  the **Render…** dialog writes a full-definition WAV, and with **Render + video** an MP4 of
  the same frames — that needs an `ffmpeg` on `PATH` (the dialog says so and offers audio
  only when it is missing), the same requirement as `owb project render --video`. The
  embedded plugin editor windows (Stage in the show plugin, the instrument scope preview)
  are deferred.
- No installers yet (plain binaries; see [ROADMAP.md](ROADMAP.md)); Windows binaries are unsigned.
- Ableton Link is an optional `owb-control` feature (`--features link`: `LinkPeer` over the
  pure-Rust `ablink` backend, MIT) — the CLI and GUI transports do not switch to a Link session
  yet. Real-scope calibration needs a physical oscilloscope.
- No macOS artifacts.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option. Unless you explicitly state otherwise, any
contribution intentionally submitted for inclusion in this work shall be dual-licensed as above,
without any additional terms or conditions.
