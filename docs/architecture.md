# Oscilloscope Animation Workbench — Architectural Design

Status: **design reference — the code has since been built** (see `README.md` for the current
state). Date: 2026-12-24.
Grounding: the `oscilloscope-imaging` research notes (01–05, 47 sources) and the companion
`oscilloscope-math` dataset's `numbers.json` (all numbers quoted below come from there).

## 1. Goal

Import digital files (text, **2D vector** SVG/DXF, raster, **3D meshes**, **trajectories such as
G-code**, parametric math, data), convert them into a two-channel (X/Y, optional third Z)
audio signal that redraws the content on an oscilloscope in XY mode — with **transforms,
warps and morphing between geometries**. Modular graph of generators/ops; real-time
interactive editing; offline render to WAV that is bit-identical in structure to the live
stream.

Non-goals v1: DAW, plugin hosting, raster video, hidden-line removal, audio-reactive
modulation.

## 2. Constraints that drive every decision

| Fact | Number | Consequence |
|---|---|---|
| One sample = one point on screen. N = fs/fps | 48k/60 = 800; 96k/60 = 1600; 96k/120 = 800 | **The frame budget in samples is the core currency.** UI exposes samples/frame as primary setting. |
| Bandwidth budget B/fps harmonics; corner rounding r_min = L·fps/(2πB) | 333 harmonics @20k/60; ≈0.48 mm on a 10 cm screen (L=10 screens) | Geometry simplification and sample-rate choice are the levers for sharpness. |
| Brightness = energy per unit length | constant speed = constant brightness; dwell = grey | Scanner must **arc-length resample**; speed profile is a style parameter, not an optimisation. |
| Raster is not viable at audio rates | 48k/60 → M ≤ 20 px/side (Nyquist) | Vector-first tool; raster only as a special effect. |
| Error budget #1: L/R skew/phase | 1 sample @48k = 7.5° @1 kHz → 0.877 minor/major | **Sample-synchronous stereo path is mandatory.** No OS mixer resampling; exclusive/ASIO/JACK; never resample channels independently. |
| Error budget #2: AC coupling | 15.9 Hz corner → 15° @60 Hz, droop, no sub-audio motion | DC-coupled output assumed; device profile carries the coupling flag; preview simulates it. |
| ZOH droop @20 kHz | −2.64 dB @48k; −0.63 dB @96k | **Default fs = 96 kHz.** |
| Z blanking | Keysight: EXT TRIG = Z (>1.4 V blanks); analog scopes: front Z input | Blanking strategy is **per device**: Z channel / fast retrace / route along ink. |
| Frame rate is audible | 60 fps frame = 60 Hz fundamental | Intrinsic; expose as a documented property. |
| Flicker floor | 50–60 fps | Default fps 60. |
| **No oscilloscope owned** | — | **The simulator is the display device and the acceptance oracle.** Build it first; calibrate it against `numbers.json`; hardware is only a later sink. |

## 3. Three planes, one contract

```
CONTROL PLANE  (UI, graph editing, import)                 no deadline
   │ queued, versioned commands            ▲ telemetry (per-node ms, budget meter)
   ▼                                        │
BUILD PLANE    (frame builder / worker pool)               soft real-time, 16.7 ms/frame
   shape subgraph → Scanner → sample subgraph → Frame(n samples, XY[Z])
   │ immutable frames through an SPSC ring (depth 8–16)
   ▼
SINK PLANE     two interchangeable consumers of the same Frame stream
   ├─ VirtualScope (default — no hardware owned yet)
   │     analog model → beam/phosphor → image
   │     headless CPU (golden tests) or GPU (live view, may drop frames)
   └─ AudioDevice (later): audio callback → crossfade → gain/limiter → DAC → real scope
```

Rule: **the audio callback is a jukebox, not a synth.** All DSP state lives in the builder;
the callback copies, ramps, limits, writes.

## 4. Core data model

- `Vec2 f32`; `Stroke { points, closed, weight, id }`; `Shape { strokes, bbox, length, version }`.
  Stroke ids are stable across frames (ordering and morphing depend on it).
- `Frame { index, n, xy: f32[2n] interleaved, z: Option<f32[n]>, generation }` — immutable.
- Graph: typed DAG. Port types: `Shape`, `Samples`, `Scalar`, `Modulator`, `Clock`.
- Time: the **sample clock is the frame** (`N = round(fs/fps)` exactly, no drift); the
  **timeline is beat position** from a `TimeSource` — internal tempo map by default, where
  beat is a function of frame index, external sync in §16. Animation parameters are
  functions of timeline position, never wall-clock.
