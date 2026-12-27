# Live surfaces — Instrument & Show (design spec)

**Status: v0.2 (2026-12-26) — all decisions D1–D22 closed (see §12).** `[exists]` marks what
the tree already has, `[new]` what this spec introduces. The implementation reference is
[`live.md`](live.md).

## 0. Why

The core is deterministic and complete: `source → graph → scan → phosphor/CRT → PNG / WAV / MP4`,
plus a `.owb` timeline (`owb-project`). Today the GUI is an offline *workbench* with an
instrument prototype behind it (`owb-plug`: fixed demo graph, 4 params, no MIDI). The goal is
two **live** surfaces on the same core:

- **Instrument** — a playable CLAP instrument for a DAW: notes and CC/automation drive the XY
  signal and the picture on the scope; first-class DAW citizen (params automatable, state saved).
- **Show** — a VJ timeline: cues/scenes launched by triggers and by the music itself (DAW
  transport, MIDI, audio tap), quantised to the beat, with a chrome-less **Stage** output.

## 1. One core, three surfaces

| Surface | Who drives time | What is on screen | Form |
|---|---|---|---|
| **Rack** (authoring + instrument params) | you (manual), DAW automation/CC | parameter registry + source + scope | in the desktop app; mirrors the plugin's params |
| **Timeline** (the `.owb` show) | internal, MIDI clock, DAW host transport, MIDI/OSC/audio triggers | cue/scene list, transport, scene params, trigger rules | desktop app *and* `owb-show` plugin |
| **Stage** (live output) | inherited from Timeline | visuals only + 1-line HUD (scene, beat, quantise, fps) | full-screen window inside the app/plugin; projector |

UI rule: **each surface shows only its own spine.** Diagnostics (timings, budget, pipeline,
graph JSON, debug trace, session log, profile) move behind one developer toggle; they are not
part of any default view. The Rack is the parameter registry, not a mirror of the pipeline.
The concrete layout proposal, control inventory and open UI decisions are in
[`ui-redesign.md`](ui-redesign.md).

## 2. Vocabulary

| Term | Meaning | Status |
|---|---|---|
| **Parameter** | one entry of the shared registry (id, range, default, unit) — feeds GUI, CLAP params, CC map, OSC, scenes | registry exists per module (`owb-graph`); **one global registry is [new]** |
| **Scene** | named state: optional oscillation (graph) + parameter values + look + motion | **[new]** (a cue's `oscillation` is a degenerate scene) |
| **Cue** | a Scene placed on the beat timeline with `length_beats` and a `transition` | `[exists]` in `.owb` (`Cue { oscillation, length_beats, transition }`) |
| **Transition** | `cut` / `blend` / `morph`, `beats`, `ease` | `[exists]` |
| **3D signal stack** | full 3D affine + 3D deformers + camera projection applied before the scan (§4.2) | math `[exists]` in `owb-geom::{transform,project}`; graph `transform` node is **2D-only**, no `project` node `[new]` |
| **Motion (animation)** | beat-driven animation of the static frame through the 3D stack: rotate/translate/scale/mirror on any axis, camera moves, warp amount — presets over generic param tracks (§4.2.1) | `OscMotion` (`sway/spin/pulse/off`) animates the **2D** transform node only `[exists]`; 3D presets + tracks `[new]` |
| **Oscillation morph** | morph between two shapes defined inside one oscillation, driven by `morph.t` (§4.3) | `owb-geom::morph` `[exists]`; `.owb`/`.osc` `morph` block and `morph.t` param `[new]` |
| **Trigger** | rule `on {note, cc, osc, audio} → action { next, prev, goto, hold, resume, scene, param }` | `[exists]` note/cc × next/prev/goto/hold/resume; **scene/param/osc/audio [new]** |
| **Clock** | where beat time comes from: `internal`, `midi` (24 ppqn follower), `host` (DAW transport), (`link` later) | internal + midi `[exists]`; host `[exists]` in `owb-plug` prototype; **surface in Session [new]** |
| **Quantise** | when an action lands: `Now`, `NextBeat`, `NextBar` | `[exists]` (`Session::on_midi/on_osc`) |
| **Voice** | one running instrument instance (a pitch + gate + its params) | **[new]** |
| **Tap** | audio-input analysis: level, band envelopes, onset/beat detection → triggers/modulators | **[new]** (`owb-react`) |
| **Take** | recorded control stream (MIDI/CC/OSC/triggers) for deterministic replay | `[exists]` (`owb-control::ControlTrack`, JSONL) |
| **Stage** | the full-screen output view; the only thing on the projector | **[new]** |
| **Workbench** | the offline render/export flows (PNG/WAV/MP4, project render) | `[exists]` |

Naming rule: **Cue** stays "a row on the timeline"; **Scene** is the named state it plays;
**Trigger** is an incoming event rule. "Cue from the audio" in conversation means *a trigger
derived from the music*, not a timeline row.

## 3. Time model

### 3.1 Clocks
- **internal** — `LocalTransport` at the project bpm `[exists]`.
- **midi** — `MidiClockFollower` (24 ppqn, Start/Stop/Continue) `[exists]`.
- **host** — DAW transport: `playing`, `tempo`, `pos_beats`/`pos_seconds` for sample-accurate
  positioning (in a plugin, never a wall clock) `[exists]` in `owb-plug::process`.
- **link** — `owb-control`'s optional `link` feature (`LinkPeer` over `ablink`, follows tempo/beat/
  transport; see `docs/link.md`); not yet wired to the CLI/GUI transports or `Session`.
- All clocks produce the same thing: `(playing, beat, tempo)` at a sample time. The Session
  consumes only that.

