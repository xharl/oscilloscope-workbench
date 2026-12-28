# OWB Showcase

The flagship demo project for the Oscilloscope Workbench: a 17-cue timeline that
leans on every importer, graph module, warp, profile, motion preset, transition,
mixer law and trigger kind the software ships — rendered from a handful of small,
deterministic assets that live in [`assets/`](assets/).

| | |
|---|---|
| Project | `owb-showcase.owb` (format `owb.project/1`) |
| Tempo / meter | 112 bpm, 4/4, internal clock, loop on |
| Length | 292 beats — 2:36 — 9,386 frames of 1,600 samples at 60 fps (96 kHz) |
| Contents | 17 oscillations · 15 scenes · 17 cues · 14 triggers |
| Assets | 1 SVG emblem, 1 SVG plate, 1 DXF frame, 1 G-code spiral, 1 CSV rose, 1 PNG raster, 1 OBJ icosahedron, 1 stereo WAV bed (8 s) |
| Render profiles used | `tek-2205-like`, `dso-xy-like`, `ac-soundcard-15.9hz`, `vectrex-like`, `ideal-dc` |

Everything is authored by the project itself: the text files are readable plain
text, the PNG and the WAV are generated numerically (see the asset list below).
There is no third-party media in this directory.

## Quick start

```sh
# one frame at the middle of any beat (the beat is in project time)
owb project render examples/owb-showcase/owb-showcase.owb --out beat-72.png --beat 72 --res 1024

# the whole timeline as a 24-bit stereo WAV (L = X, R = Y): 90 MB, ~30 s on a laptop
owb project render examples/owb-showcase/owb-showcase.owb --wav showcase.wav --fs 96000

# the whole timeline as video (needs ffmpeg on PATH)
owb project render examples/owb-showcase/owb-showcase.owb --video showcase.mp4 --res 1024

# the headless show runtime: scenes, triggers and the JSONL control log
owb show examples/owb-showcase/owb-showcase.owb --dry --control show.jsonl
owb show examples/owb-showcase/owb-showcase.owb --dry --events examples/owb-showcase/events.txt --control show.jsonl --length 12

# a device-free dry run of the live timeline (see `owb project play --help` first)
owb project play examples/owb-showcase/owb-showcase.owb --dry --seconds 10
```

Paths in the document are document-relative, so the project opens from any
working directory.

## The cues

`start` is in beats from the top of the timeline.

| # | beats | oscillation | scene | transition |
|---|---|---|---|---|
| 1 | 0–8 | `boot-title` | `sway-intro` | cut |
| 2 | 8–28 | `superformula` | `spin-y-prism` | blend 2, in_out |
| 3 | 28–44 | `lissajous` | `wobble-lissajous` | morph 4, linear |
| 4 | 44–64 | `harmonograph` | `pulse-harmono` | blend 2, in |
| 5 | 64–80 | `monogram` | `spin-z-monogram` | morph 2, out |
| 6 | 80–96 | `blueprint` | `tumble-blueprint` | blend 4, linear |
| 7 | 96–116 | `toolpath` | — | cut |
| 8 | 116–136 | `sculpture` | `orbit-sculpture` | morph 4, out |
| 9 | 136–152 | `raster-bloom` | `quiet-raster` | blend 2, in_out |
| 10 | 152–172 | `waypoints` | `off-waypoints` | cut |
| 11 | 172–188 | `hatch-plate` | `flip-y-plate` | morph 2, in_out |
| 12 | 188–208 | `duet` | `custom-duet` | blend 2, out |
| 13 | 208–224 | `camera-drift` | `spin-x-lab` | morph 4, in_out |
| 14 | 224–240 | `bed-groove` | `roll-groove` | blend 2, in |
| 15 | 240–260 | `bed-cross` | `flip-x-cross` | morph 2, linear |
| 16 | 260–268 | `muted` | — | cut |
| 17 | 268–292 | `finale` | `bob-finale` | morph 4, in_out |

Cues 7, 10 and 16 carry no scene: they show the oscillation exactly as its own
`motion` and `look` blocks define it, and cue 16 shows the mixer's `mute` rule
(bit-exact silence for the body of the cue; the incoming morph overlaps its
last beats as usual).

## What each surface of the format is exercised by

