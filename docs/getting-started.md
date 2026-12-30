# Getting started

From nothing to a picture on the virtual scope, then your own artwork, a beat-synced
timeline, a live preview and the desktop workbench. Every command below was run against the
**v0.3.0-beta.1** Linux archive (`owb-0.3.0-beta.1-linux-x86_64.tar.gz`); the output lines
quoted are the ones it printed.

## 0. Install

Packages, runtime requirements and the build-from-source path: [installation.md](installation.md).
The rest of this page assumes `owb` (and `owb-gui`) is on your `PATH`. Every flag of every
subcommand: [cli.md](cli.md).

## 1. Check the install

```sh
owb --version
owb selftest
```

`selftest` runs the simulator against the analytic oracle in `tests/data/numbers.json` and
prints nine PASS lines closing with `ALL PASS (9/9)`. If that passes, the binary renders on
this machine the way it did on the build host — a picture problem after this is content, not
installation.

## 2. Your first frame

```sh
owb render --text HELLO --out hello.png --wav hello.wav
```

```
owb render: "HELLO" (12 strokes) -> 3 frames of 1600 samples @ 96000 Hz / 60 fps, profile ideal-dc
  -> hello.png (1024x1024) + hello.wav
```

Two files: the frame drawn on the virtual scope (`hello.png`, the photoreal CRT look) and the
audio stream that draws it (`hello.wav`, 24-bit stereo — **L = X, R = Y**). That WAV is the
whole product in one file: feed it to a real scope's X/Y inputs and you get the same picture.

- `--look oracle` renders the grayscale raster the self-tests compare instead of the CRT look.
- `--profile` picks the simulated signal chain: `ideal-dc` (default), `ac-soundcard-15.9hz`,
  `tek-2205-like`, `vectrex-like`, `dso-xy-like`.
- `--fs` / `--fps` set the sample budget (`n = round(fs / fps)`; 96 kHz / 60 fps = 1600).
- `--video out.mp4` also encodes every frame (needs `ffmpeg` on `PATH`).

Re-render the WAV through the scope, or play it to a device:

```sh
owb sim hello.wav --out hello-sim.png     # WAV -> simulator image
owb play --list-devices                   # what ALSA/WASAPI offers
owb play hello.wav                        # -> default output device
```

`owb play` needs a real audio device; in a container or headless box it fails with
`CpalSink: ... device is not available` — that is the environment, not the build.

## 3. Your own artwork

`owb convert` picks the importer from the file extension — SVG, DXF, G-code
(`.gcode/.nc/.gco/.ngc`), STL/OBJ/GLB, raster (`.png/.jpg/.bmp`), CSV waypoints, `.param`
parametric specs and `.txt` Hershey text. One file per importer, run from the repo root:

```sh
owb convert examples/owb-showcase/assets/emblem.svg      --out emblem.png --wav emblem.wav
owb convert examples/owb-showcase/assets/frame.dxf       --out frame.png
owb convert examples/owb-showcase/assets/spiral.gcode    --out spiral.png  # feed -> time weight
owb convert examples/owb-showcase/assets/nebula.png      --out nebula.png  # threshold + marching squares
owb convert examples/owb-showcase/assets/constellation.csv --out rose.png
owb convert tests/data/parametric/lissajous.param        --out curve.png   # `lissajous a=2 b=3 phase=0 n=720`
```

Options: `--res` (raster edge, max 4096), `--fit` (margin, default 0.08), `--profile`,
`--look`, `--fs`/`--fps`/`--frames`. The importers live in `owb-import`; what each one does
to a file is in [architecture.md](architecture.md).

## 4. A timeline

`.owb` documents put oscillations on a beat grid with cues, transitions, scenes, motion and
the mixer. The two samples in the repo:

- `tests/data/showcase/showcase.owb` — 9 cues, 68 beats, the smallest full project.
- `examples/owb-showcase/owb-showcase.owb` — the flagship demo, 17 cues / 292 beats, every
  importer, profile and motion preset ([its README](../examples/owb-showcase/README.md)).

```sh
# one frame, mid-timeline
owb project render examples/owb-showcase/owb-showcase.owb --out beat-72.png --beat 72 --res 1024

# the whole timeline as one 24-bit stereo WAV (L = X, R = Y)
owb project render examples/owb-showcase/owb-showcase.owb --wav showcase.wav

# the whole timeline as video (needs ffmpeg on PATH)
owb project render examples/owb-showcase/owb-showcase.owb --video showcase.mp4

# the .owb timeline as a live session: dry run first, then on a device
owb project play examples/owb-showcase/owb-showcase.owb --dry --seconds 10
owb project play examples/owb-showcase/owb-showcase.owb --clock internal
owb project play examples/owb-showcase/owb-showcase.owb --clock midi --list-ports   # needs a MIDI port
```

The full 292-beat render is 9,386 frames — 90 MB of WAV and roughly 30 s on a laptop
([measurement](../examples/owb-showcase/README.md)). Add `--music bed.wav` to sum a music
bed with the shape, or `--param id=value` to override a registry parameter
(`fit.margin=0.1`, `xform.rx=15`).

**Live preview in a browser** — no GUI needed:

```sh
owb scope examples/owb-showcase/owb-showcase.owb --port 8099
# -> http://127.0.0.1:8099/ (MJPEG stream, /stream.mjpg, /frame.jpg)
```

**The headless show runtime** — scenes, triggers and a JSONL control log:

```sh
owb show examples/owb-showcase/owb-showcase.owb --dry --control show.jsonl
owb show examples/owb-showcase/owb-showcase.owb --dry \
  --events examples/owb-showcase/events.txt --control show.jsonl --length 12
```

Formats and engine semantics: [project.md](project.md). The show runtimes, the audio tap
and the standalone preview: [live.md](live.md).

## 5. The desktop workbench

```sh
owb-gui                      # from the archive, .deb, AppImage or the Windows installer
# or, from a source checkout:
cd app/src-tauri && cargo run --release
```

Three surfaces share the TEK-2400 plate, switched with `1` / `2` / `F`:

| surface | what it is |
|---|---|
| **Rack** | the live instrument — panels A SOURCE · B SHAPE · C MOTION · D SCAN · E SCREEN/LOOK · F OUTPUT · G MIXER around the CRT |
| **Sequencer (SEQ)** | the `.owb` deck — cues, scenes, triggers / jack bay, take recorder, **Go live** |
| **Stage** | the full-bleed tube and its HUD |

First steps: `OPEN` a project (try `examples/owb-showcase/owb-showcase.owb`), `Space`
play / audible play, `R` the Render sheet, `S` Settings, `E` export the current frame as
PNG, `G` Go live, `?` the full key map. Architecture, the command contract and the measured
timings: [gui.md](gui.md).

## 6. Where next

| I want to… | read |
|---|---|
| understand what the tool is for and how the pipeline works | [README.md](../README.md), [architecture.md](architecture.md) |
| author a `.owb` / `.osc` document, or drive it with MIDI / OSC | [project.md](project.md) |
| run a show, wire the audio tap, control the mixer | [live.md](live.md), [mix.md](mix.md) |
| work in the desktop app | [gui.md](gui.md), [laptop-test.md](laptop-test.md) |
| tune the CRT look, calibrate against a real scope | [crt-display.md](crt-display.md), [calibration.md](calibration.md) |
| build on Windows | [windows.md](windows.md) |
| cut a release | [release.md](release.md) |