### 3.2 Quantise
Every trigger/action carries `Quantise::{Now, NextBeat, NextBar}` `[exists]`. Default for
scene switches: **NextBar** (VJ convention; also `NextBeat`); transport `hold/resume` default
`NextBeat`. A late event lands on the grid, never mid-beat.

### 3.3 Ordering & latency
Within one audio/clock step: (1) drain input queues (MIDI, OSC, triggers, tap), (2) advance the
clock to that sample/time, (3) apply due quantised actions (scene change / param write /
transport), (4) render the frame(s) covering that time. In the plugin this happens inside
`process` with precompiled plans — no allocation, no blocking, no logging on the audio thread.

### 3.4 Tempo changes
Tempo may come from any clock. Scenes keep beat-relative lengths; a tempo change rescales time,
never beat positions.

## 4. Parameter registry (`[new]`)

One table, one source of truth, generated once and shared by every consumer:

```
{ id: "scan.samples", label: "Samples", unit: "smp", min: 64, max: 8192, default: 1600,
  step: 1, class: "signal",            // "signal" | "screen" — see §4.1
  automatable: true, cc: null }
```

- **ids**: follow the existing graph-module/param names where they exist (`fit.*`, `xform.*`,
  `warp.*`, `scan.*`, `motion.*`), look under `look.*` (exposure, bloom, halo, persistence),
  instrument-only under `inst.*` (post gain, pitch mode…). The `class` field is required and
  has no default.
- **Consumers**: GUI Rack controls; CLAP host parameters (same ids → DAW automation and MIDI
  learn for free — **signal class only**, §4.1); internal CC-learn map; OSC/MIDI event paths;
  Scene snapshots; modulators (keyframes/LFO/envelope `[exists]` in `owb-control::modulate`);
  Trigger `param` actions.
- **Precedence** when several sources write the same param at once: manual GUI edit > trigger
  `param` > automation/CC > animation track/modulator > scene base; a higher source owns the
  target while active and the lower one resumes on release (decided 2026-12-26: a DAW lane on
  `xform.rx` takes over from `motion.preset = tumble` until it lets go). Scenes snapshot the
  *resolved* value at capture time.
- **Not parameters**: the source (file/text/import kind) and graph structure — those are
  Scene state, so they cannot be CC-automated mid-note (they change the compiled plan).

### 4.1 Signal vs screen — the audio/visual split (product rule, DECIDED)

**A parameter's class says what it is allowed to touch.** This is the boundary between the
instrument and the display, and it is enforced, not just documented:

- **`signal`** — *feeds the signal path*: it is evaluated before the scan and changing it may
  change the emitted stereo XY audio (`Frame.xy` → WAV, audio device, CLAP audio out). A
  physical oscilloscope would show it too, because the picture *is* the audio. These are the
  parameters a DAW host sees (automatable, CC-learn-able). A signal param may be neutral in a
  given configuration (`xform.sz` under an orthographic camera just scales the discarded
  depth) — that is allowed, because it is part of the geometry that projects to XY.
- **`screen`** — changes only the *simulated display*: the optional `z` channel, the simulator
  beam/energy buffer, the CRT composite, the preview raster and rate, the OSD. It can **never**
  alter an audio sample. These are local preview settings — the instrument plugin does **not**
  expose them as host parameters.

| Registry group | Class | Why |
|---|---|---|
| `source.*` (text / file / import content) | Scene state — **signal** | decides the geometry that becomes XY (not an automatable value) |
| `fit.*`, `xform.*` (margin, translate/rotate/scale XYZ, shear), `cam.*` (projection), `warp.*` (kind, amount, axis) | **signal** | 3D signal geometry (§4.2) — pre-scan geometry → XY |
| `motion.*` (animation kind, loop length); **`morph.t`** (`morph.target`/`morph.mode` are Scene state, §4.3) | **signal** | per-frame transform → the audio itself sways/spins/pulses; `morph.t` deforms one oscillation's shape in place |
| `scan.samples` (n), `scan.order`, `scan.budget` (allocation), `scan.blank_samples`, XY filters (`slew_limit`, `prefilter_hz`) | **signal** | shape the scanned `Frame.xy`; `samples` also sets the loop length → pitch |
| cue timing, **BPM**, transitions (`blend`/`morph`) | **signal** | choose which frame's XY plays when (beat-synced audio) |
| `inst.*` — pitch mode, glide, deflection gain / keytrack, `inst.gain` | **signal** | resample rate, envelope, gain on the XY voice |
| `scan.blanking` (`HardJump` vs `ZBlank`) | **screen** (today) | only toggles `Frame.z`; audio is L/R only and **Z is not written to WAV**. If a Z output channel ever ships, reclassify to signal |
| `look.kind`, `look.exposure`, `look.bloom`, `look.halo`, `look.persistence` | **screen** | CRT composite only (`CrtLook`) |
| `profile` (device profile: coupling, skew, bandwidth, noise) | **screen** (D13) | models the *scope front-end* inside `owb-sim::analog`; the audio output is pre-scope, WAV = raw scanned XY |
| `render.raster`, `render.preview_fps` | **screen** (client) | render/preview resolution and rate — no audio effect |

**Naming fix this forces on the prototype**: `owb-plug`'s current `exposure` param is "output
gain for the XY signal" — that is a *signal* gain misnamed `exposure`. It becomes `inst.gain`
(signal class); the CRT exposure (`look.exposure`, default 3.6) is a screen param and is not a
host parameter of the instrument.

Enforcement (§10):
- **Screen isolation test**: two renders that differ only in screen-class parameters must
  produce **byte-identical WAV** and a visibly different PNG.