- Asset: `.oscvec` — immutable vector asset (strokes + metadata), keyed by
  `hash(source bytes, importer version, params)`.
- Project: JSON — graph, params, keyframes, device profile, asset refs.

## 5. Module system

Contract: a module is pure w.r.t. `(inputs, params, frame context)`; deterministic; no I/O;
reports its own cost. n-ary inputs allowed (composition nodes take a list of shapes).

Catalogue v1:

| Class | Ports | Modules |
|---|---|---|
| Generators / importers | → Geo | Text (Hershey single-stroke default, outline fonts optional), SVG, DXF, Image (marching-squares trace / edge / raster-lite), Parametric (Lissajous, harmonograph, superformula), 3D mesh (STL/OBJ/GLB/3MF → edges), G-code / trajectory (feed-timed) |
| Ops (2D/3D) | Geo → Geo | Transform (2D/3D affine), Project (ortho/persp), Simplify/Resample, Smooth, Array, Warp (bend/twist/taper/noise), Morph (t), Align/Fit, SelectByGroup, Hatch fill |
| Scanner | Shape → Samples | one module, parameterised (budget, speed profile, blanking, slew/bandlimit, start point, direction) |
| DSP | Samples → Samples | Gain, Sum, Rotate (audio-rate), Filter, Delay, DC-block, Limiter, Z-generate |
| Modulators | → Scalar | Keyframes, LFO, Triggered envelope (cue) |
| Control (external) | Event / Gate → Modulator | MIDI CC/note bindings, OSC routes, scene recall |
| Sinks | Samples → | Device, WAV render, Scope-sim, Probe (peak, slew, DC, seam metrics) |
| Calibration | → Samples/Shape | circle, Lissajous ratios, step, ramp, tilt |

**Composition semantics** (what "chain generators into one coherent whole" means):
composite nodes *merge stroke sets* (with per-input transform/weight), then the scanner
orders all strokes globally and allocates one shared budget. No per-generator frame walls.

Evaluation: topological, memoised on `(input version, param version)`. Static subgraphs
cost 0 per frame. Ordering is solved on shape-version change and cached; animated geometry
keeps the previous stroke order (stable ids) to avoid per-frame stroke swaps.

Plugin path (later, optional): WASM modules over the same typed-port contract.
v1: built-in Rust modules + registry.

## 6. Scheduling and the real-time contract

- `FrameClock`: fs (default 96 000), fps (default 60) → N = 1600. Timeline advances exactly
  N samples per frame.
- `TimeSource` (§16): internal by default; external = MIDI clock, MTC, Ableton Link, host
  transport (plugin). Frames stay N samples; a transport snapshot (beat, tempo, playing) is
  read per frame.
- Builder is deadline-driven, fills the ring to depth (8–16 frames ≈ 130–270 ms lookahead).
  A frame must be committed ≥ 2 frames before it is played.
- Starvation: repeat the last valid frame, bump an underrun counter, surface it in the UI.
- Edits: builder switches to a new **generation** at the next frame boundary; the audio
  thread crossfades old→new slot over N samples (linear ramp) — click-free knob edits.
- **Determinism**: `frame(k) = f(graph, k)`. The offline renderer runs the same builder at
  max speed; the audio-thread chain is replayed offline, so WAV == live.
- Audio callback rules: no allocation, no locks, no syscalls, no logging, bounded loops,
  prefaulted ring, atomic parameter snapshots, hard limiter.
- Threads: UI; import pool; builder thread (design admits 2 parallel frame builders since
  frames are independent); RT thread; preview thread.

## 7. Scanner algorithm (the heart)

Input: Shape (all strokes merged), N, style. Steps:

1. **Order** strokes (NN + 2-opt over endpoints; cached; stable ids).
2. **Close the loop** — a frame is a cycle; the closing move is a budgeted retrace.
3. **Allocate**: g blank samples per transition; N′ = N − Σg distributed over strokes
   ∝ length × weight; deterministic rounding (no drift).
