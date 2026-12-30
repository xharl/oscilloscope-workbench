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
headless (`owb` CLI) and in a Tauri v2 desktop workbench (`owb-gui`); external control is
protocol-level (MIDI CC, OSC, MIDI clock, audio in and out).

*The mark is the project itself: an extruded `owb` wordmark, hidden-line wireframed and drawn
by the scanner on the virtual scope in phosphor green.*

![owb render --text OWB on the virtual scope (ideal-dc, 1024×1024)](docs/images/owb-scope.png)

![3D owb turntable on the virtual scope](docs/images/owb-rotate.gif)

![Oscilloscope Workbench desktop GUI — Rack](docs/images/owb-gui.png)

*The simulator is the display: `owb render --text OWB` on the virtual scope (`ideal-dc`); the
extruded `owb` 3D model as a 60-frame turntable (STL → hidden-line wireframe → the same scan and
CRT look); and the Tauri v2 desktop GUI on its TEK-2400 Rack plate (the Sequencer and Stage
surfaces are shown in [Desktop GUI](#desktop-gui)).*

**Status: v0.3.0-beta.1.** The headless core, audio output, the desktop GUI and the project
layer work. CI on `main` is green: the workspace suites pass (1,548 tests in the `test` job),
the GUI crate's own 148 tests run on the Linux and Windows runners, `owb selftest` passes 9/9
against `tests/data/numbers.json` and the CRT replica check reports 1 LSB at 512² / 2 LSB at
1024². The live surfaces are the **Rack** and **SEQ** surfaces, **Stage**, the headless show
(`owb show --dry`), the standalone `owb scope` preview and the `owb-react` audio tap; the CLAP
instrument, show and mixer plugins are retired (DAW control is protocol-level). Working on
`main` since the beta: the live run is a `ShowRuntime` (jack-bay scene firing, an explicit take
recorder writing the `automation` control track), the audio tap is fed from the live music
input and its modulators drive the picture, custom motion tracks are editable (Motion Tracks
sheet, `MotionSpec`), the SEQ cue tiles are rendered thumbnails, and Rack play is paced on the
ring fill with a reported `latencyMs`. See [docs/live.md](docs/live.md) for the show and the
tap; roadmap in [ROADMAP.md](ROADMAP.md).

## Install

Prebuilt installers for the current beta — Windows setup `.exe`, Linux `.deb` and `.AppImage`,
plus the portable archives that carry the `owb` CLI — are on the
[Releases page](https://github.com/xharl/oscilloscope-workbench/releases). Packages, runtime
requirements and the build-from-source gate: [docs/installation.md](docs/installation.md).
First frame, your own artwork, a timeline and the desktop app: [docs/getting-started.md](docs/getting-started.md).
Every subcommand, its flags and worked examples: [docs/cli.md](docs/cli.md).

## What it does

```
file → Geo (strokes) → scanner → Frame (N samples/frame) → DSP → WAV / audio device → scope
                              │                                │
                              └─ owb-graph: typed DAG of modules ┘
```

- **Import** (`owb-import`): Hershey single-stroke text, SVG (`usvg`), DXF (layers → groups),
  STL/OBJ/GLB (feature-edge wireframe), G-code (modal parser, arcs, feed → time weight),
  raster (threshold + marching squares), parametric curves (Lissajous, harmonograph,
  superformula — the `import-parametric` node and `owb convert .param`), CSV waypoints;
  content-keyed `.owbgeo` cache.
- **Geometry** (`owb-geom`): arc-length resample, RDP, Chaikin, affine transforms, camera
  projection, warps (bend/twist/taper/spherize/polar/noise), morph correspondence plans, fit,
  group select, hatch fill.
- **Scanner** (`owb-scan`): stroke ordering (cyclic NN + 2-opt + Or-opt + 3-opt + ILS, stroke
  reversal, issue #38), distance-sized transition gaps, budget allocation (largest remainder),
  arc-length resampling, transitions (hard jump / Z blank), slew limit / prefilter, seam probe,
  frame metrics.
- **Simulator** (`owb-sim`): the virtual scope — analog chain (quantization, ZOH/sinc, AC
  coupling, skew, gain, amp bandwidth, noise — state carries across frames), beam/phosphor energy
  model, PNG render, 9-case self-calibration suite, five profiles (`ideal-dc`,
  `ac-soundcard-15.9hz`, `tek-2205-like`, `vectrex-like`, `dso-xy-like`), photoreal CRT look.
- **DSP** (`owb-dsp`) and **graph** (`owb-graph`): RBJ biquads, DC blocker, gain, sum, limiter,
  audio-rate rotate, frame delay; the `Value`/`Module`/`Registry` DAG model with `Graph::compile`
  (topo sort, cycle/type checks), `Plan::eval_frame` memoisation, scenes and JSON.
- **Control** (`owb-control`): tempo map + internal clock, SPSC event queue, MIDI parser +
  ControlMap (24-ppqn clock follower), OSC codec, SMF import/export, modulators (keyframes, LFO,
  envelope).
- **Audio** (`owb-audio`): frame ring, output chain, crossfade, `AudioSink` + the real
  `CpalSink` (ALSA / WASAPI: wait-free SPSC ring, automatic sample format, underrun counters,
  device listing). Rate negotiation retargets the frame stream to the device's rate before it is
  built (#39), or falls back with a producer-side `StereoResampler`.
- **Project layer** (`owb-project`): `.osc`/`.owb` documents, `ProjectEngine` (cues in beats,
  cut/blend/morph transitions, beat-driven motion and `MotionSpec` tracks, the `automation`
  control track), `Session` (trigger map, quantise, hold/resume, tap modulators),
  `MidiClockFollower`, `ShowRuntime` (scenes, trigger table, quantised launches, JSONL control
  log).
- **Audio tap** (`owb-react`): the live music input (pre-mix: the `--music` bed, the GUI live
  bed, the Rack's channel B, a WAV through `owb show --tap`) → level, low/mid/high band energy,
  per-band flux/onset, tempo/phase — for the audio trigger rows and the document's
  `tap_modulators`. `TapPump` couples `Tap` + `AudioBridge` + `Session` on the live clock
  ([`docs/live.md`](docs/live.md)).
- **Mixer** (`owb-dsp` + `owb-project` + the Rack): the shape × music mixer — the shape timeline
  summed with a stereo music bed or a live input capture, per-channel gains in dB, a selectable
  crossfade law, a 5 ms live gain ramp, mute everywhere ([`docs/mix.md`](docs/mix.md)).
- **Parameter registry** (`owb-params`): the one table (62 entries: 47 `signal`, 9 `screen`,
  6 `verb`), validation, layered precedence resolver, CC-learn map — the Rack, the CLI and the
  live session all read it.

## Live surfaces

| piece | what it is | reference |
|---|---|---|
| Rack | the live instrument in the app: the registry, MIDI CC learn, the 3D / motion / morph stack, the mixer (WAV bed or live capture) and the audible play thread (`rack_play_*`) | [`docs/gui.md`](docs/gui.md) |
| show | `owb show --dry` runs `ShowRuntime` headless (scenes, triggers, quantised launches, JSONL log); the app's **SEQ** runs the `.owb` timeline with **Go live** (cpal sink, MIDI clock or dry), the jack bay and the take recorder, and **Stage** output | [`docs/live.md`](docs/live.md) |
| audio tap | `owb-react` — WAV replay and streaming features; the live runs (`owb project play --music`, the GUI live bed, the Rack's channel B) and `owb show --dry --tap <wav>` drive the audio trigger rows (full-band and band-scoped onsets) and the document's tap modulators | [`docs/live.md`](docs/live.md) §tap |
| standalone preview | `owb scope <file.owb>` — HTTP MJPEG of the running show on the internal clock | [`docs/live.md`](docs/live.md) §Standalone preview |
| mixer | `owb project play --music` / the GUI live run sum the shape timeline with a stereo bed; the Rack's G MIXER applies the same `mix_into` to channel A × channel B | [`docs/mix.md`](docs/mix.md) |

Two sample documents ship with the repo: `tests/data/showcase/showcase.owb` (9 cues, 68 beats)
and the flagship `examples/owb-showcase/owb-showcase.owb` (17 cues, 292 beats — every
importer, profile and motion preset; see its [README](examples/owb-showcase/README.md)).

The CLAP plugins (`owb-instrument`, `owb-show-plug`, `owb-mix-plug`, `owb-plug`) were retired and
their crates removed (#18). DAW control is protocol-level: MIDI CC bindings, OSC
(`/owb/session/*`, `/owb/param/*`), MIDI clock and audio in/out.

## Desktop GUI

The Tauri v2 app runs from the installers ([docs/installation.md](docs/installation.md)) or from
a source checkout (`cd app/src-tauri && cargo run --release`). It is a zero-build static
frontend (`app/web/`) over a Rust engine backend (`app/src-tauri/`, 57 commands). Three
surfaces share the M1 TEK-2400 plate: **Rack** (the
instrument — panels A SOURCE, B SHAPE, C MOTION with the Motion Tracks sheet, D SCAN, E SCREEN ·
LOOK, F OUTPUT, G MIXER around the CRT), **Sequencer (SEQ)** (the `.owb` deck: cue field, scene
signal and look, triggers / jack bay, take recorder, Go live, live config, sequence deck with
rendered cue thumbnails) and **Stage** (the full-bleed tube with its HUD). The Render and
Settings sheets, the `?` key map and the `D` developer drawer ride over the plate. There is no
top bar: the nameplate carries the `RACK │ SEQ` rocker and the `OPEN` / `SAVE` / `RENDER` /
`STAGE` / `RESET` / `DEV` keys, and each surface has its own 26 px status strip.

![Rack surface — the instrument plate](docs/images/owb-gui-rack.png)

*Rack — the instrument plate: nameplate, panels A–G, CRT, transport and flow strip (harness
capture at 1440×880, the mock bridge feeding a real engine frame).*

![Sequencer surface — the SEQ deck](docs/images/owb-gui-sequencer.png)

*Sequencer (SEQ) — the `.owb` deck: cue field, scene signal + look, triggers / jack bay, Go live,
live config, sequence deck with cue thumbnails.*

![Stage surface — the tube](docs/images/owb-gui-stage.png)

*Stage — the full-bleed tube and HUD over the current surface.*

Keys: `Space` play / audible play, `E` Export PNG, `R` Render sheet, `S` Settings, `D` drawer,
`?` key map, `L` loop, `M` mute, `G` Go live, `F` Stage / fullscreen, `H` Stage HUD, `1`/`2`
switch surfaces, `3`–`9` jump to a cue. Architecture, the command contract, verified behaviour,
measured timings and known limits: [`docs/gui.md`](docs/gui.md).

### The photoreal CRT look

`--look scope` (the default) draws the tube instead of the debug raster: P31 green phosphor
(measured chromaticity 0.287, 0.521 → sRGB 61,255,111), a soft shoulder tone map, bloom +
halation, hot-pixel desaturation, a 10 × 8 graticule with 0.2-div centre ticks, vignette,
rounded corners, barrel-curved faceplate and a faint glass veil. The beam model underneath is
physical — energy per sample along the segment (brightness ∝ 1/speed), `z` blanking gating, P31
fast decay (0.15 ms) plus a 4 % / 50 ms tail. `--look oracle` is the grayscale defect-model raster
the self-tests compare. Sources, formulas and defaults: [`docs/crt-display.md`](docs/crt-display.md).

## Repo layout

`crates/` holds the workspace crates (`owb-core`, `owb-params`, `owb-sim`, `owb-scan`,
`owb-import`, `owb-geom`, `owb-dsp`, `owb-graph`, `owb-control`, `owb-audio`, `owb-react`,
`owb-project`, `owb-cli`); `app/` is the Tauri v2 desktop workbench (static web UI +
`src-tauri/`); `tests/` holds the calibration oracle (`tests/data/numbers.json`), the simulator
goldens and the showcase project; `perf/` the benchmarks and measured baselines; `scripts/` build
and test helpers; `examples/` the showcase demo and the legacy-document fixture.

## Docs

- [docs/cli.md](docs/cli.md) — the `owb` command line: every subcommand, its options and worked examples.
- [docs/getting-started.md](docs/getting-started.md) — install check, first frame, `owb convert` on your own files, a `.owb` timeline, the live preview and the desktop app.
- [docs/installation.md](docs/installation.md) — prebuilt packages and what each installs, checksums, runtime requirements, build from source, the CI gate.
- [docs/gui.md](docs/gui.md) — desktop GUI: Rack / Sequencer (SEQ) / Stage, the mixer and MIDI CC learn, the sheets, edit classes and fast seek, the keyboard map, the full Tauri command contract, measured perf numbers, known limits.
- [docs/live.md](docs/live.md) — live surfaces: the audio tap and its acceptance table, 3D geometry / morph / motion, `--param`, the `owb scope` standalone preview.
- [docs/project.md](docs/project.md) — `.osc` / `.owb` document formats, the project engine, scenes and triggers, the runtimes, the `owb show` CLI, OSC paths.
- [docs/live-design.md](docs/live-design.md) — design spec for the live show and the retired instrument (decisions D1–D22).
- [docs/ui-redesign.md](docs/ui-redesign.md) — interface redesign: wireframes, control inventory, keyboard map, UI decisions U1–U14.
- [docs/mix.md](docs/mix.md) — the shape × music mixer: the `mix_into` arithmetic, offline/CLI/GUI parity, the oscillation `mix` block.
- [docs/rack-mixer.md](docs/rack-mixer.md) — Rack mixer design spec: channel A × channel B, gains, crossfade law, audible play, stream capture.
- [docs/architecture.md](docs/architecture.md) — the full design.
- [docs/crt-display.md](docs/crt-display.md) — the photoreal CRT look: sources, formulas, defaults.
- [docs/calibration.md](docs/calibration.md) — calibration protocol and self-test mapping.
- [docs/windows.md](docs/windows.md) — Windows build: MSVC toolchain, WebView2, WASAPI audio, WinMM MIDI, troubleshooting.
- [docs/laptop-test.md](docs/laptop-test.md) — manual run sheet and hardware checklist (audio, MIDI, ffmpeg export, fullscreen, scaling).
- [docs/link.md](docs/link.md) — the optional Ableton Link backend (`--features link`).
- [docs/release.md](docs/release.md) — how releases are built and published.
- [docs/images/](docs/images/) — README images and the current GUI captures (`owb-gui-rack.png`, `owb-gui-sequencer.png`, `owb-gui-stage.png`, `owb-gui-render.png`, `owb-gui-settings.png`, `owb-gui-drawer.png`).
- [CHANGELOG.md](CHANGELOG.md) · [ROADMAP.md](ROADMAP.md) · [CONTRIBUTING.md](CONTRIBUTING.md)

## Known limits (beta)

- **CLAP plugins removed** — the instrument, show and mixer plugins were retired and their crates
  removed (#18). There is no MIDI-note play in the app; DAW control is protocol-level (MIDI CC,
  OSC `/owb/session/*` and `/owb/param/*`, MIDI clock, audio in/out).
- **Stage output** is the window surface by default; the optional NDI route (issue #28) needs a
  build with `--features ndi` (Rust 1.88, NDI 6 runtime installed) and only runs while the Stage
  view is up. Spout and recording are later work ([`docs/live.md`](docs/live.md) §Stage output
  path).
- **Audio tap** — the live runs feed it from the pre-mix music input: the CLI/GUI `--music` bed
  and the Rack's channel B (WAV bed or capture read). Full-band and band-scoped onset rows fire
  from their own band flux; tap modulators are authored in the `.osc` / `.owb` (no GUI editor) and
  latch once per video frame. A real audio device feeding the tap is a hardware run.
- **Take recorder** — writes `param`-row moves into the document's `automation` track; scene
  switches and cue jumps are not recorded, and the offline render replays the moves but not the
  scene switches of the pass.
- **GUI live playback** (audio device, MIDI clock, OSC verbs) is wired behind **Go live** in SEQ
  and **Play/Space** in the Rack; WASAPI output and the OSC verbs were verified on Windows
  (`docs/windows.md` §11). A real MIDI controller driving a bound knob, Linux/ALSA audible
  playback and real-device underruns/mute are on the laptop-test hardware checklist. The DAW
  MIDI-clock path awaits a host with a MIDI port.
- **Rack** — one oscillation: no `morph` node in the Rack graph (morph is a SEQ cue transition).
  Channel B is a stereo WAV bed or a live capture device (`STREAM` appears only when the host
  reports one; monitor-grade, not sample-locked); a loaded `.osc`/custom graph is preview-only
  (audible Play and the Rack render refuse it). MIDI CC binds signal-class ids only, and CC 20–23
  are reserved for the mixer.
- **Render** — MP4 needs `ffmpeg` on `PATH` (the sheet says so and offers audio only when it is
  missing); the real ffmpeg WAV+MP4 at 512²–4096² / 30–120 fps is a laptop checklist item.
- **Installers** exist (NSIS setup `.exe`, `.deb`, `.AppImage`; no MSI, no macOS artifacts) but
  no binary is code-signed — Windows SmartScreen needs *More info → Run anyway*
  ([ROADMAP.md](ROADMAP.md)).
- **Ableton Link** is an optional `owb-control` feature (`--features link`: `LinkPeer` over the
  pure-Rust `ablink` backend, MIT); the CLI and GUI transports do not switch to a Link session
  yet. Real-scope calibration needs a physical oscilloscope.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option. Unless you explicitly state otherwise, any
contribution intentionally submitted for inclusion in this work shall be dual-licensed as above,
without any additional terms or conditions.