- **Importers** — `text` (Hershey titles), `import-svg` (`emblem.svg`,
  `plate.svg`), `import-dxf` (`frame.dxf`, OUTLINE layer), `import-gcode`
  (`spiral.gcode`, two tools), `import-csv` (`constellation.csv`),
  `import-mesh` (`star.obj` icosahedron), `import-raster` (`nebula.png`), and
  `import-parametric` (`superformula`, `lissajous`, `harmonograph` specs).
- **Graph modules** — `reflect`, `fit`, `select-group` (groups 2 of the
  emblem), `resample`, `hatch` (30° and 45°), `merge`, `morph` (the graph's own
  two-input morph), `warp-bend` (x and y), `warp-twist` (y and z), `warp-taper`,
  `warp-spherize`, `transform` (with 3D rotate and shear), `project`
  (orthographic and perspective), `scan` (solve and preserve orders, all three
  allocations, blanking and blank samples).
- **Profiles** — all five: `tek-2205-like`, `dso-xy-like`,
  `ac-soundcard-15.9hz`, `vectrex-like`, `ideal-dc`.
- **Motion** — the oscillation-level `motion` block (`off`/`sway`/`spin`/
  `pulse`) and, through the 15 scenes, all 14 registry motion presets in order:
  `off`, `sway`, `spin_x`, `spin_y`, `spin_z`, `tumble`, `orbit`, `bob`,
  `pulse`, `roll`, `flip_x`, `flip_y`, `wobble`, `custom` (`motion.preset`
  0–13). Scene `params` also move `fit.margin`, `warp.amount`, `morph.t`,
  `motion.amp`, `motion.period_beats`.
- **Transitions** — every kind (`cut`, `blend`, `morph`) and every ease
  (`linear`, `in`, `out`, `in_out`).
- **Look** — the project-level `look` blocks and scene `look` overrides span
  exposure 2.6–4.0, bloom, halo and the slow-trace pair.
- **Mixer** — `bed-groove` (`smooth`, xfade 0.35, B at −2.5 dB), `bed-cross`
  (`equal_power`, xfade 0.75, A at −3 dB), `muted` (`linear`, `mute: true`) —
  all against `assets/bed.wav`, so all three laws and the mute rule render.
- **MIDI CC bindings** — `boot-title` (CC 1, 2, 3 → `fit.margin`, `xform.rz`,
  `motion.amp`), `superformula` (CC 10, 11 → `fit.margin`, `warp.amount`),
  `bed-groove` (CC 74, 71 → `mix.xfade`, `mix.gain_b`). None touches the
  reserved 20–23.
- **Triggers** — notes 59/60 (`prev`/`next`), 61/62 (`hold`/`resume`), 64
  (`scene` with a quantise), 65 (`goto` a cue index); CC 24 (goto cue 0,
  `next_bar`), CC 25 with a value gate (goto by oscillation name), CC 26
  (`param` value `look.exposure`), CC 27 (`param` range with a curve on
  `motion.amp`); OSC `/owb/session/next` and `/owb/session/scene`; the audio tap
  with `onset` on the low band and `level` on the high band.

## Assets

| File | What it is |
|---|---|
| `assets/emblem.svg` | 6 elements (2 rings, 2 triangles, a diamond, a crosshair) — groups 0–5 |
| `assets/plate.svg` | a rounded plate, four mounting holes and a slot |
| `assets/frame.dxf` | ASCII DXF: OUTLINE layer (4 lines, a chamfered polyline, 2 diagonals), HOLES layer (2 circles, 2 arcs) |
| `assets/spiral.gcode` | a square spiral pocket (T1) and a five-pointed star (T2), `G1`/`G0`/`M6` |
| `assets/constellation.csv` | 160 waypoints of a five-petal rose (`x,y,z,feed`) |
| `assets/nebula.png` | 256×256 8-bit grayscale rings and a disc, thresholded by `import-raster` |
| `assets/star.obj` | a regular icosahedron: 12 `v`, 20 `f` |
| `assets/bed.wav` | 8 s, 48 kHz, stereo 16-bit: a 120 bpm kick, a deterministic snare and an A-major pad |

`events.txt` is a five-line note script (`<beat> <note>`) for `owb show --events`:
it fires the scene launch (note 64), `next` (60), `goto` cue 16 (65), `hold` (61)
and `resume` (62), and the control log records all five rows.

To regenerate the document from the asset files you only need the files in
this directory — the document is plain JSON.