4. **Arc-length resample**: s_k = k·Lᵢ/nᵢ, linear within segments, optional Catmull-Rom.
5. **Speed profile**: constant by default; per-stroke easing gives dwell = brightness.
6. **Transitions**: Z blank (k samples, Z=0) or fast jump.
7. **Pre-filter / slew limit**: LP ≈ 0.4 fs or bounded curvature; zero-phase offline,
   causal + delay-compensated live; one extra sample at kinks.
8. Emit `Frame`.

Seam rule: because every frame is closed, sample N−1 → 0 is a real path segment, not a
jump. A **Seam probe** measures the discontinuity and reports it (it is the classic click
source).

## 8. Signal domain and output chain

- Sample-rate modules run in the builder and keep state across frames (delay, filters).
- Output chain (replayed offline): per-channel trim, optional DC-block (default OFF when
  the device is DC-coupled), limiter, channel map, polarity flip, optional skew
  compensation.
- Z: generated from the blanking mask; ignored when the device has no Z (scanner falls
  back to fast retrace).
- Device profile fields: backend (ASIO / WASAPI-excl / CoreAudio / ALSA / JACK), fs,
  buffer, channel map (x_ch, y_ch, z_ch?), dc_coupled + AC corner, per-channel gain and
  polarity, bandwidth LP, max output (headroom guard), skew samples.

## 9. Geometry: import, transforms, morphing

### 9.1 Canonical geometry — one type, 3D-capable

`Geo { strokes: [ { pts: Vec3[], weight: f32, id, group } ], bbox, length, version }`

- 2D is `z = 0`; there is no separate 2D type. The scanner reads XY only; unprojected 3D
  (z present without a Project node) is flagged in the UI and drawn as the XY projection.
- `weight` is a **time weight**: the scan budget allocates ∝ length × weight. Default 1
  (constant speed). A G-code feed sets `weight = 1/feed`, so the scope replays the real
  machine timing — rapids become fast dim jumps, cuts draw at cutting speed.
  The scanner gains an `allocation` parameter: `length` (default) | `time-weight` | `uniform`,
  and an `order` parameter: `solve` (TSP) | `preserve` (as imported).
- `group` = layer / tool / shell identity (DXF layer, SVG group, G-code tool, STL shell).
  `SelectByGroup` filters; `Style` can assign weights per group.
- Assets immutable, content-hash cached (`.oscgeo`), importer version + parameters stored.

### 9.2 Importers

| Family | Formats | Rules |
|---|---|---|
| 2D vector | **SVG, DXF** | SVG: paths, transforms, groups resolved; arcs→cubics; text→outlines; fills → outline or hatch. DXF: lines, polylines, arcs, splines, blocks; layers→groups |
| 2D raster | PNG/JPG | threshold + marching squares contours; edge mode; raster-lite (≤20 px/side at 48k/60) as an effect |
| 3D | **STL, OBJ, GLB/glTF**, 3MF, PLY | mesh → edges: **feature edges** (dihedral angle, default 30°) or all edges; decimation control; z kept as depth |
| Trajectories | **G-code**, CSV waypoints, DXF polylines | modal parser: G0/G1/G2/G3 (I/J/K **and** R arcs), G17–19 planes, G20/21 units, G90/91, G54–59 offsets, M6 tools→groups; arcs tessellated at chord tolerance; Z → 3D layers; **feed → time weight**; **order preserved** (G-code already encodes the travel) |
| Data / math | text, CSV plot, parametric | |
| Text | TTF/OTF outlines, Hershey single-stroke | Hershey is the default oscilloscope look; real advance/kerning |

- Prior art: OsciStudio already lists G-code input (bundle note 05) — standard practice.
- G-code rapids are exactly the beam-physics "fast = dim" retrace case: keep them (dim) or
  drop them with a `Select` op and let the scanner re-order.
- **Edge budget is the 3D constraint**: 12-edge cube @60 fps/48k = 66.7 samples per edge;
  1,800 lines → 3–11 fps @96 kHz. UI shows edge count and samples/edge; feature-edge
  extraction and decimation are the levers.

### 9.3 Transforms and morphing (Geo → Geo, per frame, memoised)

All parameterisable by modulators (functions of frame index):

- **Transform** — 2D/3D affine (translate, rotate, scale, shear) with pivot; animated
  rotation/orbit.
- **Project** — 3D → 2D: orthographic or perspective, camera position/target/fov, clip;
  outputs z = 0. Scanner stays 2D.
- **Warp** — bend, twist, taper, spherize, polar, noise displacement (displacement field;
  topology untouched).