- **Host exposure test**: the instrument plugin's parameter list equals the `class = signal ∧
  automatable` set of the registry; a screen-class id in a host param list is a build/test
  failure.
- `automatable` is only consulted for signal entries (screen entries ignore it).

### 4.2 Full 3D signal geometry (DECIDED direction, 2026-12-26)

**Requirement: any 3D transformation must be applicable to the signal** — and the
signal (not only a preview) is the target, so what is transformed is what is heard.

*What exists (verified).* Geometry is already 3D end to end: `owb_core::geo::Stroke.pts` is
`Vec<P3>`, `owb-geom::transform` has `translate([f64;3])`, `scale([f64;3])`,
`rotate_axis(axis, rad)` (Rodrigues), 4×4 `mul`/`apply`; `owb-geom::project` has a
`Camera { eye, target, up, near, fov_deg | half_height }` with ortho and perspective 3D→2D;
`bend/twist/taper/spherize` already take `Axis::{X, Y, Z}` and the graph `warp-*` nodes expose
`amount` + `axis`.

*The gap.* The graph **`transform` node is 2D-only**: params `tx, ty, rot_deg` (rotation about
Z only), `sx, sy` — z passes through untouched. **No camera/project node is registered in the
graph at all** (`project.rs` is only reached from `fit.rs`). So 3D imports and 3D warps are
flattened without ever being able to rotate/pose/project them.

*Rule — the 3D signal stack.* The geometry chain before scanning is:

```
source → fit (normalise) → 3D transform stack → 3D deformers → morph (§4.3)
       → camera projection → XY plane, z = 0 → resample → order → scan → Frame.xy
