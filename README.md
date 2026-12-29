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

![Oscilloscope Workbench desktop GUI — Rack](docs/images/owb-gui.png)

*The simulator is the display: `owb render --text OWB` on the virtual scope (`ideal-dc`); the
extruded `owb` 3D model as a 60-frame turntable (STL → hidden-line wireframe → the same scan and
CRT look); and the Tauri v2 desktop GUI in `app/` on its M1 TEK-2400 Rack plate (the Sequencer
and Stage surfaces are shown in [Desktop GUI](#desktop-gui)).*

**Status: v0.3.0-beta.1** — headless core, audio output, the desktop GUI and the project layer
are working. `cargo test --workspace` is green (1,482 tests at the last gate), the GUI crate's
own suite (126 tests) runs on the Linux and Windows CI runners, `owb selftest` passes 9/9 against
`tests/data/numbers.json`, and the CRT accuracy gate holds at 1 LSB @ 512² / 2 LSB @ 1024². The
live surfaces are implemented too: the **instrument** (`owb-instrument`, the 41 registry host
parameters), the **show** (`owb-show-plug` + `owb-react`, triggers and an audio tap) and the
standalone `owb scope` preview. CI runs the whole gate on Linux and on Windows (`test`,
`windows` and `app-linux` jobs: workspace tests, selftest, smokes and the GUI crate's tests; the
Windows GUI exe builds on manual dispatch and both exes on tags in `release.yml`). The desktop
GUI is built on the TEK-2400 plate: **Rack** (panels A–G, the Rack mixer and audible play,
MIDI CC learn), **Sequencer (SEQ)** (the `.owb` deck, cue editing, scene overrides, triggers,
live config, Go live), **Stage** (the full-bleed tube), plus the restyled Render, Settings,
`?` key-map and `D` drawer sheets. See [docs/instrument.md](docs/instrument.md) and
[docs/live.md](docs/live.md) for the live surfaces; design in [docs/live-design.md](docs/live-design.md),
roadmap in [ROADMAP.md](ROADMAP.md).

## Download (beta)

Installers for the current beta are on the
[Releases page](https://github.com/xharl/oscilloscope-workbench/releases) (prerelease). Pick the
file for your machine:

| platform | file | how to install |
|---|---|---|
| Windows x86_64 | `owb-0.3.0-beta.1-windows-x86_64-setup.exe` | Double-click it and follow the wizard. Installs for the current user (no administrator prompt), adds a Start Menu shortcut, and uninstalls from *Settings → Apps*. |
| Linux x86_64, Debian/Ubuntu | `owb-0.3.0-beta.1-linux-x86_64.deb` | `sudo apt install ./owb-0.3.0-beta.1-linux-x86_64.deb` (apt pulls the WebKitGTK runtime), or double-click it in your app store. |
| Linux x86_64, other distros | `owb-0.3.0-beta.1-linux-x86_64.AppImage` | `chmod +x owb-0.3.0-beta.1-linux-x86_64.AppImage && ./owb-0.3.0-beta.1-linux-x86_64.AppImage` (needs FUSE 2: `libfuse2` / `fuse2`). |

The installers install the desktop app (`owb-gui`). The `owb` command-line tool ships in the
portable archives, `owb-0.3.0-beta.1-linux-x86_64.tar.gz` and
`owb-0.3.0-beta.1-windows-x86_64.zip` (CLI + GUI + licenses, nothing to install: extract and
run) — take those if you want the CLI or a self-contained folder. Every file has a `.sha256`
checksum published beside it.

The Windows installer is **not code-signed**, so SmartScreen shows *Windows protected your PC* on
first launch: click *More info → Run anyway* — the `.sha256` beside the file proves it is the
exact archive published here. The Windows build needs the WebView2 runtime; the installer
fetches it only if the machine lacks it. The Linux `.deb` declares WebKitGTK 4.1 and GTK 3 as
package dependencies; the AppImage bundles them.

```sh
# Linux portable archive
tar -xzf owb-0.3.0-beta.1-linux-x86_64.tar.gz && cd owb-0.3.0-beta.1-linux-x86_64
sha256sum -c ../owb-0.3.0-beta.1-linux-x86_64.tar.gz.sha256   # if you kept the file next to it
./owb selftest
./owb render --text HELLO --out /tmp/hello.png --wav /tmp/hello.wav
./owb-gui
```

```powershell
# Windows portable archive (after extracting the zip)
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

`tests/data/showcase/showcase.owb` is a complete project to try, and
`examples/owb-showcase/owb-showcase.owb` is the flagship 17-cue demo (292 beats,
all five profiles, every importer and motion preset — see its
[README](examples/owb-showcase/README.md)); `demo.osc`, `demo.owb`,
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
(`app/src-tauri/`). Three surfaces share the M1 TEK-2400 plate design (`plate.css` /
`plate.js`, `rack.css`, `show.css`, `stage.css`, `dialogs.css`): there is no top bar or bottom
status bar — the nameplate carries the surface rocker, `RACK │ SEQ`, and the `OPEN`, `SAVE`,
`RENDER`, `STAGE`, `DEV` (plus `RESET` on the Rack) keys, and each surface has its own 26 px
status strip. `S` opens Settings, `?` the key map, `D` the developer drawer.

![Rack surface — the instrument plate](docs/images/owb-gui-rack.png)

*Rack — the instrument plate: nameplate, panels A SOURCE, B SHAPE (with the `3D TRANSFORM`
disclosure), C MOTION, D SCAN, E SCREEN · LOOK, F OUTPUT and G MIXER around the CRT, transport
and flow strip. Harness capture at 1440×880 with the mock bridge (synthetic frame).*

- **Rack** (instrument / author) — every control is built from the registry (`param_registry`,
  `get_params`, `set_param`): source `TEXT │ FILE` with the glyph edited in the control LCD,
  fit / transform / 3D transform + warp + camera disclosure, motion presets, scan order /
  budget / samples, the four screen-class Look rows, and **G MIXER** (`mix.gain_a`, `mix.gain_b`,
  `mix.xfade`, `mix.law`; the document `mix` block in `.osc`/`.owb`; `M`/`MUTE`). Knobs drag (vertical or horizontal),
  take arrow keys/PageUp/PageDown/Home/End and open exact entry through the LCD (`Enter`,
  double-click or a click on the value slot); **Reset**
  (`reset_params`) restores every registry default and **Look defaults** resets the four look
  ids. Right-click a signal-class knob to arm **MIDI CC learn** (`midi_learn`); a bound knob
  shows its `CC n` mark and follows the preview header echo without an extra write, and the
  `D` drawer lists `CC BINDINGS`. Signal drags take the fast-seek replay class while look edits
  wait for the exact frame (`MOD · SEEK` chip while a fast-seek frame is on screen). `Space`
  runs the preview and starts the audible play thread (`rack_play_*`; audio line, `M` mute with
  a 5 ms ramp); `E` exports the current frame as PNG; `R` opens the restyled Render sheet;
  `S` opens Settings; `D` opens the developer drawer; `?` shows the key map. The graph is built
  per request by `owb_project::rack::rack_graph` — source → (reflect) → fit → 3D transform →
  warp → camera → scan with motion evaluated at the frame's beat.
- **Sequencer (SEQ)** (the `.owb` workbench / timeline) — `OPEN` an `.owb` (or switch the rocker
  to `SEQ`): the SEQ deck shows up to nine cue modules on a proportional rail with ruler,
  scrubber, carriage, beat/BPM/loop/quantise transport and a 26 px status strip. The cue field
  edits the selected cue's kind (cut/blend/morph), ease, beats and length, adds, deletes and
  reorders cues through one coalesced `project_save` batch per frame, and `+ OSC` / `IMPORT .osc`
  add a new oscillation to the project with a cue that plays it; the scene panels edit
  the cue's signal (`FIT`, `WARP`, `MOTION`, `PERIOD`) and Look rows (preview-only); the
  Triggers panel shows the jack bay and opens the trigger-map sheet (On / Value / Action /
  Target, read-only pass-through rows kept verbatim, `project_save`). **Live Config** carries
  dry, clock, MIDI port, OSC port, quantise and output device, and **Go Live** / `Stop` runs
  `live_start`/`live_stop` against the cpal sink, a MIDI clock or dry mode; `G` starts live,
  `Space` plays the SEQ preview, `F` enters Stage, `L` loops, `1`/`2` switch surfaces.
- **Stage** (performance) — full-bleed 590×602 bezel and 512×512 phosphor glass on the plate
  ground with the worker canvas (`stage` target), a bottom HUD chip row (live dot, scene →
  transition, beat, bar, quantise, fps; `MUTED` marker when the mix is muted) that fades after
  5 s (`H` toggles) and the `HUD · FULLSCREEN · ESC` hints. `F` toggles fullscreen through
  `set_fullscreen` (fallback `requestFullscreen`), `Esc` returns to the previous surface;
  failed renders keep the last frame and show the red error badge.

![Sequencer surface — the SEQ deck](docs/images/owb-gui-sequencer.png)

*Sequencer (SEQ) — the `.owb` deck: cue field, scene signal + Look, triggers/jack bay, Go live,
live config, sequence deck with cue modules, and the SEQ status strip. Harness capture at
1440×880 with the mock bridge (a three-cue mock document).*

![Stage surface — the tube](docs/images/owb-gui-stage.png)

*Stage — the full-bleed tube and HUD over the current surface (entered from SEQ or Rack). Harness
capture at 1440×880 with the mock bridge.*

The **Render** and **Settings** sheets and the `?` key map and `D` developer drawer are rebuilt
in the same plate style with every field and section of the earlier dialogs (see
[docs/gui.md](docs/gui.md) for the six screenshots and the command contract): Render keeps the
SEQ timeline / Rack loop source, audio + video (WAV + MP4) / audio-only output, 512²–4096²
raster, 30/60/120 fps, repeats, destination picker, progress and outputs (with an audio-only
fallback when `ffmpeg` is missing); Settings keeps audio output, **MIDI IN**, playback raster
and preview fps, the screen look rows and profile, and version.

Architecture, command contract, verified behaviour, measured timings and known limits:
[`docs/gui.md`](docs/gui.md). The standalone `owb scope` preview of a show (no GUI) is
[`docs/instrument.md`](docs/instrument.md) §Standalone preview. On Windows (MSVC, Build Tools,
WebView2, WASAPI/WinMM): [`docs/windows.md`](docs/windows.md). Offline use: the GUI does not
need network access.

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
| `owb-params` | parameter registry: the one table (62 entries: 47 `signal`, 9 `screen`, 6 `verb`), validation, layered precedence resolver, CC-learn |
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
module, importer, profile, motion and transition, and `examples/owb-showcase/` is the
flagship 17-cue / 292-beat demo project with its own assets. Also in the tree: `examples/legacy-opener.osc`
(old-document round-trip fixture), `perf/` (benchmarks and measured baselines), `scripts/` (build
and test helpers), `assets/` (test fixtures).

## Docs

The docs map — every file in `docs/`:

- [docs/instrument.md](docs/instrument.md) — `owb-instrument` reference: crate layout, the 41 host parameters, MIDI mapping, voice engine, state, CC-learn, transport, real-time rules, `owb scope`, CI coverage and the **instrument acceptance** table + hardware-only checklist.
- [docs/mix.md](docs/mix.md) — `owb-mix-plug` reference: the shape × music mixer as a CLAP effect, offline parity rule, signal flow, install/load in a DAW, headroom, tests.
- [docs/live.md](docs/live.md) — live surfaces reference: Stage output path (D7), 3D geometry / morph / motion and `--param`, the audio tap, the **audio tap acceptance** and **show plugin acceptance** tables, and the real-time loopback acceptance.
- [docs/gui.md](docs/gui.md) — desktop GUI: Rack / Sequencer (SEQ) / Stage, the Rack mixer and MIDI CC, the Render/Settings sheets, edit classes and fast-seek, the keyboard map, the full Tauri command contract, measured perf numbers and the **known limits**.
- [docs/rack-mixer.md](docs/rack-mixer.md) — Rack mixer design spec: channel A × channel B, gains, crossfade law, audible play; implemented through slice 2 (stream capture, slice 3, is not built).
- [docs/ui-review-gui-refactor-c936338.md](docs/ui-review-gui-refactor-c936338.md) — laptop UI review of the GUI refactor (48 findings B01–B48, ThinkPad T530).
- [docs/gui-refactor-bug-report-c936338.md](docs/gui-refactor-bug-report-c936338.md) — consolidated GUI defect report (adds B49 and the Windows 11 pass); the fixes are merged — the hardware-bound re-checks are §11 of `docs/laptop-test.md`.
- [docs/laptop-test.md](docs/laptop-test.md) — manual run sheet for the new UI and the hardware checklist (audio, MIDI, ffmpeg export, fullscreen, scaling) on a Linux or Windows laptop.
- [docs/live-design.md](docs/live-design.md) — design spec for the live **instrument** and **show**: one core, three surfaces, signal/screen split, 3D geometry, motion, oscillation morph; decisions D1–D22 closed.
- [docs/ui-redesign.md](docs/ui-redesign.md) — interface redesign: Rack / Sequencer / Stage wireframes, control inventory → disposition, keyboard map, UI decisions U1–U14 closed; *implemented* status line.
- [docs/project.md](docs/project.md) — oscillation/project vocabulary, `.osc`/`.owb` formats, project engine + workbench contract.
- [docs/architecture.md](docs/architecture.md) — the full design.
- [docs/calibration.md](docs/calibration.md) — calibration protocol and self-test mapping.
- [docs/crt-display.md](docs/crt-display.md) — the photoreal CRT look: sources, formulas, defaults.
- [docs/link.md](docs/link.md) — the optional Ableton Link backend (`--features link`): `ablink`, API, measurements.
- [docs/release.md](docs/release.md) — how releases are built and published.
- [docs/windows.md](docs/windows.md) — Windows build: MSVC toolchain, WebView2, WASAPI audio, WinMM MIDI, troubleshooting.
- [docs/images/](docs/images/) — README images and the current GUI captures: `owb-gui-rack.png`, `owb-gui-sequencer.png`, `owb-gui-stage.png`, `owb-gui-render.png`, `owb-gui-settings.png`, `owb-gui-drawer.png` (all captured at 1440×880 with the mock bridge).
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
  Sequencer and **Play/Space** in the Rack; WASAPI output and the OSC verbs were verified on
  Windows (2026-12-26, `docs/windows.md` §11). Real-device audio under preview load (0
  underruns, `M` mute without a click) and a real MIDI controller driving a bound knob are on
  the laptop-test hardware checklist — the headless harness covers the mock bridge and the dry
  play thread only. The DAW MIDI-clock path awaits a host with a MIDI port.
- **GUI Rack** — one oscillation: there is no `morph` node in the Rack graph (morph is a SEQ
  cue transition). The mixer's channel B is a stereo WAV bed or a live input stream
  (`STREAM`, offered when the host reports a capture device via `audio_inputs` — ALSA/PipeWire
  capture, WASAPI loopback; a ~40 ms monitor-grade ring, not sample-locked to a DAW). MIDI CC can bind
  signal-class ids only (screen- and verb-class ids are refused) and CC 20–23 are reserved for
  the mixer; a loaded `.osc`/custom graph follows a CC on the audible play thread and the knob
  echo but the preview frame does not rebuild the custom graph — a custom graph is
  preview-only: audible Play and the Rack render refuse it with an explicit message. The paused
  look-edit path is inside the 20 ms UI budget again (15.1 ms median, p95 19.9 ms in the headless
  mock after the commit-path fix; the 30 ms coalescing window now applies only while a look knob
  is dragged); signal-class edits stay inside the 40 ms fast-seek budget. `Export PNG` (E) writes the current
  frame; the **Render** sheet (R) writes a full-definition WAV and, with **Audio + video**, an
  MP4 of the same frames at 512²–4096² and 30/60/120 fps — that needs an `ffmpeg` on `PATH`
  (the sheet says so and offers audio only when it is missing), the same requirement as
  `owb project render --video`. The embedded plugin editor windows (Stage in the show plugin,
  the instrument scope preview) are deferred; Stage is the app's window surface only (NDI/Spout
  and recording are later work).
- Installers exist (NSIS setup `.exe` on Windows, `.deb` + `.AppImage` on Linux; no MSI and no
  macOS artifacts yet) but no binary is code-signed — Windows SmartScreen needs *More info → Run
  anyway* (see [ROADMAP.md](ROADMAP.md)).
- Ableton Link is an optional `owb-control` feature (`--features link`: `LinkPeer` over the
  pure-Rust `ablink` backend, MIT) — the CLI and GUI transports do not switch to a Link session
  yet. Real-scope calibration needs a physical oscilloscope.
- No macOS artifacts.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option. Unless you explicitly state otherwise, any
contribution intentionally submitted for inclusion in this work shall be dual-licensed as above,
without any additional terms or conditions.