- **Morph** — two Geo inputs + `t` → interpolated Geo. Correspondence plan built once and
  cached: stroke matching → equal point count by arc-length resampling → start-point and
  direction alignment → optional Procrustes (scale/rotate/translate) → unmatched strokes
  collapse to a point. Modes: `pair` (same topology), `auto` (nearest-centroid matching,
  default), `single` (concatenate each side into one stroke first). Plan tied to both input
  versions; 3D morph is the same in R³.
- **Fit / Align** — bbox fit to frame, centre, equal aspect.
- **Extrude / Revolve** (later) — 2D → 3D wireframe.
- **SelectByGroup / Style** — filter layers, assign weights (e.g. brighten a tool).
- **Simplify / Resample / Smooth** — as before.

Rules:
- **Morph inputs must be topologically static.** Animate after the morph (transform the
  result), never the morph inputs — otherwise correspondence re-solves every frame and the
  figure flickers.
- Morph cost is O(K) lerp per frame; the plan build is the one-time cost.
- The stroke-id contract survives every op: transform/warp/morph keep ids, so ordering and
  stable animation are preserved.
- Video stays deferred (precomputed vector sequence); arbitrary bytes → novelty raster
  generator only.

## 10. The display: scope simulator (first-class — no oscilloscope owned)

With no hardware in hand the simulator is **the display device and the acceptance oracle**,
not a preview. It consumes the same immutable `Frame` stream (N samples at fs) the audio
device would; nothing above the sink changes when a real scope is added later.

### 10.1 Two sinks, one frame contract

- `VirtualScope` (default): frames → analog model → beam/phosphor → image.
- `AudioDevice` (cpal, later): frames → sample-synchronous stereo (ASIO/WASAPI-exclusive).
- Clock: real-time throttled (live view) or free-running (offline render); builder is
  oblivious. The simulator can also read a **WAV file** (any stereo audio → image) to
  validate the renderer independently of the generator stack.

### 10.2 Model A — analog signal chain (per frame, at fs)

Stages in order, each parameterised by the `ScopeProfile`:

| Stage | Model | Bundle number it must reproduce |
|---|---|---|
| Quantization | optional n-bit | 16-bit = 0.0015 % of screen |
| Reconstruction | ideal sinc, or ZOH + anti-imaging LP | ZOH droop −2.64 dB @20k/48k vs −0.63 @96k |
| Coupling | 1-pole HP at corner (off = DC) | 15.9 Hz corner → 14.8° @60 Hz, −0.3 dB |
| Channel mismatch | skew in fractional samples, gain ratio | 1 sample @48k → 7.5° @1 kHz, 0.877 ellipse |
| Deflection amp | per-channel LP (X bw, Y bw) + X/Y phase | Tek 2205: X 2 MHz, Y 20 MHz, ±3° to 50 kHz |
| Noise | optional | — |

### 10.3 Model B — beam and phosphor

- **Energy deposit.** Every sample deposits constant energy (its 1/fs dwell) spread along
  the segment → brightness ∝ 1/speed emerges by construction; retraces go dim; dwell goes
  bright. No luminance heuristic anywhere.
- **Spot.** Gaussian, profile width (default ≈0.15 % of screen).
- **Phosphor.** Class + τ: P11 0.01–1 ms, P1 1–100 ms, P31 long glow (several 100 ms).
  Long τ: one decay per frame (`acc ← acc·e^(−dt/τ) + E`). Short τ: n sub-steps per frame
  with deposition and decay interleaved — required to model flicker honestly.
- **Tone map / exposure** → 8-bit raster (default 1024²), optional bloom.
- **DSO class** (later profile): acquisition-based XY (its own sample clock, trigger,
  display persistence) — a different display class, not a CRT.

### 10.4 Profiles (named, sourced)

`ideal-dc` (defects off) · `ac-soundcard-15.9Hz` · `tektronix-2205-like` ·
`vectrex-like` (20 kHz XY) · `dso-xy` (later). Every parameter traces to `numbers.json` or
notes 01–04, so the simulator itself is *testable*, not trusted.

### 10.5 Debug view (non-physical — the designer's microscope)

Exact vectors + sample dots, speed colour map, retrace highlight, seam marker (N−1→0),
stroke ids, dwell heat map, ideal-vs-sim ghost overlay (what the defect chain did).
Numeric probe: peak, slew, DC offset, seam jump, travel length, budget.

