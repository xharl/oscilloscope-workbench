# Command line

`owb` is the headless half of Oscilloscope Workbench: the same engine the desktop app drives,
scriptable. One binary covers the whole pipeline — import → geometry graph → scan → DSP → WAV
and the virtual scope — plus the `.owb` timeline, the headless show runtime and the HTTP
previews.

```sh
owb --help                 # command index and exit codes
owb <command> --help       # full usage for one command
owb --version              # `owb <version>`
```

## Conventions

- **Exit codes** — `0` the command did what it was asked; `2` bad command line (unknown flag,
  missing value, number out of range, or an argument that draws nothing); `1` the input was
  read but the command failed (I/O, malformed file, import error, nothing to draw).
- **Stereo WAV** — every WAV written or read here is 24-bit stereo with **left = X, right = Y**:
  play it to a real scope's X and Y inputs and the picture is the file.
- **Frame budget** — `n = round(fs / fps)` samples per frame. Defaults are `--fs 96000` and
  `--fps 60`, so `n = 1600` and a frame period of 16.667 ms.
- **Profiles** — the simulated signal chain: `ideal-dc`, `ac-soundcard-15.9hz`, `tek-2205-like`,
  `vectrex-like`, `dso-xy-like` (default `ideal-dc`).
- **Looks** — `scope` (the photoreal RGB CRT look, default) or `oracle` (the grayscale
  defect-model raster the self-tests compare).
- **Parameters** — `--param <id>=<value>`, repeatable, overrides a registry parameter for this
  run (`fit.margin=0.1`, `xform.rx=15`, `look.exposure=3.2`, `morph.t=0.5`). The ids are the
  `owb-params` table; they are what the Rack knobs write and what a MIDI CC binds to.
- **Video** — `--video out.mp4` encodes every rendered frame (H.264) and needs `ffmpeg` on
  `PATH`. The command fails with a clear message when it is missing.

## Command index

