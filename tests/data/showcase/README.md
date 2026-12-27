# Showcase project — `cold-start-showcase.owb`

A realistic 9-cue, 68-beat (34 s @ 120 bpm) setlist used for end-to-end profiling of the
project layer, CLI and GUI. It is self-contained apart from the asset files in `assets/`
(import nodes store paths; run from the repository root so the relative paths resolve).

```sh
owb project render tests/data/showcase/showcase.owb --wav /tmp/show.wav
owb project render tests/data/showcase/showcase.owb --out /tmp/frame.png --beat 14 --res 512
owb project render tests/data/showcase/showcase.owb --video /tmp/show.mp4 --res 256
owb project play tests/data/showcase/showcase.owb --dry --frames 240
owb convert tests/data/showcase/assets/logo.svg --out /tmp/logo.png --wav /tmp/logo.wav
```

Project settings: `resolution: 1600` samples/frame at 96 kHz (60 fps), `preview_resolution: 256`,
`bpm: 120`, `meter: [4, 4]`, `clock: internal`, `loop: true`.

## Cues

| # | cue / oscillation | beats | transition | source → pipeline | profile | motion |
|---:|---|---:|---|---|---|---|
| 0 | `boot-title` | 4 | cut | text "SIGNAL / OWB" → reflect → fit → xform → scan | ideal-dc | sway (4 beats, 0.12) |
| 1 | `badge` | 8 | blend 2, in_out | SVG `logo.svg` → fit → **select-group 1** → **warp-twist** → xform → scan | tek-2205-like | spin (8 beats) |
| 2 | `blueprint` | 8 | morph 4, linear | DXF `board.dxf` → fit → **select-group 1** (OUTLINE) → **resample** → **warp-taper** → xform → scan (time-weight) | ac-soundcard-15.9hz | off |
| 3 | `machining` | 8 | blend 2, in | G-code `toolpath.gcode` → fit → **select-group 1** (2nd tool) → **warp-bend** → xform → scan (time-weight, blank 4) | vectrex-like | off |
| 4 | `crystal` | 8 | morph 2, out | OBJ `gem.obj` → fit → **warp-spherize** → xform → scan (uniform, hard jump) | dso-xy-like | spin (6 beats) |
| 5 | `raster-scan` | 8 | cut | PNG `wave.png` + text "OSC" → reflect → two fits → **merge** → xform → scan | ideal-dc | pulse (3 beats, 0.18) |
| 6 | `waypoints` | 8 | blend 4, out | CSV `path.csv` → fit → **resample** → **warp-twist (Y)** → xform → scan | ac-soundcard-15.9hz | sway (2 beats, phase .25) |
| 7 | `morph-lab` | 8 | morph 4, in_out | text "OWB" → reflect + SVG triangle (select-group 2) → **morph** node (t=0.5, Auto) → xform → scan | tek-2205-like | off |
| 8 | `hatch-plate` | 8 | blend 2, linear | SVG `plate.svg` → fit → **hatch** (0.08, 35°) → xform → scan (uniform) | dso-xy-like | pulse (4 beats, 0.12) |

Triggers (all actions, both note and CC):
`note 60 → next`, `note 59 → prev`, `cc 21 → goto cue 0`, `cc 22 → goto cue "crystal"`,
`note 61 → hold`, `note 62 → resume`.

Tube looks vary per oscillation across exposure 2.4–4.2, bloom 0.15–0.50, halo 0.03–0.10,
slow_frac 0.01–0.06 and slow_tau 20–80 ms (so `CrtTables` reuse/invalidations are exercised).

## Feature coverage (all built-in graph modules)

- Source importers: `text`, `import-svg`, `import-dxf`, `import-gcode`, `import-mesh` (OBJ),
  `import-raster` (PNG), `import-csv`.
- Geometry / graph: `fit`, `transform`, `resample`, `merge`, `morph`, `warp-bend`,
  `warp-twist`, `warp-taper`, `warp-spherize`, `hatch`, `select-group`, `scan`
  (orders solve/preserve; allocations length/time-weight/uniform; blanking z-blank/hard-jump;
  blank samples 2/3/4).
- Profiles: `ideal-dc`, `ac-soundcard-15.9hz`, `tek-2205-like`, `vectrex-like`, `dso-xy-like`.
- Motion modes: `sway`, `spin`, `pulse`, `off`.
- Project: 3 transition kinds (`cut`, `blend`, `morph`), all 4 eases
  (`linear`, `in`, `out`, `in_out`), loop on, all 6 trigger actions (note + cc).

## Assets

| file | importer | content |
|---|---|---|
| `assets/logo.svg` | SVG | three top-level elements (circle ring, sine path, triangle) → groups 0/1/2 |
| `assets/plate.svg` | SVG | rounded rect + circle (closed shapes for `hatch`) |
| `assets/board.dxf` | DXF | 2 layers (`HOLES` group 0, `OUTLINE` group 1): 4 lines, 3 circles, 1 arc |
| `assets/toolpath.gcode` | G-code | two tools (`M6 T1`/`M6 T2`), G0/G1/G2/G3 arcs, F600/F1200 feeds |
| `assets/gem.obj` | OBJ mesh | octagonal bipyramid (16 triangular faces → feature-edge wireframe) |
| `assets/wave.png` | raster | 320×200 white-on-black sine stroke + circle ring |
| `assets/path.csv` | CSV | 4-petal flower waypoint polyline, 81 points, feed 600 |
| `assets/title.txt` | text (convert) | `OWB` for `owb convert` |

## Known rough edges exposed by this fixture

- **`owb project render --video/--out`** uses the first cue's profile and `CrtLook::default()`;
  per-oscillation `profile`/`look` values are not applied by the CLI renderer (the engine
  stores them; only `--out`/`--video` build one simulator).