### 10.6 Self-calibration suite (simulator acceptance, runs before any generator)

| Test input | Expected (numbers.json) | Tolerance |
|---|---|---|
| 1 kHz circle, 1-sample skew @48k | minor/major 0.877, phase 7.5° | ±0.02 |
| 20 kHz sine, 48k vs 96k, ZOH | −2.64 vs −0.63 dB | ±0.1 dB |
| Static frame, 15.9 Hz AC corner | collapses (τ≈10 ms); 60 Hz frame → 14.8° phase | ±1° |
| 16-bit quantized ramp | step = 0.0015 % of full scale | exact LSB |
| step through 20 kHz bandwidth | rounded, overshoot ≤ 8 % (digital Butterworth) | qualitative |
| Static line, DC profile | no sag | qualitative |
| Frame boundary | seam probe ≈ 0 (closed loop) | numeric |

### 10.7 Determinism and cost

- Headless CPU path: float64, fixed summation order → golden PNG regression; CLI
  `render <asset> --profile <p> --fs 96000 --fps 60 --out frame.png`.
- Live path: GPU (ping-pong FBO, same math spec), decoupled, may drop frames.
- 1600–3200 segment splats + one decay pass over a 1 Mpx float buffer ≈ ms; never blocks
  the builder or the audio sink.

### 10.8 Honesty about the model

The simulator is a model, not a calibrated instrument. Parameters without a source in the
bundle are marked as such; a `conservative` profile worst-cases the unknowns; when hardware
arrives, run the note-05 §2 protocol, re-fit the profile, and diff.

## 11. Performance budget

| Work | When | Typical | Notes |
|---|---|---|---|
| SVG/text import | on asset change | ms | import pool, cached |
| Raster trace | once | 10–500 ms | import pool |
| Shape ops / merge (1–10k pts) | per frame if animated | µs | pure |
| Stroke ordering (~100 strokes) | on geometry change | <1 ms | cached, frozen while morphing |
| Arc-length resample + scan (1600–3200 pts) | per frame | <100 µs | branch-light, SIMD-able |
| DSP chain (biquads) | per frame | µs | stateful in builder |
| Audio callback | per device block | memcpy + ramp + clip | no alloc, no lock |
| Preview sim | per display frame | GPU | decoupled |

Instrumentation: per-node ms/frame (avg, max), headroom bar against 16.7 ms, underrun
counter. Target: typical graph < 20 % of budget at 96k/60.

## 12. Stack decision

**Rust core + Tauri v2 UI (web front end, WebGL preview).**

- Rust: RT-safety by construction (no GC, no hidden allocations), `cpal` for
  ASIO/WASAPI-exclusive/CoreAudio/ALSA/JACK, SIMD; importers via `usvg`/`resvg`,
  `ttf-parser` + `rustybuzz`, `image` + marching squares, `obj`/`gltf`, `hound`; `nih-plug`
  later for a VST3/CLAP wrapper of the same core.
- Tauri: node canvas and preview in web tech iterate faster; IPC payload is tiny
  (1600 pts × 8 B = 12.8 KB/frame → 768 KB/s at 60 fps).
- Rejected: Python (GIL/GC unsafe for RT; fine for offline experiments only);
  browser-only (no ASIO/JACK, OS resampling breaks error-budget #1); C++/JUCE (viable,
  heavier — only wins if a VST is the primary form factor).
- Plugin route (later): `nih-plug` wrapper; same builder + ring model.

## 13. Repo layout (proposed; not created)

```
oscilloscope-workbench/
  crates/core      data model, graph, scanner, dsp, clock
  crates/scopesim  VirtualScope: analog chain + beam/phosphor, profiles, self-tests
  crates/audio     cpal backends, ring, device profiles
  crates/import    importers, .oscvec
  crates/render    wav, offline
  app/             tauri front end
  docs/            this design + calibration protocol
  tests/           golden frames, seam, determinism
```

As built (2026-12-25): twelve crates — `owb-core`, `owb-sim`, `owb-scan`, `owb-import`,
`owb-geom`, `owb-dsp`, `owb-graph`, `owb-control`, `owb-audio`, `owb-project`, `owb-plug`,
`owb-cli` — plus `app/` (Tauri v2). The README's *Layout* table is authoritative; the project
layer (`owb-project`, `.osc`/`.owb`) came after this note — see `docs/project.md`.