```

Every node in that chain is **class signal** (host-automatable). The transform stack is a
matrix `T · Rz · Ry · Rx · Sh · S` applied to `P3` (points `[x, y, z, 1]`):

| Registry ids | Meaning | Range / default |
|---|---|---|
| `xform.tx`, `xform.ty`, `xform.tz` | translation (fit-space units) | −8…8, 0 |
| `xform.rx`, `xform.ry`, `xform.rz` | Euler rotation, degrees, `Rz · Ry · Rx` order (`xform.rz` = legacy `rot_deg`) | ±3600, 0 |
| `xform.sx`, `xform.sy`, `xform.sz` | scale per axis | 0.01…8, 1 |
| `xform.sh_xy`, `xform.sh_xz`, `xform.sh_yz` | shears | −4…4, 0 |
| `warp.kind`, `warp.amount`, `warp.axis` | bend / twist / taper / spherize about X, Y or Z (existing `owb-geom` warps, already 3D) | as today |
| `cam.mode` | `ortho` \| `persp` | ortho |
| `cam.yaw`, `cam.pitch`, `cam.dist` | orbit camera around its target (what automation uses; the graph node keeps the full `eye/target/up` form) | ±360°, ±89°, >0 |
| `cam.fov` | vertical field of view, degrees (perspective) | 5…150, 50 |
| `cam.ortho_h` | view half-height (orthographic) | >0, 1 (identity) |

- **Identity contract**: `cam.mode = ortho`, `cam.ortho_h = 1`, zero rotation/translate/shear,
  scale 1 → output **byte-identical** to today's 2D path (a camera with an identity view at
  z = 0 is the current behaviour).
- **Z rule**: the projection writes `z = 0`; the scanner reads XY only (architecture §9.1).
  `Frame.z` (blanking/intensity) is a different, screen-side channel and never audio. Before
  projection, z is real signal geometry: a rotation about X/Y of a 2D shape tilts it and
  foreshortens the XY audio; a 3D import can be posed and projected.
- **Near plane**: `project` drops points with view-space `Z ≤ 1e-6` (no clipping, surviving
  points keep order). Dropped points are absent XY samples — a silent gap; documented, not a
  bug. Soft near-clip is a later refinement.
- **Graph wiring** (`[new]` small addition): register a `project` (a.k.a. `camera`) module taking
  `Geo → Geo` with the camera params; extend `transform` node params to the 3D set above
  (the 2D subset keeps its old indices/meaning: `tx, ty, rot_deg, sx, sy` → `xform.tx, ty,
  rz, sx, sy`). `fit` stays a 2D normalising step.
- **UI**: the Rack `Shape` group stays the 2D quick set (`Fit margin`, `Rotate`, `Scale`,
  `Offset X/Y` = `xform.rz/sx/sy/tx/ty`); the full stack lives behind `▸ 3D transform`
  (Rx/Ry/Rz, Tz, Sz, shears, warp axis/kind, camera) — every row signal-class, every row
  automatable (see `ui-redesign.md` §3).

#### 4.2.1 Motion — animating the static frame in 3D (DECIDED direction, 2026-12-26)

**Requirement: animate a static input — rotate about all 3 axes, translate, mirror,
and any other interesting 3D transform — applied to the original frame that creates the
signal.** The source is static geometry; *everything time-varying is the animation layer
acting on it*: rotate about X/Y/Z, spin, tumble, orbit, translate, scale, mirror, 3D warps,
camera moves. No per-frame source re-import and no new input type — motion is a function of
beat applied to the §4.2 stack, before projection, so it changes the **signal** (the audio).

*What exists.* `OscMotion { mode: Sway | Spin | Pulse | Off, period_beats, amp, phase }` is
compiled into the 2D `transform` node's parameter base (`transform_params(&base, local_beat)`
in `owb-project::engine`) — it can only ever write `rot_deg` (Z), `tx/ty`, `sx/sy`. There is
no animation of rotation about X/Y, z translation, mirror, camera, warps or `morph.t`.

*Rule — presets over a generic track mechanism.* Motion is **canned bundles of modulation
tracks**; the mechanism underneath is data-driven and reuses the existing modulators
(`owb-control::modulate::{Keyframes, Lfo, Envelope}`):

- **Tracks** — `{ target: <any signal registry id>, source: lfo(shape) | keyframes[{beat,
  value, ease}] | envelope, amount, offset, period_beats, phase, mode: add | set }`,
  evaluated at the oscillation's **local beat**, frame-quantised at the render fps. Any
  signal param can be animated with no new code: `xform.rx/ry/rz/tx/ty/tz/sx/sy/sz`,
  `xform.sh_*`, `warp.amount`, `warp.axis`, `cam.yaw/pitch/dist/fov`, `morph.t`. A
  `morph.sweep` (§4.3) is simply the built-in track on `morph.t`. Tracks are Scene state
  (structure); the values they write follow §4 precedence (a host automation lane on the
  same id takes over until it releases).
- **Presets** — `motion.preset` selects a named bundle; the Rack only ever shows the preset
  + amount (+ period/phase in Advanced). All are **signal-class** (`motion.amp`,
  `motion.period_beats`, `motion.phase`; `motion.preset` is Scene state):

| `motion.preset` | What the static frame does | Tracks (targets) |
|---|---|---|
| `off` | nothing (default; byte-identical to today) | — |
| `sway` (legacy) | rocks ±amp°, slight vertical drift, breathing Y | `xform.rz` ±, `xform.ty` ±, `xform.sy` ± |
| `spin_z` / `spin_x` / `spin_y` | one full 360° turn per `period_beats` about that axis (`spin_z` = today's `spin`) | `xform.rz` / `xform.rx` / `xform.ry` ramp 0→360 |
| `tumble` | two-axis tumble (X and Y rotation loops at ±amp°, phase-offset) | `xform.rx`, `xform.ry` ± |
| `orbit` | circle the frame around the view axis / target, keeping it facing forward | `xform.tx`, `xform.ty` circle (+ optional `xform.rz`) |
| `bob` | vertical translation on the beat | `xform.ty` ± |
| `pulse` (legacy) | breathing: both scales together | `xform.sx`, `xform.sy` ± |
| `roll` | slow roll about Z with a tilt wobble | `xform.rz` ramp, `xform.rx` ± |
| `flip_x` / `flip_y` | 180°–360° physical flip about X/Y (edge-on through the plane) | `xform.rx` / `xform.ry` ramp |
| `wobble` | 3-axis small-amplitude sway (X, Y, Z rotations at 1:2:3 phase) | `xform.rx`, `ry`, `rz` ± |
| `custom` | user tracks (D21) — later | arbitrary |

- **Mirroring** is part of the stack, not a preset: a reflection about a model axis. Two
  representations, pick one (D22): signed scale (`xform.sx < 0` = mirror X; then scale range
  becomes −8…8 and animating through 0 gives an edge-on collapse) or explicit
  `xform.mirror_x/y/z` flags (discrete, step-animatable, never passes through zero).
  Either way a mirror is an orientation-reversing transform (`det < 0`) applied before
  rotation: `M = T · Rz·Ry·Rx · Sh · S · Mirror`.
- **"Interesting" 3D transforms available to animation** (all pre-projection, all signal):
  rotation about X/Y/Z and any axis (via `rx·ry·rz` or the axis-angle node), translation
  XYZ, scale XYZ, mirror, shear XY/XZ/YZ, 3D warps bend/twist/taper/spherize about any axis
  (animate `warp.amount`), camera orbit (`cam.yaw`, `cam.pitch`), dolly (`cam.dist`), roll,
  ortho↔perspective, `morph.t`. Later (not this pass): noise displace, polar/array repeat,
  kaleidoscope.
- **Time base** — beat-locked by default (`local_beat` of the oscillation/cue, so a cue
  re-entry restarts its motion; `loop` semantics unchanged); tempo comes from the clock
  (`bpm` / host / MIDI). Determinism: pure function of beat → frame; live == replay
  (golden).
- **Order**: `static source → fit → 3D transform stack (animated base) → 3D warps (animated
  amounts) → morph (animated t) → camera (animated) → scan`. Rotation out of plane before
  projection is what makes a "static input animate": a flat frame rotated about Y
  foreshortens to a line at 90° and opens mirrored on the far side — that modulation is in
  the XY audio.
- **Tests**: `motion.preset = off` and absent `motion` → byte-identical goldens; legacy
  `sway/spin/pulse` renders unchanged; `spin_x` at beat 0.5·period is edge-on
  (`|x| ≤ ε` for a flat frame) and deterministic; `tumble` period matches; a mirror flag
  negates one XY axis without changing the others; tracks are deterministic and lock to
  `local_beat`; a host automation lane on an animated param overrides the track while held.

### 4.3 Morph on a single oscillation (DECIDED direction, 2026-12-26)

**Requirement: a morph must be applicable directly to one oscillation** — not only
as a transition between two cues.

*What exists.* `owb-geom::morph::MorphPlan::build(a, b, mode)` (`mode = Pair | Auto | Single`)
solves the A↔B correspondence once, `eval(t)` lerps the aligned 3D points (`z` included) and
honours the endpoint invariant (`eval(0) = a`, `eval(1) = b`); the graph `morph` node caches the
plan by geometry content signature and exposes `t` + `mode`. In `.owb`,
`TransitionKind::Morph` uses it **only between two cues** (previous cue's Geo → next cue's
Geo over the transition window) — so a one-cue show, a `.osc`, or cue 0 can never morph, and
`morph.t` does not exist as a host parameter.

*Rule.* A morph is also an **oscillation-local operator**. An `Oscillation` may carry an
optional `morph` block; shape **A** is its own pre-scan Geo, shape **B** is `target`; and
`morph.t` is an ordinary **signal-class registry parameter**:

```
"morph": {
  "target": { "kind": "variant", "fit": {...}, "xform": {...}, "warp": {...}, "cam": {...} }
        |   { "kind": "oscillation", "name": "groove" }
        |   { "kind": "shape", "strokes": [ … ] },          // optional, later
  "mode": "auto",               // pair | auto | single   (MorphMode)
  "t": 0.0,                     // default value of morph.t
  "sweep": null                 // optional { "from": 0, "to": 1, "ease": "in_out" }
}
```

- **`target.kind = "variant"` (recommended default)**: B is the *same source* re-run through a
  second `fit/xform/warp/cam` parameter set — self-contained inside one `.osc`, no second
  oscillation, no second cue. `"oscillation"` reuses another oscillation's pre-scan Geo as B
  (classic A→B); `"shape"` (stored stroke snapshot) is optional later.
- **`morph.t`** is in the registry (`0…1`, signal class, automatable/CC-learnable/modulator and
  trigger target). Precedence follows §4: manual edit > trigger `param` > automation/CC >
  modulator; a `sweep` drives `t` over the oscillation's own span (or cue length) unless
  overridden. `morph.target` and `morph.mode` are **Scene state** (structural, change the
  compiled plan; not automatable).
- **Geometry relationship**: at every frame the frames pass `morph.eval(t_k)` — the A and B
  point sets are 3D `P3`; `MorphPlan` already interpolates z linearly. (Procrustes alignment
  is currently a 2D similarity; D18 asks whether to lift it to a 3D similarity.)
- **Composition and order**: `fit → transform → warp → morph (oscillation-local) → camera →
  scan`. The cross-cue `TransitionKind::Morph` stays exactly as today (A = previous cue's Geo,
  B = next cue's Geo over the transition window); it applies *after* each side's own
  oscillation-local morph.
- **Instrument / Show**: `morph.t` is a host parameter of `owb-instrument` — a DAW lane or CC
  sweeps the morph in place on a single note; in Show it is a per-scene parameter. `t = 0`
  must render byte-identically to an oscillation without `morph`.
- **CLI / files**: additive and backwards compatible — an `.osc` or `.owb` without `morph`
  behaves as today; `.osc`/project round-trip preserves it; renders accept parameter overrides
  (`--param morph.t=0.5`).
- **UI**: Rack SIGNAL → new **Morph** group: `t` slider + target chip/select (`variant` /
  oscillation) + `▸ 3D transform` for the B-side variant settings; Show scene form gets a
  Morph `t` slider; cue row carries the morph marker when its oscillation has a `morph` block
  (no marker is drawn today); `▸ Edit scene → sweep`. (See `ui-redesign.md` §3/§4.)

## 5. Instrument surface (playable)

### 5.1 What a note does — pitch = scan loop rate
In XY audio the waveform *is* the picture: the geometry is traced once per loop of period
`T = 1 / rate`, left = X, right = Y. A note `n` sets

```
rate_hz = 440 · 2^((n−69)/12) · 2^(bend/12)      (clamp 20 Hz … 2 kHz)
```

The picture is that same trace; **higher pitch = faster beam = dimmer**, so `look.exposure` is
key-tracked by rate (a *screen*-class compensation — the audio gain is `inst.gain`, §4.1) unless `inst.keytrack`
is off.

Two pitch modes:
- **Free rate (default, D1)** — any note frequency. The trace phase precesses against the
  display refresh unless `rate` is a multiple of the frame rate, so the figure slowly rolls on
  the simulated phosphor — what a real unsynced scope does. Fully chromatic.
- **Frame-locked** — `rate = k · fps` only (image rock-stable): what `owb render --wav` and
  today's `owb-plug` banks do. Kept as a "sync to display" switch for video captures.

Implementation note: correlate the scan sample budget with the loop length (`n ≈ fs / rate`
samples per loop) so the shape stays intact across the range; precompute loop-length banks
(like the existing 17 morph levels × 2 frame rates) and band-limited resample between them.
Scan budget too low for a high note is an aliasing limit — clamp `samples ≥` the geometry's
stroke count or document the ceiling.

### 5.2 Velocity, gate, Level
- **Amplitude = deflection = picture size.** `velocity → deflection gain` (the figure grows
  and shrinks physically). Loudness then follows automatically; `inst.gain` (post) is the
  only "volume" knob so the operator can balance without touching the image.
- **Gate**: sound and beam exist while a note is held (`note on` starts, `note off` → D2).
- **Mono legato** first (glide on pitch change `inst.glide`); **poly** = N additive voices
  (each its own note/pitch), the XY outputs sum — overlapping figures superimpose.

### 5.3 Plugin (`owb-instrument`, CLAP via nih-plug)
- Ports: no audio in, stereo out (XY), MIDI in (`MidiConfig::Basic`, notes + CC + bend).
- Params: every `automatable` **signal-class** registry entry as a host param (host
  automation + DAW MIDI learn = "automate anything with MIDI/CC"). **Screen-class parameters
  (CRT look, raster, profile) are never host params of the instrument** — they only drive the
  standalone screen and the plugin's own preview ("the exposed parameters are those that
  change the audio", §4.1). Plugin-internal CC-learn (click knob → wiggle CC) stored in state,
  for hosts whose learn is coarse.
- State: serialized graph/scene + parameter values + options (D4). Presets = saved states.
- Transport: free-running instrument by default (note-driven); optional "follow host transport"
  for frame-locked mode.
- Audio thread: precompiled banks + resample, zero alloc/lock/log; `Sample-accurate automation`
  where needed for scene/param switches.

### 5.4 Preview
- Standalone instrument screen: the existing scope view driven by the live renderer.
- Plugin editor window (stage-lite): scope at the preview raster (D9).

## 6. Show surface (VJ)

### 6.1 Show file — `.owb` additions (`[new]`, additive, backwards compatible)
```
"scenes": [ { "name": "intro", "oscillation": "logo", "params": {"look.exposure": 0.6}, "look": "crt", "motion": {...} } ],
"cues":   [ { "oscillation": "logo", "scene": "intro", "length_beats": 16, "transition": {...} } ],
"triggers": [ { "on": {"note": 36}, "action": "goto", "cue": "intro", "quantise": "next_bar" },
              { "on": {"cc": 21, "value": 0.5}, "action": "param", "id": "warp.amount", "quantise": "now" },
              { "on": {"audio": {"kind": "onset", "band": "low", "threshold": 0.6}}, "action": "next", "quantise": "next_bar" } ]