| command | what it does |
|---|---|
| [`selftest`](#owb-selftest) | run the simulator self-calibration suite |
| [`render`](#owb-render) | Hershey text → scanned frames → PNG (+ WAV, + MP4) |
| [`convert`](#owb-convert) | any importer (SVG, DXF, G-code, mesh, raster, CSV, parametric, text) → PNG/WAV |
| [`project render`](#owb-project-render) | a `.owb` timeline → WAV, PNG at a beat, MP4 |
| [`project play`](#owb-project-play) | a `.owb` timeline live on a device, internal or MIDI clock |
| [`osc render`](#owb-osc-render) | one `.osc` oscillation as a one-cue project → WAV / PNG / MP4 |
| [`show`](#owb-show) | headless show runtime: WAV, PNG, JSONL control log (`--dry`) |
| [`scope`](#owb-scope) | live preview of a `.owb` show over HTTP (MJPEG) |
| [`sim`](#owb-sim) | a stereo WAV → simulator image |
| [`view`](#owb-view) | a stereo WAV → live CRT preview over HTTP (MJPEG) |
| [`play`](#owb-play) | a stereo WAV → an audio output device (ALSA / WASAPI) |
| [`run`](#owb-run) | a graph `.json` → N frames headless (PNGs + WAV) |
| [`bench`](#owb-bench) | per-frame budget meter |

The two sample documents in the repo: `tests/data/showcase/showcase.owb` (9 cues, 68 beats) and
`examples/owb-showcase/owb-showcase.owb` (17 cues, 292 beats — every importer, profile and
motion preset; see its [README](../examples/owb-showcase/README.md)).

## owb selftest

```
usage: owb selftest [--golden DIR]
```

Runs the simulator self-calibration suite against the analytic oracle
(`tests/data/numbers.json`) and prints one PASS/FAIL line per case; a healthy build closes with
`ALL PASS (9/9)`. `--golden DIR` also re-renders the golden rasters into `DIR`. This is the
acceptance gate for an install: the simulator runs here as it does on the build host.

```sh
owb selftest
owb selftest --golden tests/golden/sim
```

## owb render

```
usage: owb render --text "HELLO" [--fs <hz>] [--fps <hz>] [--profile <name>]
               [--frames K] [--look <scope|oracle>] --out <file.png>
               [--wav <file.wav>] [--video <file.mp4>]
               [--param <id>=<value>]...
```

Draws text with the single-stroke Hershey font, scans it into frames and renders the last one
through the virtual scope.

| option | meaning |
|---|---|
| `--text <string>` | text to draw, `\n` starts a new line (required) |
| `--out <file.png>` | PNG to write (required) |
| `--wav <file.wav>` | also write the scanned stream as a 24-bit stereo WAV |
| `--video <mp4>` | also encode every rendered frame as H.264 (ffmpeg) |
| `--fs <hz>` | stream rate, default 96000 |
| `--fps <hz>` | frame rate, `n = round(fs / fps)`, default 60 |
| `--frames <K>` | frames to scan and render, default 3 |
| `--profile <name>` | scope preset, default `ideal-dc` |
| `--look <scope\|oracle>` | CRT look or grayscale oracle, default `scope` |
| `--param <id>=<v>` | registry parameter override (repeatable) |

```sh
owb render --text HELLO --out hello.png --wav hello.wav
# owb render: "HELLO" (12 strokes) -> 3 frames of 1600 samples @ 96000 Hz / 60 fps,
#   profile ideal-dc -> hello.png (1024x1024) + hello.wav
```

## owb convert

```
usage: owb convert <input> [--wav <file.wav>] [--out <file.png>] [--fs <hz>]
                  [--fps <hz>] [--frames K] [--res <px>] [--look <scope|oracle>]
                  [--profile <name>] [--fit <margin>]
```

Imports a drawing and scans it into the virtual scope, picking the importer by extension.
At least one of `--out` / `--wav` is required.

| extension | importer |
|---|---|
| `.svg` | `usvg`, vector |
| `.dxf` | layers → groups |
| `.gcode` `.nc` `.gco` `.ngc` | modal parser, arcs, feed rate → time weight |
| `.stl` `.obj` `.glb` `.gltf` | feature-edge wireframe |
| `.png` `.jpg` `.jpeg` `.bmp` | threshold + marching squares |
| `.csv` | `x,y,z,feed` waypoints |
| `.param` | a parametric curve spec line, e.g. `lissajous a=2 b=3 phase=0 n=720` |
| `.txt` | Hershey text |

| option | meaning |
|---|---|
| `--out <file.png>` | render the last frame |
| `--wav <file.wav>` | write the scanned stream (24-bit stereo, L = X, R = Y) |
| `--res <px>` | raster edge, default 1024 (max 4096) |
| `--fit <margin>` | margin kept free on every side, 0..1, default 0.08 |
| `--frames <K>` | frames to scan and render, default 1 |
| `--fs` / `--fps` / `--profile` / `--look` | as in `render` |

```sh
owb convert examples/owb-showcase/assets/emblem.svg --out emblem.png --wav emblem.wav
# owb convert: svg .../emblem.svg (6 strokes) -> 1 frame of 1600 samples @ 96000 Hz / 60 fps,
#   profile ideal-dc -> emblem.png (1024x1024) + emblem.wav
```

## owb project render

```
usage: owb project render <file.owb> [--wav <file.wav>] [--out <file.png>]
       [--video <file.mp4>] [--beat <B>] [--fs <hz>] [--res <px>]
       [--look <scope|oracle>] [--bpm <tempo>] [--param <id>=<value>]...
       [--music <file.wav>] [--mix-shape <g|gx,gy>] [--mix-music <g|gl,gr>]
```

Renders a `.owb` project (embedded oscillations, cue lengths, transitions) as a timeline:
every frame `k` is rendered at beat `(k + 0.5) * beats_per_frame`, where
`beats_per_frame = (n / fs) * (bpm / 60)` and `n` is the project's samples per frame.
At least one of `--wav` / `--out` / `--video` is required.

| option | meaning |
|---|---|
| `--wav <file.wav>` | all frames as a 24-bit stereo WAV (L = X, R = Y) |
| `--out <file.png>` | the PNG of the frame containing `--beat` |
| `--beat <B>` | beat the PNG is taken at, default 0 |
| `--video <mp4>` | also encode every frame (ffmpeg) |
| `--res <px>` | raster edge of the PNG / video, default 1024 (max 4096) |
| `--bpm <tempo>` | project tempo override, 20..=300 |
| `--music <file.wav>` | a music signal mixed into every frame |
| `--mix-shape <g>` | shape gain, one value or `gx,gy`, default `1,1` (`\|g\| <= 8`) |
| `--mix-music <g>` | music gain, one value or `gl,gr`, default `1,1` with `--music` |
| `--fs` / `--look` / `--param` | as in `render` |

```sh
owb project render examples/owb-showcase/owb-showcase.owb --out beat-72.png --beat 72 --res 1024
# owb project render: "owb-showcase": 17 cues, 292 beats @ 112 bpm -> 9386 frames of 1600
#   samples @ 96000 Hz / 60 fps (profile tek-2205-like), frame 2314 at beat 72 -> beat-72.png
```

The full timeline of the showcase is 9,386 frames: a ~90 MB WAV and roughly 30 s on a laptop
([measurement](../examples/owb-showcase/README.md)). The mixer arithmetic behind `--music` /
`--mix-*`: [mix.md](mix.md).

## owb project play

```
usage: owb project play <file.owb> [--clock <internal|midi>] [--midi-port <name>]
                      [--device <id>] [--seconds <S> | --frames <N>]
                      [--bpm <tempo>] [--quantise <now|beat|bar>]
                      [--lead-ms <ms>] [--music <file.wav>]
                      [--mix-shape <g|gx,gy>] [--mix-music <g|gl,gr>]
       owb project play --list-devices | --list-ports
```

Plays a `.owb` project live: a beat source (the internal clock, or an incoming MIDI clock)
drives the project's `Session` and every frame (`n` samples at 96000 Hz) goes to an audio
output device. While the transport is stopped, silence frames keep the device fed.

| option | meaning |
|---|---|
| `--clock <internal\|midi>` | beat source, default `internal` |
| `--midi-port <name>` | MIDI input port to follow, default: the first one |
| `--device <id>` | cpal output device id or name, default device when omitted |
| `--seconds <S>` / `--frames <N>` | stop after S seconds / N frames (mutually exclusive) |
| `--quantise <now\|beat\|bar>` | when cue triggers apply, default `beat` |
| `--lead-ms <ms>` | produce frames this far ahead of the device (internal clock only; default 100, 0 = no lead) |
| `--music` / `--mix-shape` / `--mix-music` | the same mixer flags as `project render` |
| `--list-devices` / `--list-ports` | print the host's output devices / MIDI input ports and exit |
| `--dry` | no audio device: render and drop every frame, print one line per bar boundary |

```sh
owb project play examples/owb-showcase/owb-showcase.owb --dry --seconds 10
# owb project play: dry run: 600 frames (10.000 s) of 1600 samples @ 96000 Hz @ 112 bpm,
#   5 bar lines, 1 cue change, 0 silent frames
owb project play examples/owb-showcase/owb-showcase.owb --clock midi --midi-port loopMIDI  # needs that port
```

`--dry` is the CI path: deterministic, no device, no wall clock. Live MIDI / OSC semantics:
[live.md](live.md).

## owb osc render

```
usage: owb osc render <file.osc> [--wav <file.wav>] [--out <file.png>]
       [--video <file.mp4>] [--beat <B>] [--beats <N>] [--bpm <tempo>]
       [--fs <hz>] [--res <px>] [--look <scope|oracle>] [--param <id>=<v>]...
```

Renders one `.osc` oscillation as a one-cue project. Same frame/beat arithmetic as
`project render`; at least one of `--wav` / `--out` / `--video` is required.

| option | meaning |
|---|---|
| `--beats <N>` | length of the one-cue wrap in beats, default 4 |
| `--bpm <tempo>` | tempo of that wrap, 20..=300, default 120 |
| `--beat <B>` | beat the PNG is taken at, default 0 |
| `--wav` / `--out` / `--video` / `--fs` / `--res` / `--look` / `--param` | as in `project render` |

```sh
owb osc render examples/legacy-opener.osc --out osc.png
# owb osc render: ... oscillation "opener", 4 beats @ 120 bpm (motion sway over 4 beats)
#   -> 375 frames of 512 samples @ 96000 Hz / 187.5 fps, frame 0 at beat 0 -> osc.png
```

## owb show

```
usage: owb show <file.owb> --dry [--clock <internal|midi>] [--bpm <tempo>]
                 [--length <bars>] [--wav <file.wav>] [--out <file.png>]
                 [--control <file.jsonl>] [--events <file>] [--tap <file.wav>]
                 [--fs <hz>] [--res <px>] [--look <scope|oracle>]
                 [--param <id>=<v>]...
```

Renders a `.owb` show headlessly through `ShowRuntime`: a WAV of the scanned frames, a PNG of
the last frame and a JSONL control track (one `ControlEvent` per line, plus one
`source: tap` line per delivered tap frame when `--tap` is given). No audio device and no wall
clock are used; the same command line always writes the same bytes.

| option | meaning |
|---|---|
| `--dry` | required: render to files, no live device output |
| `--clock <internal\|midi>` | internal clock, or a synthetic 24-ppqn MIDI tick train |
| `--bpm <tempo>` | tempo override, 20..=300 (also the synthetic MIDI tick rate) |
| `--length <bars>` | render this many bars (default: one pass of the timeline) |
| `--wav <file.wav>` | WAV of the scanned frames, default `<stem>.show.wav` |
| `--out <file.png>` | PNG of the last frame, default `<stem>.show.png` |
| `--control <file>` | JSONL control track, default `<stem>.show.jsonl` |
| `--events <file>` | scripted MIDI notes: one `<beat> <note> [velocity]` line each |
| `--tap <file.wav>` | audio tap replay: the WAV drives the audio trigger rows and adds one JSONL tap line per frame |
| `--fs` / `--res` / `--look` / `--param` | as in `render` |

```sh
owb show examples/owb-showcase/owb-showcase.owb --dry --control show.jsonl
owb show examples/owb-showcase/owb-showcase.owb --dry \
  --events examples/owb-showcase/events.txt --control show.jsonl --length 12
```

Without `--wav`/`--out`/`--control` the three files default to `<stem>.show.{wav,png,jsonl}`
beside the document.

## owb scope

```
usage: owb scope <file.owb> [--fps 30] [--res 512] [--port 8099] [--bind 127.0.0.1]
                      [--seconds S] [--look scope|oracle]
```

Previews a `.owb` show live: the show engine (`ShowRuntime`, internal clock) is stepped at
`--fps` and every frame is rasterised at `--res` and served over HTTP as MJPEG. Preview only:
no audio device and no `--dry`. Without `--seconds` the server runs until stopped.

| option | meaning |
|---|---|
| `--fps <hz>` | stream frame rate, default 30 (0.1..=240) |
| `--res <px>` | preview raster edge, default 512 (16..=4096) |
| `--port <port>` | TCP port, default 8099 (0 = ephemeral) |
| `--bind <ip>` | interface to listen on, default 127.0.0.1 |
| `--seconds <S>` | render S seconds of frames, then exit 0 |
| `--look <scope\|oracle>` | CRT look or grayscale oracle, default `scope` |

Routes: `/` (a viewer page) · `/stream.mjpg` · `/frame.jpg`.

```sh
owb scope examples/owb-showcase/owb-showcase.owb --port 8099
# owb scope: http://127.0.0.1:8099/ (tek-2205-like profile, 512x512, 30 fps)
```

## owb view

```
usage: owb view <wav> [--profile NAME] [--fps 30] [--res 512] [--port 8099] [--bind 127.0.0.1]
```

Renders a stereo WAV through the photoreal CRT look in real time, looping forever, and serves
the frames over HTTP. Same routes as `scope`.

| option | meaning |
|---|---|
| `--profile <name>` | scope preset, default `ideal-dc` |
| `--fps <hz>` | stream frame rate, default 30 |
| `--res <px>` | raster edge, default 512 (16..=4096) |
| `--port <port>` | TCP port, default 8099 (0 = ephemeral) |
| `--bind <ip>` | interface to listen on, default 127.0.0.1 |

```sh
owb view hello.wav                  # http://127.0.0.1:8099/ in a browser
```

## owb sim

```
usage: owb sim <wav> [--profile <name>] [--fps <hz>] --out <file.png>
               [--frames K] [--look <scope|oracle>] [--video <file.mp4>]
```

Plays a stereo WAV (left = X, right = Y) through the virtual scope and writes the last
processed frame as a PNG.

| option | meaning |
|---|---|
| `--out <file.png>` | PNG to write (required) |
| `--profile <name>` | scope preset, default `ideal-dc` |
| `--fps <hz>` | frame rate of the simulated stream, default 60 |
| `--frames <K>` | process at most the first K frames (default: all) |
| `--look` / `--video` | as in `render` |

```sh
owb sim hello.wav --out hello-sim.png
# owb sim: 3/3 frames of 1600 samples @ 96000 Hz, profile ideal-dc -> hello-sim.png (1024x1024)
```

## owb play

```
usage: owb play <file.wav> [--fps <hz>] [--device <id|name>] [--trim-db <db>]
                [--dc <hz>] [--loops <n>] [--buffer <frames>] [--ring-ms <ms>]
                [--no-resample]
       owb play --list-devices
```

Streams a 24/16-bit stereo WAV (left = X, right = Y) to an audio output device (ALSA on Linux,
WASAPI on Windows) through the `owb-audio` output chain, paced to real time.

| option | meaning |
|---|---|
| `--fps <hz>` | frame rate used to split the stream, default 60 |
| `--device <id>` | cpal output device id or name, default device when omitted |
| `--trim-db <db>` | output trim gain in dB, default 0 |
| `--dc <hz>` | enable the DC blocker at this corner (e.g. 15.9), default off |
| `--loops <n>` | repeat the WAV n times, default 1 |
| `--buffer <frames>` | request a fixed device buffer (`BufferSize::Fixed`) |
| `--ring-ms <ms>` | SPSC ring capacity in milliseconds (default: half a second at the device rate) |
| `--no-resample` | refuse a WAV rate the device does not offer (default: pick the device rate and resample) |
| `--list-devices` | print the host's output devices and exit |

```sh
owb play --list-devices
owb play hello.wav
owb play hello.wav --device "Speakers (Realtek(R) Audio)" --trim-db -6 --loops 2
```

Rate negotiation, device names and the WASAPI notes: [windows.md](windows.md) §4.

## owb run

```
usage: owb run <project.json> --frames N [--out DIR] [--wav FILE]
               [--profile NAME] [--fps 60] [--fs 96000]
               [--look <scope|oracle>]
```

Loads a project graph, evaluates N frames headlessly and optionally writes a WAV of the stream
and one PNG per frame (`frame_0000.png`, …).

| option | meaning |
|---|---|
| `--frames N` | frames to evaluate (required) |
| `--out DIR` | write one PNG per evaluated frame into DIR |
| `--wav FILE` | write the evaluated frames as a 24-bit stereo WAV |
| `--profile` / `--fps` / `--fs` / `--look` | as in `render` |

A scan node's `n` parameter overrides the frame budget (the summary reports the frame length
actually evaluated), and a relative `import-*` path in the graph resolves against the graph
file's directory, not the current one.

```sh
owb run perf/fixtures/demo_graph.json --frames 2 --out frames --wav demo.wav
# owb run: 5 nodes, 2 frames of 1600 samples (3200 total) @ 96000 Hz / 60 fps, profile ideal-dc
```

## owb bench

```
usage: owb bench [--frames <K>] [--fs <hz>] [--fps <hz>]
```

Times the default text → fit → scan graph and the `ScopeSim` render per frame, and prints
mean / max milliseconds against the frame period — the question the project asks of itself is
"does one frame fit in 16.7 ms?".

| option | meaning |
|---|---|
| `--frames <K>` | frames to time, default 30 |
| `--fs <hz>` / `--fps <hz>` | as in `render` |

```sh
owb bench --frames 10
#   stage        samples/frame   mean ms   max ms  % period
#   eval_frame            1600       ...      ...       ...%
#   sim render            1600       ...      ...       ...%
#   total                 1600       ...      ...       ...%
#   verdict: within budget — N ms spare per frame at the mean
#        or: over budget — N ms too slow per frame at the mean
```

The milliseconds are this machine's numbers; the frame period is the fixed 16.667 ms the
verdict is judged against. Measured baselines on the reference laptop:
[perf/RESULTS.md](../perf/RESULTS.md).

## Formats and semantics

This page is the command surface. What the documents contain and how the engines interpret
them:

- [project.md](project.md) — `.osc` / `.owb` formats, the project engine, scenes, triggers, the runtimes, OSC paths.
- [live.md](live.md) — the live surfaces: audio tap, `--param`, the `owb scope` / `owb show` runtimes, stage output.
- [mix.md](mix.md) — the shape × music mixer arithmetic behind `--music` / `--mix-*`.
- [crt-display.md](crt-display.md) — the CRT look and the profiles (`--look`, `--profile`).
- [calibration.md](calibration.md) — what `owb selftest` checks and the hardware calibration protocol.