## 14. Phases

- **P0 — simulator kernel (first)**: Models A+B headless on CPU, `ScopeProfile` set, the
  §10.6 self-calibration suite against `numbers.json`, golden images. Exit: every
  self-test passes; a static line survives `ideal-dc`; the 0.877 skew ellipse and the
  −2.64 dB ZOH droop are reproduced within tolerance.
- **P1 — first pixels**: Shape model, Scanner, one generator (Hershey text), budget meter,
  WAV render → simulator → PNG. Exit: text legible in `ideal-dc`; seam probe ≈ 0;
  repeat render byte-identical; the WAV re-read by the simulator gives the same image.
- **P2 — graph + rack UI + live preview**: SVG, DXF, image trace, text; Transform, Fit,
  composite stack; GPU scope view, debug view, project files.
- **P3 — geometry ops + animation + DSP**: keyframes, warps, Morph (correspondence plan),
  3D import (STL/OBJ/GLB) + Project, filters/sum/rotate/delay, calibration generators.
- **P4 — trajectories + extras**: G-code importer (feed-timed, order preserved), DXF 3D
  polylines, MIDI/OSC control + scenes + control-track recording, `dso-xy` profile,
  WAV-input simulator, video/MP4 export.
- **P5 — hardware path + deeper sync (when a scope exists)**: cpal device out, real
  calibration run, profile re-fit, Ableton Link, plugin wrapper (host transport).

## 15. Risks

- AC-coupled interface → static/slow images impossible (drift, tilt). Hardware check first.
- Windows shared-mode audio resamples and skews channels → ASIO / WASAPI-exclusive only.
- Scope X/Y bandwidth mismatch (e.g. Tek 2205: X 2 MHz vs Y 20 MHz, ±3° to 50 kHz) — not
  limiting at audio rates but part of the profile.
- Ordering instability during animation → stable ids, frozen order.
- Frame-seam artefacts → closure rule + seam probe.
- Z blanking depends on hardware (EXT TRIG as Z on some Keysight models).
- Underrun on heavy graphs → budget meter, adaptive preview, frame repeat policy.

## 16. Sync, external control and A/V integration

Native sync to A/V production software: follow an external clock and accept trigger/control
events for animation transforms and scene switches. Everything remains reproducible.

### 16.1 Control surfaces (v1)

| Protocol | Transport / clock | Events | Notes |
|---|---|---|---|
| **MIDI 1.0 (USB)** | MIDI Clock 24 PPQN + Start/Stop/Continue; **MTC** | note on/off, CC, pitch bend, program change | `midir`; hot-plug; per-device |
| **OSC (UDP)** | timestamped bundles | address routes → params, scenes, gates | `rosc`; bridge to TouchDesigner / Resolume / custom tools |
| Ableton Link (later) | shared tempo + beat phase on LAN | — | best phase lock with DAWs; C++ lib over FFI |
| Host transport (plugin, P5) | DAW transport and tempo | automation | CLAP/VST3 wrapper |
| **MIDI file (SMF)** | tempo map | events | import as automation; export of a recorded performance |

Out of scope: Art-Net/DMX (no use for an XY beam), NDI.

### 16.2 What a trigger can do

- **Param** — set / toggle / momentary on any numeric parameter, range + curve; **MIDI learn**.
- **Scene** — a named snapshot of the whole parameter set. Switching = new **generation**
  (existing mechanism) → audio thread crossfades over N samples → click-free switch. Crossfade
  length is a parameter (0 = hard cut).
- **Cue** — one-shot triggered envelope (morph t 0→1, rotation sweep, scale pop); retriggerable;
  quantized to beat grid or immediate; gate = note on/off.
- **Transport** — start/stop/locate; beat position.

### 16.3 Time model

- The sample clock stays the master of *frames*: every frame is exactly N samples.
- `TimeSource` returns a **transport snapshot** per frame: `{playing, beat, tempo, valid}`.
  Internal (default): beat = f(frame index, tempo map). MIDI clock: ticks → beats (24 per
  beat), tempo estimated and PLL-smoothed (coarse — 20.8 ms per tick at 120 BPM; jitter is
  real). MTC: absolute timecode (1/4-frame precision), not tempo. Link: µs-precision beat +
  tempo. Plugin host: exact.