```
- A cue without `scene` behaves exactly as today (its oscillation's own settings).
- A trigger without `quantise` uses the table default (§3.2).
- `format` stays `owb.project/1`; all new keys optional (unknown-key validation grows).

### 6.2 Runtime
`ShowRuntime` (new, wraps `owb-project::Session`): owns clock + trigger table + scene state;
exposes `tick(now) → { frames, audio?, stage snapshot }`; deterministic in dry mode.
`owb project play` / `owb show` drive the same runtime headless (`--dry --clock midi|internal`).

### 6.3 Triggers & sources
- **MIDI**: notes (`note`, velocity), CC thresholds (`cc`, value) `[exists in ControlMap]`.
- **OSC**: `/owb/session/*` verbs `[exists]`; `/owb/scene/<name>`, `/owb/param/<id> <v>` `[new]`.
- **Host automation**: parameter writes from the DAW land in the same registry.
- **Audio tap** (from the music) — see §7.
- **Timeline**: cues advance by length; `looping`, `hold`, `resume` `[exists]`.

### 6.4 Stage output
- **Stage** = full-screen window with the visuals and a one-line HUD (current/next scene,
  beat, quantise, fps); toggle key from the app; can open full-screen on the projector display.
- Output resolution/rate = the preview raster (`preview_resolution`, default 256; pickable up
  to 512/768²) at 60 fps target. Export to video stays the offline Workbench.
- **NDI / Spout / Syphon** — later, behind a flag; stage window now.
- Next scene's plan/plans are precompiled while the current one plays; transitions reuse the
  existing `blend`/`morph` crossfades; a hard cut is never a frame stall.

### 6.5 Performance budget
Target: 60 fps at the chosen stage raster with trigger→picture latency ≤ 1 frame + quantise.
Anything that cannot hold that degrades to a lower raster, not a dropped beat.

## 7. Audio tap — "cue from the audio" (`[new]`, `owb-react`)

Listens to the music and turns it into triggers/modulations:
- features: broadband level, low/mid/high band energies, spectral flux / onset, tempo+beat phase
  estimate;
- outputs: `onset(threshold, band)`, `level band → param value` (modulator source), `beat/phase`;
- **deterministic WAV replay**: the same extractor runs over a WAV file offline, so a
  performance can be replayed bit-identically in tests ("replay matches live" — the parity
  criterion already recorded for this layer). Live input runs on the tap thread only.
- The tap is the *fourth* cue source; host transport + MIDI cover most cases earlier.
- **Real-time invariant (decided 2026-12-26)**: visuals never slow the audio. The audio
  callback only copies samples (pass-through or the instrument's own voice) and pushes a
  copy into a lock-free SPSC ring; the visual thread (analyse + show + render) runs at its
  own pace and drops frames when behind. No lock, wait, allocation or render call on the
  audio path — the audio must stay playable like an instrument.

## 8. DAW integration

| | `owb-instrument` (CLAP instrument) | `owb-show` (CLAP visual plugin) |
|---|---|---|
| Audio in | none | stereo tap (music bus) — analyzed, not processed |
| Audio out | stereo XY (the sound) | **bit-identical pass-through** (audio in → audio out); audio thread never waits on visuals |
| MIDI in | notes/CC/bend (playable) | notes/CC (triggers) |
| Sync | own note clock; optional host transport ("follow host") | host transport (beat/tempo/playing) = the Show clock |
| Params (host) | **signal-class ⌃ automatable** (continuous + stepped discrete like `motion.preset`); Scene-state structure excluded | **transport/scene verbs only**: stepped `show.scene` + momentary `show.next`/`prev`/`go`/`hold`/`resume`; everything else via triggers/MIDI/OSC |
| Editor | scope preview (D9) | the **Stage** window |
| State | scene graph + params (D4) | `.owb` show + tap settings |

Both are thin shells over the same crates; two plugin entry points because a CLAP binary
exports one plugin (`owb-plug` today → reworked as the instrument; new `owb-show-plug` crate).

**Superseded (draft, 2026-12-27)** — the host-facing identity is *one* plugin: a show contains
multiple generators and the generator parameters stay live in both modes. See
[`plugin-design.md`](plugin-design.md): one `com.owb.owb`, `mode = instrument | show`, and the
mixer as a generator-level setting. The split above was a `nih_export_clap!` (one id per
cdylib) limitation, not a design decision.

## 9. Crate / file plan

- `owb-graph` — `[exists]`: registry built-in modules (`text`, `fit`, `transform`, `resample`,
  `merge`, `morph`, `scan`, `import-*`, `warp-*`, `hatch`, `select-group`, `reflect`).
  **Add**: `project`/camera node (§4.2), full 3D `transform` params, `morph.t` as a registry
  param with oscillation-local `morph` target (§4.3).
- `owb-geom` — `[exists]`: `transform` (3D affine + Rodrigues), `project` (Camera ortho/persp),
  `warp` (bend/twist/taper/spherize over X|Y|Z), `morph` (MorphPlan, 3D point lerp, 2D
  Procrustes). **Add**: optional 3D Procrustes (D18); no other new math needed for §4.2.
- `owb-control` — `[exists]`: `MidiMsg`, `ControlMap`, `osc` (`/owb/*` to events), `OscListener`,
  `MidirSource`, `MidiClockFollower`, `LocalTransport`, `EventQueue`, `ControlTrack`,
  `CueSheet`/`CuePlayer`, `modulate`. **Add**: `osc` paths for scene/param; `Trigger { on: Audio }`.
- `owb-project` — `[exists]`: `Project`, `ProjectEngine`, `Session` (internal/MIDI clocks,
  quantise, next/prev/goto/hold/resume, `on_midi`, `on_osc`, `frame_now`, `position`).
  **Add**: `Scene`, scene/param/audio triggers, `ShowRuntime`, host-clock variant;
  `Oscillation.morph` block + `morph.t` evaluation/sweep (§4.3).
- **`owb-params` `[new]`** — the registry (§4) + CC-learn map + precedence; consumed by GUI,
  both plugins, session runtime. (Could start inside `owb-graph` and split later.)
- **`owb-react` `[new]`** — audio tap (§7), offline + live.
- `owb-audio` — `[exists]`: `CpalSink`, `CpalSink` ring, `OutputChain`, `AudioSink`/`NullSink`,
  `crossfade`.
- `owb-plug` — `[exists]` prototype → **rework**: MIDI in, registry params, state, pitch (§5),
  CC-learn, preview.
- **`owb-show-plug` `[new]`** — the visual plugin (§8).
- `app/` (Tauri GUI) — **trim** to Rack / Timeline / Stage (§1); live strip lives on Timeline
  with one visible "Go live" control (advanced expander keeps clock/MIDI/OSC/device/dry).
- `crates/owb-cli` — `owb project play` becomes the headless show runner; add
  `--triggers <file> --tap <wav>` and scene verbs.

## 10. Testing & parity

- **Dry/replay parity**: any live run must be reproducible from a scripted input log
  (MIDI/CC/OSC/trigger events + tap WAV): the existing pattern (`--dry`, `ControlTrack`)
  extends to shows; a test asserts live path == replay path frame-for-frame.
- **Registry tests**: every param is addressable by id from all consumers; every param has
  range/default/unit/**class**; `automatable` only on signal entries; scene capture/recall
  round-trips.
- **Signal/screen split (§4.1)**: (a) two renders differing only in screen-class params →
  byte-identical WAV, different PNG; (b) the instrument's host parameter list == registry
  `class=signal ∧ automatable` (no screen id); (c) a `param` trigger or CC on a screen id is
  refused at validation when the target is the instrument.
- **3D signal stack (§4.2)**: identity camera (`ortho`, `ortho_h = 1`) + neutral transform +
  no project node renders **byte-identical** to today (golden); `xform.rz` equals the legacy
  `rot_deg`; `Rz·Ry·Rx` order pinned; `rotate_axis(z, θ)` == 2D rotation; a z=0 shape rotated
  about X collapses to a line as predicted; a 3D import (cube edges) with two camera yaws
  gives different, deterministic WAVs; `xform.sz` under ortho leaves the WAV identical
  (allowed — signal class may be neutral); near-plane dropout is deterministic and leaves no
  NaN samples.
- **Oscillation morph (§4.3)**: `morph.t = 0` renders byte-identically to the same
  `.osc`/cue without a `morph` block; `morph.t = 1` equals the `target` geometry (endpoint
  contract of `MorphPlan`); a `sweep` is frame-deterministic; `morph.t` appears in the
  instrument host param list and is CC-assignable; files without `morph` round-trip and
  render unchanged; cross-cue `TransitionKind::Morph` goldens unchanged.
- **Instrument**: note→rate formula; keytrack gain; velocity=deflection; mono/poly; block-size
  invariance (same output at 64/128/512 sample blocks); no-alloc in `process` (existing test
  style); CC-learn binds/unbinds.
- **Show**: quantise semantics (Now/NextBeat/NextBar), scene launch at bar line, trigger table
  from `.owb`, backwards compat: a `.owb` without scenes/triggers renders byte-identical to
  today (golden).
- **Tap**: WAV replay determinism; onset timing within a tolerance.
- **CI stays device-free** (no audio/MIDI hardware; dry paths only; windows + linux app jobs).
- Hardware-only acceptance (audible WASAPI/ALSA output, a real DAW host, a real controller) is
  tracked separately and blocks only the release, as for #31.

## 11. Delivery order (D11)

| Stage | Content | Exit criterion |
|---|---|---|
| Param registry | `owb-params` + GUI Rack driven by it + CC-learn map | Rack renders from the registry; a CC bound to a knob moves the picture identically to dragging it; existing panels unchanged in effect |
| Show model | `Scene`, scene/param triggers, `ShowRuntime`, headless `owb show --dry --clock midi\|internal`, `.owb` additions + goldens | A scripted `.owb` show plays a 3-scene sequence with quantised launches, live == replay byte-identical |
| 3D geometry, motion, morph | §4.2–4.2.1, §4.3: graph `project` node, full 3D `transform` params, 3D `motion` presets over param tracks (rotate XYZ/tumble/spin/orbit/mirror), `Oscillation.morph` + `morph.t` + sweep, `--param` overrides | Identity camera + `motion` off byte-identical; 3D rotations/camera/animation (`spin_x`, `tumble`, mirror) change the WAV deterministically; legacy sway/spin/pulse unchanged; a single-oscillation morph sweeps `t=0→1` on one `.osc`/cue; `morph.t` in host params |
| Stage view + UI trim | Three surfaces, diagnostics behind a toggle | Stage full-screen at 60 fps preview; Rack/Timeline carry only their spines; docs/gui.md updated |
| Instrument | Instrument rework (`owb-plug`): MIDI notes → pitch/velocity, registry params, state, pitch modes | In a CLAP host: playing notes changes pitch and figure size; automation of any registry param; state round-trips |
| Show plugin | `owb-show` plugin (host transport + MIDI + editor = Stage) | In a DAW: the show follows host beat/tempo, MIDI triggers switch scenes on the bar line |
| Audio tap | `owb-react`: audio triggers + tap params/modulators + WAV replay | A WAV of music drives the show identically live and replayed; onset/energy rules documented |
| Editor preview | Plugin editor preview for the instrument + NDI/Spout decision | scope visible in the DAW; output path chosen |

## 12. Decisions — all DECIDED (2026-12-26)

| # | Question | Options | Recommendation | Status |
|---|---|---|---|---|
| D1 | Pitch model | free rate (drifting phase) / frame-locked only | free rate, `sync to display` switch as option | **DECIDED** |
| D2 | Note-off | silence (gate) / freeze last pitch while held / free-run | gate to silence; hold = freeze the figure | **DECIDED** |
| D3 | Polyphony | mono first / poly additive | mono legato first, poly in a follow-up | **DECIDED** |
| D4 | Instrument state | embed graph JSON + params / file path reference | embed (relocatable, presets self-contained) | **DECIDED** |
| D5 | "Cue from the audio" | host transport / MIDI from tracks / audio analysis | all three, phased: host transport, then audio analysis | **DECIDED** |
| D6 | `owb-show` audio output | none (tap only) / pass-through | none (the music is the DAW's) | **DECIDED** |
| D7 | Stage output | full-screen window / NDI-Spout now | window now, NDI/Spout later | **DECIDED** |
| D8 | Plugin packaging | two plugins (instrument, show) / one combined | two entry points, shared crates | **DECIDED** |
| D9 | Instrument editor preview | in the instrument pass / later | later (scope window standalone first) | **DECIDED** |
| D10 | Naming | Cue = timeline row, Scene = named state, Trigger = event rule | as in §2 | **DECIDED** |
| D11 | Order | the order of §11 / by priority | headless core and show model first, then UI trim, then plugins | **DECIDED** |
| D12 | Where scenes live | inside `.owb` only / also standalone `.owbscene` files | inside `.owb` (single file per show) | **DECIDED** |
| D13 | Simulated scope front-end (`profile`: coupling, skew, bandwidth, noise) in the audio path? | screen-only (simulated scope) / also applied to audio out | screen-only — WAV/CLAP audio is the raw scanned XY; `profile` stays in `owb-sim::analog` | **DECIDED** |
| D14 | Screen params in the instrument plugin | never host params (editor/standalone only) / exposed as host params | never host params — the rule of §4.1; editor may show them as local preview controls | **DECIDED** |
| D15 | Z / blanking | `blanking` stays screen-only while audio is L/R / a Z output channel later | screen-only today; reclassify if a Z channel ships | **DECIDED** |
| D16 | Camera parameterization (§4.2) | orbit `yaw/pitch/dist/fov` (automation-friendly) / explicit `eye/target/up` vectors | orbit expose as params, raw vectors kept in the graph node/Advanced | **DECIDED** |
| D17 | Single-oscillation morph target (§4.3) | `variant` (same source + B-side transform set) / other oscillation by name / stored shape snapshot | `variant` default, `oscillation` supported, `shape` later | **DECIDED** |
| D18 | Morph alignment in 3D | lift Procrustes to 3D similarity / keep 2D Procrustes + linear z | 3D similarity (the shapes are 3D now) | **DECIDED** |
| D19 | Morph motion default | static `t` + opt-in `sweep` / sweep on by default across a cue | static `t` default; `sweep` opt-in | **DECIDED** |
| D20 | Animation model (§4.2.1) | presets over generic param tracks (keyframes/LFO, reusing `owb-control::modulate`) / hard-coded motion modes extended per axis | presets now, tracks underneath and exposed as `custom` later | **DECIDED** |
| D21 | Custom animation tracks in this pass? | yes (UI for track list) / later (presets only; `custom` accepted in file but not edited) | accept in `.osc` form, no editor until after the instrument pass | **DECIDED** |
| D22 | Mirror representation (§4.2.1) | signed scale (`sx < 0`) / explicit `xform.mirror_x/y/z` flags | signed scale — no extra params, mirror = negative scale; through-0 collapse is the honest edge-on | **DECIDED** |

**Answers recorded in the 2026-12-26 Q&A** (beyond the recommendation text above):
- D16 — registry exposes orbit camera params (`cam.yaw/pitch/dist/fov/ortho_h`); raw
  `eye/target/up` live only in the `project` node and the developer drawer's Advanced block.
- D17 — `variant` is the default target; `oscillation` by name supported; `shape` later.
- D20/D21 — presets are bundles over generic tracks (keyframes/LFO/envelope); `custom` is
  accepted in files but there is no track editor in this pass.
- Discrete signal selectors (`motion.preset`) are **stepped host params**; Scene-state
  structure (source content, `morph.target`, `morph.mode`, camera raw vectors) is never a host
  param.
- Precedence: host automation/CC takes over its target param while active; the scene's
  animation track resumes on release.
- `owb-show` audio is a **bit-identical pass-through** and the visual side can never slow or
  block the audio path (§7 real-time invariant).
- `owb-show` host params are limited to `show.scene` (stepped) and the momentary verbs
  `show.next`, `show.prev`, `show.go`, `show.hold`, `show.resume`.
- Implementation scope: the whole live program — registry, show model, 3D/motion/morph, the
  three-surface UI, the instrument, the show plugin, the audio tap and the editor preview core.

## 13. Non-goals

- A DAW or MIDI sequencer; Ableton Link backend (deferred #40); NLE/video editor; host plugin
  *hosting* inside this app; Windows VST3 (CLAP only until a host requires it); replacing the
  offline render path with the live one (they share the core but keep separate entry points).