- The **timeline is beats** (tempo map); animation is a function of beat position, not frame
  index. With the internal clock at fixed tempo this is identical to the earlier model.
- **Latency**: events land at the next frame boundary (≤ 16.7 ms); optional low-latency mode
  cuts builder lookahead to 1 frame. A **latency-compensation offset** (ms) advances the
  timeline to cancel our output latency against the DAW's playback.
- Quantization: immediate, or snap to bar / beat / 1/8 / 1/16.

### 16.4 Recording and determinism

- All incoming events + transport snapshots are written to a **control track** (sample-stamped
  event list) — on by default in live mode.
- Offline render replays the control track → the render equals the live take (`WAV == live`
  preserved). Export/import the control track as SMF.
- Live input without recording is flagged non-reproducible in the UI.

### 16.5 Routing

- `ControlMap`: (device, channel, type, number) → target (param path | scene | cue | transport),
  min/max, curve, toggle mode, quantization.
- OSC namespace: `/oscw/<param path>`, `/oscw/scene/<name>`, `/oscw/cue/<name>/trigger`.
- Event monitor with timestamps; MIDI learn (click param → move knob).

### 16.6 Structural impact

- New port type `Event` / `Gate`; new module class Control (Event → Modulator / Trigger).
- `TimeSource` + `TransportSnapshot`; an `EventQueue` (lock-free ring) from the MIDI/OSC
  listener threads, applied in the builder at frame boundaries.
- New project concept: `Scene` (parameter snapshot).
- No change to the scanner, the simulator, or the audio-thread contract.

### 16.7 Tests

| Test | Pass |
|---|---|
| simulated MIDI clock, ±5 ms jitter | PLL phase error < 1 frame |
| note-on → frame k | applied within 1 frame |
| scene switch | seam-free, no click, crossfade ≤ 1 frame |
| record → replay | byte-identical WAV |
| OSC set / trigger | applied at next frame |

## 17. Open decisions (defaults in bold)

| # | Decision | Default | Note |
|---|---|---|---|
| 1 | Target OS | **Windows** | ASIO path; Linux/macOS via cpal later |
| 2 | Form factor | **standalone app**, plugin later | nih-plug wrapper if DAW sync needed |
| 3 | UI model | **rack (linear, n-ary joins) first**, node canvas later | same DAG underneath |
| 4 | Blanking | **profile-driven**: Z if present, else fast retrace | |
| 5 | Default clock | **96 kHz / 60 fps = 1600 samples** | 96k justified by ZOH droop |
| 6 | Preview | **defect-model sim** (AC corner, skew, gain, bandwidth) | differentiator |
| 7 | Hardware | **none owned** → simulator is the display device + oracle | sets device profile; P4 later |
| 8 | Names/branding | open | |
| 9 | Simulator role | **output sink + acceptance oracle** (headless CPU + GPU view) | not a preview add-on |
| 10 | Default profile | **`ideal-dc`**, with `ac-soundcard-15.9Hz`, `tektronix-2205-like` selectable | |
| 11 | Default phosphor | **P31-like long glow** | flicker-safe at 60 fps |
| 12 | Sim resolution | **1024×1024** | |
| 13 | WAV → simulator | **yes, first-class input** | validates renderer without generators |
| 14 | 2D vector formats v1 | **SVG + DXF** | PDF/AI later |
| 15 | 3D formats v1 | **STL + OBJ + GLB** | 3MF/PLY cheap; STEP later via tessellation |
| 16 | 3D edge mode | **feature edges, 30° dihedral** | all-edges toggle; no hidden-line in v1 |
| 17 | G-code | **generic ISO subset; feed → time weight ON; order preserved** | dialect? (see question) |
| 18 | Morph default | **auto stroke matching + arc-length resample + start alignment** | `pair` / `single` modes |
| 19 | 2D→3D ops | extrude/revolve **later** | |
| 20 | Sync v1 | **MIDI (notes/CC/clock/MTC) + OSC** | Ableton Link P5; plugin host transport P5 |
| 21 | Timeline | **beats + tempo map**; frame index = sample clock | internal tempo default 120 BPM |
| 22 | Trigger latency | **next frame boundary (≤16.7 ms)**; optional 1-frame low-latency mode | |
| 23 | Control recording | **on by default in live mode** (control track; SMF import/export) | keeps render == live |
| 24 | Scene switch | **generation switch + 1-frame crossfade** (length configurable) | reuses the ring mechanism |
