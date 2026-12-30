# Performance baseline — Windows host, 2026-12-25

Per-feature measurements of the whole workbench (importers, geometry, scanner, DSP, graph,
control, audio, simulator/CRT, project engine, CLI, Tauri GUI) on a Windows host, taken with a
five-tool stack (criterion, hyperfine, samply/ETW, dhat, WebView2 CDP).

Host: **Intel Core i7-10875H** (8 cores / 16 threads, 2.3 GHz base), 31.7 GB RAM, Windows 11 Pro
10.0.26300, rustc 1.101.0, `--release` defaults (`lto = "thin"`, `codegen-units = 1`).
Tree: branch `fix/wasapi-first-callback-wait` @ `15547ab` + this harness (`perf/`), plus a
`[profile.profiling]` (`inherits = "release"`, `debug = true`) in the root and `app/src-tauri`
manifests.

Everything here was measured on this host in one session; the raw outputs were written to
`perf/results/` (git-ignored — regenerate them with `perf/README.md`).

## Tooling

| Layer | Tool | Where the numbers are |
|---|---|---|
| per-function micro-costs | **criterion 0.8** (side workspace `perf/`) | `perf/benches/{features,sim,project}.rs` → `perf/results/criterion_summary.{md,json}` (82 benchmarks) |
| CLI wall-clock | **hyperfine 2.0** | `perf/cli_matrix.sh` → `perf/results/cli/*.json`, `cli_summary.md` (20 commands, 1 warm-up + 5 runs) |
| CPU samples + stacks | **samply 0.13.1** (ETW `xperf`, elevated) | `perf/results/samply/*.json.gz`, symbolised with dbghelp → `symbols.json`, `samply_summary.json` |
| heap | **dhat 0.3** | `perf/examples/dhat_smoke.rs` → `perf/dhat-heap.json`, `dhat_summary.md` |
| GUI backend + front end | **WebView2 CDP** (`Performance.getMetrics`, `Profiler`, `Tracing`) + `OWB_GUI_PROFILE_LOG` JSONL | `perf/gui_profile.py` → `perf/results/gui/gui_profile.json`, `*.json.gz` |
| Windows Performance Toolkit | ADK `xperf.exe` / `wpa.exe` installed (`C:\Program Files (x86)\Windows Kits\10\Windows Performance Toolkit`) | not needed in the end — samply drives the same ETW provider and returns stacks |

Reproduce: see `perf/README.md`.

**Caveats.** The criterion run overlapped with the samply recordings on the same machine, so its
CV column reaches 26 % on some rows (median is shown everywhere; treat sub-µs rows as ±10–25 %).
The GUI profile was taken with the app in its default 512² scope look; from step 08 onward the
look is `oracle` (see the note on that table). "Weights" in the samply tables are sample counts at
1 kHz (≈ ms of CPU time **summed over all threads**), so totals exceed wall-clock on
multi-threaded paths. All numbers are this host's; they are not comparable 1:1 with the
i5-4570T figures of `docs/perf-profile.md`.

---

## 1. Criterion microbenchmarks (median, cv in the JSON)

### Importers (`import/*`)

| benchmark | median | | benchmark | median |
|---|---:|---|---|---:|
| `text_hershey_OWB` | 1.73 µs | | `svg_logo` | 67.2 µs |
| `gcode_toolpath` | 13.9 µs | | `dxf_board` | 164.1 µs |
| `mesh_obj_gem` | 20.8 µs | | `raster_wave_png` | 880.4 µs |
| `csv_path` | 29.1 µs | | `parametric_lissajous_400` | 9.2 µs |
| `parametric_harmonograph_800` | 47.9 µs | | `parametric_superformula_600` | 74.6 µs |

### Geometry (`geom/*`)

| benchmark | median | | benchmark | median |
|---|---:|---|---|---:|
| `select_by_group` | 1.07 µs | | `warp_bend` | 21.0 µs |
| `transform_rotate` | 2.39 µs | | `warp_twist` | 18.0 µs |
| `warp_spherize` | 3.04 µs | | `warp_taper` | 7.20 µs |
| `fit` | 4.01 µs | | `warp_polar_unwrap` | 11.3 µs |
| `project_ortho` | 4.74 µs | | `warp_noise` | 95.2 µs |
| `morph_eval_0.5` | 5.04 µs | | `chaikin_2` | 12.3 µs |
| `morph_build_auto` | 24.8 µs | | `simplify_rdp` | 45.4 µs |
| `hatch` | 880.2 µs | | `resample_arc_length` | **7.00 ms** |

`resample_arc_length` is the outlier: the benchmark resamples the whole `board.dxf` geometry at a
0.002 step (a very dense output); it is not a per-frame cost. `hatch` and `warp_noise` are the next
heaviest geometry ops (≈0.9 ms and 0.1 ms).

### Scanner (`scan/*`)

| benchmark | median | | benchmark | median |
|---|---:|---|---|---:|
| `allocate_1600` | 0.75 µs | | `scan_frame_1600` | 16.8 µs |
| `order_solve` | 1.33 µs | | `probe_seam` | 20.9 µs |
| `measure_metrics` | 10.4 µs | | `slew_limit` | 23.7 µs |

### DSP / graph / control / audio

| benchmark | median | | benchmark | median |
|---|---:|---|---|---:|
| `graph/from_json_compile` | 6.60 µs | | `dsp/biquad_lowpass_1600` | 4.96 µs |
| `graph/eval_frame_text_scan` | 16.8 µs | | `dsp/dcblock_1600` | 3.33 µs |
| `control/osc_encode` | 274 ns | | `dsp/delay` | 1.78 µs |
| `control/osc_decode` | 230 ns | | `dsp/gain` | 0.98 µs |
| `control/midi_parse_bytes_64` | 638 ns | | `dsp/limit` | 1.55 µs |
| `control/keyframes_at` | 7 ns | | `dsp/rotate` | 14.8 µs |
| `control/envelope_at` | ~0 ns | | `dsp/sum_two_frames` | 0.93 µs |
| `audio/output_chain_process` | 2.89 µs | | `audio/crossfade` | 1.46 µs |
| `audio/frame_ring_push_pop` | 0.29 µs | | | |

### Simulator and CRT (`sim/*`)

| benchmark | 256² | 512² | 1024² |
|---|---:|---:|---:|
| `render_gray_frame` (`ScopeSim::render`, oracle path) | 1.59 ms | 4.28 ms | 12.80 ms |
| `render_oneshot` (`CrtLook::render`, rebuilds the tables) | 5.56 ms | 18.52 ms | 53.11 ms |
| `tables_build` (`CrtTables::build`) | 1.95 ms | 6.83 ms | 24.64 ms |
| `render_with_tables` (`CrtLook::render_with`) | 3.57 ms | 9.89 ms | 28.35 ms |
| `render_rgb_frame` (`ScopeSim::render_rgb`, whole frame) | 6.72 ms | 22.42 ms | 61.89 ms |

- **Rebuilding `CrtTables` costs 35 % (256²) / 37 % (512²) / 46 % (1024²) of a one-shot
  `CrtLook::render`**; the cached path is **1.87× faster** at 512² and 1024² (18.5 → 9.9 ms and
  53.1 → 28.4 ms).
- The whole `ScopeSim::render_rgb` frame is 1.34× the 60 fps budget at 512² (22.4 ms vs 16.7 ms)
  and 3.7× over at 1024² (61.9 ms).
- The five scope profiles (ideal-dc, ac-soundcard-15.9hz, tek-2205-like, vectrex-like, dso-xy-like)
  cost the same **12.4–12.7 ms** at 1024² (the preset resolution) on the grayscale path — the
  profile choice does not move the render cost.
- Stages: `AnalogChain::process` is 9.2 µs per 1600-sample frame (negligible); **`Beam::process_gated`
  is 5.87 ms at 1024²** — the difference `render_rgb_frame − render_oneshot` at 1024² is 8.8 ms, so
  beam deposit is second only to the composite itself.

### Project engine (`project/*`, the 9-cue showcase)

| benchmark | median | | benchmark | median |
|---|---:|---|---|---:|
| `parse_showcase_owb` | 184.7 µs | | `frame_at/cue4_morph_out` | 22.6 µs |
| `engine_new_showcase` | 5.63 ms | | `frame_at/cue5_cut` | 30.4 µs |
| `frame_at/cue0_text_steady` | 66.4 µs | | `frame_at/cue6_blend_out` | 89.9 µs |
| `frame_at/cue1_blend_in` | 94.0 µs | | `frame_at/cue7_morph_in_out` | **479.7 µs** |
| `frame_at/cue2_morph_linear` | 132.1 µs | | `frame_at/cue8_blend_linear` | 236.3 µs |
| `frame_at/cue3_blend_in` | 23.3 µs | | | |

Morphing cues cost 4–10× a steady cue: `cue7` 480 µs, `cue8` 236 µs, `cue2` 132 µs vs 23–66 µs.
`engine_new_showcase` (5.6 ms) is the one-time cost of compiling the nine oscillations (imports
included; cv 40 % because of file caching).

---

## 2. CLI wall-clock (hyperfine, 5 runs each, mean ± σ)

| command | mean | σ | | command | mean | σ |
|---|---:|---:|---|---|---:|---:|
| `selftest` | 21.5 ms | 2.4 | | `osc_render` | 90.4 ms | 3.7 |
| `play_list_devices` | 26.9 ms | 1.7 | | `convert_svg` | 119.5 ms | 2.7 |
| `sim_oracle` | 50.9 ms | 2.3 | | `bench_cmd` | 124.4 ms | 3.7 |
| `render_text_oracle` | 59.7 ms | 1.9 | | `sim` | 149.7 ms | 1.0 |
| `project_render_png` | 66.5 ms | 2.6 | | `render_text` | 154.8 ms | 7.1 |
| `project_play_dry` | 69.4 ms | 13.3 | | `run_graph` | 198.5 ms | 6.6 |
| `convert_svg_512` | 76.7 ms | 2.8 | | `project_render_wav` | 247.0 ms | 4.8 |
| `convert_gcode` | 82.9 ms | 0.5 | | `render_text_frames10` | 395.2 ms | 17.8 |
| `convert_obj` | 83.1 ms | 0.8 | | | |
| `convert_csv` | 83.2 ms | 2.6 | | | |
| `convert_raster` | 83.7 ms | 2.1 | | | |
| `convert_dxf` | 87.8 ms | 1.9 | | | |

- Fixed process cost is ~20–27 ms (`selftest`, `play --list-devices`).
- All six `convert` commands land in 83–88 ms: the importer (1.7–880 µs) is noise next to one
  1024² CRT render + PNG encode. `convert_svg` is 119 ms because it also writes the WAV.
- `project_render_wav` (2040 frames, 19.6 MB WAV) is 247 ms → **~0.12 ms/frame** for evaluation +
  analog + beam deposit + WAV, no compositing.
- `render_text` (default 3 frames, one PNG) 155 ms vs `render_text_frames10` 395 ms.

---

## 3. CPU sampling (samply / ETW, 1 kHz, `--profile profiling` binary)

Each profile is the whole process; `weight` is samples (≈ ms CPU summed over threads). Idle waits
of the thread pool (`NtWaitForWorkViaWorkerFactory`, `ZwWaitForAlertByThreadId`) are listed only
to show they are **not** work — everything below them is.

### `render --text HELLO --frames 30` (6926 samples; owb.exe 3678, ntdll 2516, ntoskrnl 392, ucrtbase 265)

| self | function |
|---:|---|
| 596 | `owb_sim::crt::composite_row_tables` [crt.rs:526] |
| 461 | `owb_sim::crt::bloom_add_f32` [crt.rs:699] |
| 399 | `owb_sim::crt::upsample_add::closure$0` [crt.rs:964] |
| 202 | `owb_sim::crt::composite_row_tables` [crt.rs:518] |
| 201 | `owb_sim::beam::blur_pass::closure$0<f64>` [beam.rs:419] |
| 182 | `exp` (libm) |
| 159 | `owb_sim::crt::composite_row_tables` [crt.rs:525] |
| 141 | `owb_sim::crt::composite_row_tables` [crt.rs:515] |
| 121 | `owb_sim::beam::blur_pass::closure$0<f32>` [beam.rs:447] |
| 85 | `owb_sim::crt::impl$3::build::closure$0` [crt.rs:444] (CrtTables::build) |
| 81 | `owb_sim::crt::composite_row_tables` [crt.rs:516] |
| 80 | `owb_sim::crt::blur_f32_cols::closure$0` [crt.rs:792] |
| 74 | `owb_sim::crt::upsample_add::closure$0` [crt.rs:959] |
| 70 | `owb_sim::crt::composite_row_tables` [crt.rs:514] |

**Reading:** `composite_row_tables` (all line variants ≈ 1.25 s of owb.exe's 3.68 s) + bloom
(461 ms) + upsample (473 ms) = the CRT composite; beam `blur_pass` (322 ms) + `exp` (182 ms) = the
beam deposit; `CrtTables::build` (85 ms) is the per-call table rebuild.

### `bench --frames 30` (1061 samples; owb.exe 424)

| self | function |
|---:|---|
| 110 | `owb_sim::beam::blur_pass::closure$0<f64>` [beam.rs:419] |
| 96 | `owb_sim::ScopeSim::render` [lib.rs:92] (tonemap) |
| 62 | `exp` |
| 62 | `owb_sim::beam::blur_pass::closure$0<f32>` [beam.rs:447] |
| 42 | `round` |
| 41 | `owb_sim::beam::Beam::process_gated` [beam.rs:206] |
| 35 | `blur_pass<f64>` [beam.rs:418] |
| 19 | `blur_pass<f32>` [beam.rs:446] |
| 12 | `blur_pass<f64>` [beam.rs:415] |
| 11 | `Beam::process_gated` [beam.rs:159] |

**Reading:** on the grayscale/oracle path the beam deposit (blur passes) and the tonemap are the
cost; the analog chain does not register.

### `convert board.dxf` (379 samples; owb.exe 182)

`CrtTables::build` closure [crt.rs:444] **57** (plus 11/5/4/4 at :422/:439/:432/:421) — i.e. the
table rebuild is the single largest self-time in a one-frame conversion; `composite_row_tables`
18+5+4; `bloom_add_f32` 11; `upsample_add` 10; `round` 9; `png::Writer::write_image_data` 6;
`expf` 6; `exp` 5. The DXF import itself does not appear in the top 20.

### `project render showcase.owb --wav` (567 samples; 2040 frames, 0.37 s wall)

`owb_scan::scan::scan` [scan.rs:63] 26; `hound::write_padded` 26+6; `owb_scan::order::solve` 25;
`owb_geom::morph::resample` 11; `owb::wav::write_wav` 11; `NtWriteFile` 10; `roundf` 9;
`morph::residual_sim` 5; `morph::align` 5; `MorphPlan::eval` 4.

**Reading:** with no compositing, the project engine's bill is the scanner (`scan` + `order::solve`
≈ 51 ms of samples) and the WAV writer (hound ≈ 32 ms + 10 ms I/O), then morph resampling. This is
the path behind the GUI's "advance" replay after an edit.

---

## 4. Heap (dhat, text → fit → scan → `ScopeSim::render_rgb` 512²)

- **Total 25 436 669 bytes in 1518 blocks; peak live 10.5 MB; ~5.8 ms** for the whole path.
- Largest single allocations by site:

| bytes | blocks | site |
|---:|---:|---|
| 10 485 760 | 1 | `CrtTables::build` ← `ScopeSim::render_rgb` |
| 4 × 2 097 152 + 1 048 576 | 5 | `Beam::new` ← `ScopeSim::with_look` |
| 1 048 580 | 1 | `CrtLook::render_with` ← `ScopeSim::render_rgb` |
| 2 × 1 048 576 | 2 | `bloom_add_f32` closure ← `render_with` |
| 786 432 | 1 | `CrtLook::render_with` |
| 167 296 | 398 | `RawVec::grow_amortized` (many small growths) |
| 65 536 | 1 | `srgb_lut` closure ← `crt::srgb_byte` |
| 59 408 | 94 | `owb_import::text::parse_font` |

`CrtTables` is `res² × 40 B` (`CrtPix`): **10 MiB at 512², 40 MiB at 1024²**, one allocation per
render when it is rebuilt.

---

## 5. GUI (Tauri v2 / WebView2 159, CDP on 9222 + `OWB_GUI_PROFILE_LOG`)

### 5.1 Scenario steps — engine readouts (ms) after each interaction

| step | state | total | crt | eval | advance | ipc | apply |
|---|---|---:|---:|---:|---:|---:|---:|
| 00 idle (first frame, scope 512²) | F0 | 26.2 | 23.8 | 0.40 | 0.0 | 33.4 | 8.9 |
| 01 after 4 s play → pause | F39 | 22.5 | 21.3 | 0.04 | 0.0 | 28.8 | 3.4 |
| 02 exposure slider | F39 | 92.4 | 16.6 | 0.02 | **72.7** | 98.5 | 3.2 |
| 03 text edit | F39 | 83.1 | 13.9 | 0.02 | 66.1 | 88.9 | 3.4 |
| 04 margin slider | F39 | 90.6 | 17.7 | 0.02 | 70.0 | 95.9 | 3.3 |
| 05 rotate slider | F39 | 82.5 | 15.7 | 0.02 | 64.1 | 87.0 | 3.3 |
| 06 warp bend | F39 | 87.0 | 15.3 | 0.02 | 68.6 | 92.2 | 3.7 |
| 07 animate spin | F39 | 96.6 | 14.5 | 0.02 | 78.1 | 102.2 | 3.6 |
| 08 look → oracle | F39 | 49.5 | 3.3 | 0.03 | 44.7 | 54.3 | 2.6 |
| 09 profile → tek-2205-like (oracle) | F39 | 50.2 | 3.4 | 0.02 | 45.8 | 53.8 | 2.9 |
| 10 raster 256 (oracle) | F39 | 39.3 | 1.5 | 0.02 | 36.5 | 43.6 | 2.8 |
| 11 raster 768 (oracle) | F39 | 91.5 | 5.8 | 0.02 | 85.1 | 95.1 | 2.6 |
| 12 back to 512 (oracle) | F39 | 54.6 | 2.9 | 0.02 | 50.5 | 57.8 | 3.2 |

**Note:** step 08 switches the look to `oracle` and later steps keep it; rows 09–12 are oracle
numbers, not scope numbers. "total" excludes the IPC hop (`ipc` column).

**Reading:** every paused edit pays `advance` 64–78 ms (scope 512²): the engine resets the
simulator when the graph changed and replays frames 0…39 without compositing
(`app/src-tauri/src/lib.rs:620-631`), ~1.7 ms per frame; the composite of the current frame is
then 14–17 ms (scope) or ~3 ms (oracle). The edit round-trip visible to the user is
`total + ipc` ≈ 90–105 ms, of which `advance` is the largest single item.

### 5.2 Live playback (JSONL telemetry, 40 preview frames)

| metric | mean | median | max |
|---|---:|---:|---:|
| frame period (timestamps) | 100.3 ms (→ **10.0 fps**) | — | — |
| `backendMs` | 11.42 | 11.41 | 13.87 |
| `crtMs` | 11.10 | 11.07 | 13.56 |
| `evalMs` | 0.05 | 0.04 | 0.09 |
| `encodeMs` | 0.07 | 0.06 | 0.12 |
| `ipcMs` | 17.18 | 17.00 | 22.30 |
| `applyMs` | 2.49 | 2.00 | 8.60 |
| `drawMs` | 2.62 | 2.55 | 3.70 |
| `decodeMs` | 0.07 | 0.00 | 2.60 |
| `imageBytes` | 196 608 (= 256² × 3 raw RGB, mime `image/x-rgb`) | | |

Playback state: `res=256` preview (sim kept at 512², `simRes=512`), scope look.
The 10 fps cadence is a scheduler constant (~100 ms), not a compute limit: rendering is 11.4 ms
and IPC 17.2 ms of that 100 ms.

### 5.3 Front end (V8 CPU profile, 4 s of playback, 100 µs sampling)

4028 ms sampled: `(idle)` 3058 ms (76 %), `(program)` 833 ms (21 %), then:

| self ms | function |
|---:|---|
| 38.8 | `getBoundingClientRect` |
| 32.2 | `applyResponse` (app.js:354) |
| 15.1 | `fetch` |
| 12.1 | `atob` |
| 10.2 | `(garbage collector)` |
| 4.7 | `drawDebug` (app.js:600) |
| 4.0 | `renderNow` (app.js:161) |
| 2.0 | `updateTransport` (app.js:1219) |
| 1.7 | `pushLog` (app.js:534) |
| 1.6 | `addSeg` (app.js:706) |

Chromium `Performance.getMetrics` deltas over those 4 s: `TaskDuration` 0.974 s (24 %),
`ScriptDuration` 0.027 s, `LayoutDuration` 0.425 s with **244 layouts** and **513 style recalcs**,
`RecalcStyleDuration` 0.043 s, JS heap 1.48 MB, +111 DOM nodes.

CDP trace of the 1.5 s window after the exposure change (1692 events), by total duration:
`RunTask` 700.7 ms, `GPUTask` 157.8, `Layout` 37.0, `Paint` 20.9, `RasterTask` 9.9, `PrePaint` 8.5,
`Layerize` 2.5, `UpdateLayoutTree` 2.4, `Commit` 2.1, `v8.callFunction` 1.4.

**Reading:** the JS itself is light (`ScriptDuration` 27 ms over 4 s) but something reads
`getBoundingClientRect` (39 ms self) and forces **~60 layouts per second** (244 in 4 s, the trace
window is dominated by `RunTask`/`Layout`), consistent with an overlay/debug-canvas path that
measures an element on every frame. `applyResponse` (32 ms) is the image-application step.

### 5.4 Export

`invoke('save_rendered_png', …)` round-trip: **21.5 ms** (512² PNG on the render worker).

---

## 6. Findings, ranked

1. **`CrtTables` is rebuilt on every paused/preview render in the app.** `ScopeSim::render_rgb`
   caches the tables (`crates/owb-sim/src/lib.rs:112-122`), but the app's paused branch calls
   `look.render(energy)` (`app/src-tauri/src/lib.rs:671-676`) and the preview branch calls
   `preview_look.render(&small)` (`:666-668`) — both rebuild. Measured 35–46 % of a one-shot render
   (18.5 → 9.9 ms at 512², 53.1 → 28.4 ms at 1024²); the tables are 10 MiB (512²) / 40 MiB (1024²)
   per rebuild; ETW puts `CrtTables::build` among the top self-times of one-frame `convert`
   (57 ms) and `render` (85 ms) profiles. Cache `CrtTables` per `(look params, res)` in the app.
2. **After any graph edit, the paused engine replays frames 0…current** (`lib.rs:620-631`) — the
   whole simulator state is rebuilt to keep the phosphor history: `advanceMs` 64–78 ms at frame 39
   (512² scope), 45 ms at 512² oracle, 85 ms at 768² oracle. This dominates the ~90–105 ms
   edit round-trip. If a cheaper replay is acceptable, it is the second biggest win available.
3. **CRT composite vs beam deposit (ETW, per-function inside owb.exe).** At 512²/1024² the
   composite is `composite_row_tables` (crt.rs:514-526) + `bloom_add_f32` (crt.rs:699) +
   `upsample_add` (crt.rs:959-964) + `exp`; the beam deposit (`beam::blur_pass` f64/f32,
   beam.rs 415-447, `round`) is 5.9 ms/frame at 1024². Full cached composite is 9.9 ms at 512²
   (within the 16.7 ms budget) and 28.4 ms at 1024² (1.7× over budget).
4. **Front-end layout churn during playback.** 244 layouts / 513 recalcs in 4 s, `LayoutDuration`
   0.42 s, `getBoundingClientRect` 38.8 ms self — a per-frame measurement of the overlay/debug
   canvas. Caching the rect (or measuring on resize only) removes it.
5. **Scales/frames: the simulator dominates everything else.** `sim/*` benchmarks are 3 orders of
   magnitude above the graph eval (16.8 µs), scanner (16.8 µs), DSP (µs) and control (ns) costs.
   Any per-frame budget question is a CRT question.
6. **Morph cues are 4–10× a steady cue** in `frame_at`: cue7 480 µs, cue8 236 µs, cue2 132 µs vs
   23–66 µs; ETW shows `morph::resample` (11 ms) + `residual_sim`/`align`/`MorphPlan::eval` in the
   2040-frame project render, behind the scanner and the WAV writer.
7. **Fixed costs.** CLI process ~20–27 ms. `convert` commands are CRT-bound (83–88 ms for a
   1024² frame). `raster_wave_png` (880 µs) and `dxf_board` (164 µs) are the only importers that
   matter at all; `resample_arc_length` at the 0.002 step is a 7 ms op (dense output).

Follow-ups filed from this baseline: #45 (look-only params in `sim_key`), #46 (paused edit
replay), #47 (per-frame layout churn), #48 (tone-map `exp`), #49 (morph `MorphPlan` per frame),
#50 (scan plan per frame), #51 (render allocations). Pre-existing: #28 (CrtTables in the app),
#29 (transport), #38 (perf follow-ups after round 2).

## 7. What was NOT measured

- GPU timings (no GPU timestamp capture — CDP gives browser-side `GPUTask` only).
- Audio/ WASAPI path under load (only the earlier cold-start probe: open 668 ms, first callback
  173 ms cold vs 35–42 ms warm; `play` was not part of this matrix).
- MIDI input (no port on this laptop), `view` MJPEG server throughput, video/ffmpeg paths.
- Long-run stability/leaks (single pass; no heap growth over minutes).

## 8. Follow-up (2026-12-25f): moving morph windows — where the 480 µs goes (issues #49/#54)

Measured on the AI-stack 4-thread container (not the Windows host of §1–§7), `--release`,
`perf/`'s own workspace. The box runs other builds concurrently, so **read these as ratios**:
a number is comparable to another number in this section, not to §1's the reference Windows laptop figures.

Everything in §1 predates #49 (the `MorphPlan` cache) and #50 (the memoised scan plan), so its
morph rows (`cue2` 132.1 µs, `cue4` 22.6 µs, `cue7` 479.7 µs) are **superseded**, not
contradicted: they were taken when a morph frame rebuilt the correspondence every time. What
follows is the same showcase on the current engine, plus the split that says where the time is.

### 8.1 The split (`perf/examples/frame_at_split.rs`, µs)

`fix` = min of 32 calls at **one repeated beat** (what `perf/benches/project.rs` measures);
`swp` = mean over **120 distinct beats** across the window (what `project render` does). The
`build`/`match`/`eval`/`eval0`/`scan` columns are means over the same sweep, each timed alone.
`match` is a replica of `build_auto`'s stroke matching only (centroids + every pair's squared
distance + the same sort): the share of `build` a pairing-reuse API could ever skip. A second run
of the same binary agrees within 3 %; treat ±5–10 % as the run-to-run band.

| beat (window) | fix | swp | geo_out | geo_in | build | match | eval | eval0 | scan | builds/frame fix / sweep |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `cue0_text_steady` 2.0 | 21.9 | 36.0 | – | – | – | – | – | – | – | 0 / 0 |
| `cue1_blend_in` 5.0 | 61.8 | 83.8 | – | – | – | – | – | – | – | 0 / 0 |
| `cue2_morph_linear` 14.0 (12–16) | 51.7 | 120.2 | 3.3 | 3.1 | 67.0 | 1.8 | 20.5 | 0.5 | 20.8 | 0 / 1 |
| `cue4` 30.0 (**window end**) | 16.1 | 59.0 | – | – | – | – | – | – | – | 0 / 1 |
| `cue4` 29.0 (28–30) | 29.6 | 60.2 | 0.8 | 0.9 | 27.7 | 0.3 | 11.2 | 0.3 | 17.1 | 0 / 1 |
| `cue7_morph_in_out` 54.0 (52–56) | 182.1 | **563.9** | 19.9 | 1.8 | **376.6** | 3.1 | 130.0 | 3.6 | 47.5 | 0 / 1 |
| `cue8_blend` 62.0 (**window end**) | 21.5 | 194.1 | – | – | – | – | – | – | – | 0 / 0 |
| `cue8_blend` 61.0 (60–62) | 48.0 | 193.8 | – | – | – | – | – | – | – | 0 / 0 |

Readings:

- **A moving morph window costs ~564 µs/frame, and `MorphPlan::build` is 67 % of it**
  (`cue7`: 376.6 of 563.9). The two geometry reads are 22 µs (only the moving side re-evaluates
  its transform node; `morph-lab` is `motion=off`, so its read is a memo hit at 1.8 µs), the
  scan 47.5 µs, and `plan.eval(amount)` 130 µs.
- **`build`'s reusable part is 0.5 %.** `match` = 3.1 µs of the 376.6 µs `build`. Resampling and
  the direction/offset/Procrustes search are functions of the moved point positions, so no
  byte-identical "reuse the stroke pairing" rebuild exists — issue #54's hypothesis is refuted
  by measurement, not by preference.
- **`eval` is the second cost and is a per-point trig loop.** `eval(0.0)` (the endpoint clone)
  is 3.6 µs; `eval(0.5)` on the same 3 057-point plan is 130 µs — 41 ns/point, which is
  `Sim2::apply` + `Sim2::unwind` recomputing `theta.sin_cos()` (and `(-t·theta).sin_cos()`)
  inside the point loop although both are constant for a frame. Hoisting them is byte-identical
  arithmetic and lives in `owb-geom` (out of this task's scope — see the result file).
- **A repeated beat is a cache hit, moving or not.** `fix` is 182 µs vs `swp` 564 µs for the
  same beat, and 0 builds/frame vs 1. Since #49, a `frame_at/<cue>` criterion entry with a fixed
  beat measures the hit path only; only a beat sweep exercises the rebuild. `cue4` at 30.0 and
  `cue8` at 62.0 are the *ends* of their transition windows (`amount == 1`, one side's own scan),
  which is why §1's `cue4_morph_out` 22.6 µs looked like a cheap morph: it was a steady frame.

### 8.2 Bench matrix changes (`perf/benches/project.rs`, medians, µs)

Beats moved inside their windows (`cue4` 30.0 → 29.0, `cue8` 62.0 → 61.0); `cue8` is labelled a
blend, not a morph (it was `cue8_morph_in` in the issue text). New entries:

| benchmark | median | what it shows |
|---|---:|---|
| `project/frame_at/cue4_morph_out` (29.0) | 31.7 | a morph frame, not the window's end |
| `project/frame_at/cue8_blend_linear` (61.0) | 90.2 | a blend frame (wide CI: 62–115) |
| `project/frame_at/cue7_morph_in_out` | 193.8 | the #49 hit path at a fixed beat |
| `frame_at_sweep/showcase/cue2_morph_linear` | 124.1 | render-loop cost, one build/frame |
| `frame_at_sweep/showcase/cue4_morph_out` | 60.2 | 2-beat window, one build/frame |
| `frame_at_sweep/showcase/cue7_morph_in_out` | 569.2 | **the real morph-window cost** |
| `frame_at_sweep/showcase_static/cue7` | 189.4 | same window, every side `motion=off`: 1 build for 120 frames |
| `frame_at_sweep/fixture/static_morph` | 45.3 | `perf/fixtures/morph-static.owb`, both sides off: 1 build |
| `frame_at_sweep/fixture/moving_morph` | 85.6 | same fixture, sway on both sides: 120 builds |
| `frame_at/fixture_static_morph` | 42.0 | fixed beat — a hit, like the moving one |
| `frame_at/fixture_moving_morph` | 41.3 | fixed beat — also a hit (the pair repeats) |

The bench asserts the counts it prints (`static-morph: 1 build(s) over 120 frames … moving-morph:
120`), so a regression in the #49 cache fails the bench instead of quietly changing the numbers.
The fixture is `perf/fixtures/morph-static.owb` (`plate-a` text → `plate-b` text, 4-beat morph,
both `motion=off`), loaded through `owb_perf::static_morph_src()`; the moving variant is built in
code from the same geometry, so the pair differs only in motion.

**Take-away for #54.** The window is `build` (67 %) + `eval` (23 %) + scan (8 %) + reads (4 %).
The cache landed in #49 is doing its job where it can (static windows: 3.0× cheaper on the same
showcase window); for a moving window the only remaining byte-identical lever is `eval`'s
per-point trig in `owb-geom`, worth ≈ 20 % of a morph frame.

### 8.3 `eval`'s per-point trig is hoisted (issue #55, 2026-12-25g)

**What changed.** `owb-geom::morph::eval` used to call `theta.sin_cos()` (in `Sim2::apply`),
`(-t·theta).sin_cos()` and a second `theta.sin_cos()` (in the unwind family), plus `sc`, `itx`,
`ity` and `t·itx/ity`, **inside the per-point loop**. Those are constant for a stroke pair at a
given `amount`, so they are now built once per pair per `eval` (`Sim2::params` → `SimParams`) and
applied per point with the same multiply/add order. Output is bit-identical: pinned by
`morph::tests::issue_55_eval_matches_reference_per_point_trig`, which compares every coordinate of
every point against a verbatim copy of the pre-change per-point formula at `to_bits()`
granularity over 5 plan shapes × 6 amounts, and by the unchanged `owb-project` morph digests
(49 tests).

**How measured.** Same worktree, `perf/`'s own target dir, `--release`,
`examples/frame_at_split` (min of 32 at a repeated beat, mean over 120 distinct beats), AI-stack
4-thread box with sibling builds loading it. Cold before-build, one rebuild after; then the
**saved before binary and the after binary run alternately, 3 rounds each** — the load-matched
ratio is the number to quote (the box was ~2× §8.1 in absolute terms here). µs, min / median of
the 3 rounds. **Ratios on this box, not the reference Windows laptop numbers.**

| beat (plan points) | `eval` before | `eval` after | `eval` ratio | `fix` before → after | `swp` before → after | `build` before → after | `scan` before → after |
|---|---:|---:|---:|---:|---:|---:|---:|
| `cue2_morph_linear` (1 989) | 25.1 / 27.1 | 8.5 / 9.0 | **2.95× / 3.0×** | 64.9 → 47.7 | 149.0 → 142.5 | 80.2 → 84.4 | 26.9 → 27.6 |
| `cue4_morph@29_mid` (254) | 13.6 / 14.3 | 4.5 / 4.6 | **3.0× / 3.1×** | 37.9 → 27.6 | 73.2 → 63.7 | 33.8 → 34.4 | 21.8 → 21.7 |
| `cue7_morph_in_out` (3 057) | 155.0 / 168.3 | 58.3 / 74.2 | **2.66× / 2.27×** | 229.3 → 132.9 | 718.9 → 621.3 | 465.0 → 461.8 | 59.2 → 58.9 |

Readings:

- **`eval` is 2.3–3.1× cheaper and now ~10 % of a moving morph window, not 23 %.** At `cue7`,
  50.7 → 19.1 ns/point (min-of-3); the remaining cost is `lerp`, the unwind multiply/add chain
  and the result `Geo`'s allocation, not trig. `eval` is now within 3–4× of the `eval(0.0)`
  endpoint clone instead of ~30×.
- **`build` and `scan` are untouched** (every round inside the box's ±10 % band), so
  `MorphPlan::build` is now **~75 %** of a moving morph frame at `cue7` — the residual-search
  algorithm is the only remaining structural lever, and changing it changes output (#54).
- **`fix` drops too** (1.35–1.73×), because a repeated morph beat still runs `eval(amount)` per
  frame; `swp` drops ~15 % at `cue7` (719 → 621 µs) with `build` noise covering the rest.
- §8.1/§8.2 above are left exactly as measured (before #55). Their `frame_at/*` morph medians
  include `eval`, so a criterion re-run would read lower for those beats; nothing was rewritten.

## 9. Follow-up (2026-12-25g): the CRT composite's per-band packets (issue #56)

Follow-up to §4/§6 and to `tasks/results/sim-planes.md` (issue #51, which left the composite at
114 allocations per 512² frame). Source: branch `task/sim-pool`, worktree
`../owb-wt-sim-pool`, based on `main` @ `4eb9670`. Only `crates/owb-sim/src/{crt,beam,lib}.rs`
changed — no CLI, no app, no new dependency.

**What changed.** Each banded pass in `crt.rs` (tone map, bloom ×4, halation ×4, composite) and
in `beam.rs` (spot blur rows + columns) used to open **its own** `std::thread::scope`, so a frame
paid `std::thread`'s per-spawn packet once per band per pass — ~24 spawns at 512² on this 4-core
box. Both modules now open **one** scope per frame: the parent thread takes the first row band
and `workers - 1` spawned threads take the rest, and the stages hand a plane to the next through
a `Barrier` (one per module, kept in `CrtScratch` / `Beam` and reused across frames). The two
Gaussian kernels (bloom f32, halation f64) are refilled in place in the scratch instead of being
`vec!`-allocated per frame, and `beam::blur_delta` resolves `available_parallelism()` through a
`LazyLock` (as `crt::WORKERS` has since #51). The band split (`rows.div_ceil(threads)` rows per
band, in order) and every per-pixel expression are unchanged.

**How measured.** `crt_profile` (debug build, its counting global allocator) for the allocation
rows, plus a scratch counting-allocator probe outside the repo for the per-piece split. Host:
AI-stack 4-thread box (i7-class, 4 cores), **load-bound** (sibling worktrees building
throughout) — the allocation counts are exact, the ms columns are not comparable between runs
(see "Timing").

`cargo run -q -p owb-cli --example crt_profile -- --res 512 --reps 1 --quick`:

| call (512²) | before | after | Δ |
|---|---:|---:|---:|
| `CrtLook::render` | 100 / 6 047 260 B | **27 / 6 042 880 B** | −73 blocks |
| `ScopeSim::render_rgb` | 114 / 818 776 B | **22 / 813 192 B** | −92 blocks / −5 584 B |
| PNG save (512²) | 19 / 445 480 B | 19 / 445 480 B | — |
| JPEG q85 | 21 / 82 576 B | 21 / 82 576 B | — |

`crt_profile --res 256 --reps 1 --quick` (the number CI prints):

| call (256²) | before | after | Δ |
|---|---:|---:|---:|
| `CrtLook::render` | 87 / 1 518 364 B | **27 / 1 514 752 B** | −60 blocks |
| `ScopeSim::render_rgb` | 101 / 228 184 B | **22 / 223 368 B** | −79 blocks / −4 816 B |

Per-piece split of one 512² frame (counting-allocator probe, warm sim; before = `main` @
`4eb9670`, after = this branch):

| piece | before | after |
|---|---:|---:|
| `AnalogChain::process` | 1 / 25 600 B | 1 / 25 600 B |
| `Beam::process_gated` (spot blur) | 29 / 1 892 B | **10 / 688 B** |
| CRT composite (`render_with_into`) | 83 / 4 852 B | **10 / 472 B** |
| returned image `Vec` | 1 / 786 432 B | 1 / 786 432 B |
| **`ScopeSim::render_rgb`** | **114 / 818 776 B** | **22 / 813 192 B** |

The residual 22 is a property of the worker count, not of the pass count: 1 (chain output) +
`1 + 3·(4−1)` (composite scope + its 3 spawns) + the same for the beam + 1 (the returned image).
With `render_rgb_into` (caller-owned buffer) the frame is **21 blocks / 26 760 B** — i.e. 26 760 B
of allocator traffic per 512² frame, of which 25 600 B is the analog chain's output buffer, and
zero bytes of planes.

**Byte identity.** `max |Δ| = 1 LSB, 11442 of 786432 bytes differ` at 512² and
`max |Δ| = 1 LSB, 2759 of 196608 bytes differ` at 256² — both **unchanged** from the
pre-change runs (`crt_profile`'s comparison against its pre-optimisation replica), and
`owb selftest` `ALL PASS (9/9)`. Per-row/per-cell arithmetic does not depend on the band
partition (no stage reduces across bands), and every stage reads one plane while writing another
plane's own rows, so the bytes are the same at any worker count.

**Timing (release A/B).** A scratch bin renders the same 10 frames through one warm `ScopeSim`
(`render_rgb_into`, 512², 7 timed frames per round, 3 rounds), built once against `main` @
`4eb9670` and once against this branch, **run alternately** on the same loaded box:

| round | before (median / min ms) | after (median / min ms) |
|---|---:|---:|
| 1 | 121.5 / 99.5 | 66.7 / 42.4 |
| 2 | 124.0 / 106.6 | 88.8 / 55.0 |
| 3 | 93.4 / 82.3 | 67.0 / 59.8 |

No regression: fewer spawns per frame (8 instead of ~24) and the parent thread working its own
band is a net win even with the added barrier. The debug-build ms columns in `crt_profile` are
useless here — the box was ~4× slower during the after run, which the *unchanged* replica stages
show (S1 luminance 4.4 → 13.9 ms, the S5 composite loop 126.6 → 550.8 ms), so they are not
quoted. This is a 4-thread box, not the the reference Windows laptop: **the allocation numbers are the portable result.**

**Where the remaining 22 are.** `std::thread::scope` itself (one block) plus three blocks per
spawned worker — `std`'s scoped-thread packet, which only a persistent worker pool (or a
third-party pool) could remove. That is the honest ceiling for a scoped-thread design: blocks per
frame are now `1 + 2·(1 + 3·(workers − 1))` + 1 (chain + image), independent of how many banded
passes a look runs.

*(Post-commit check on a quieter box: `crt_profile --res 512` on the committed tree reads
`ScopeSim::render_rgb` 22 blocks, `max |Δ| = 1 LSB, 11442 of 786432`, and 132.4 ms warm
end-to-end vs the 151.6 ms before-row — with the unchanged replica's S5 loop at 126.7 ms vs
126.6 ms, i.e. the box was comparable for that pair. Consistent with the release A/B above.)*

---

## Motion tracks through `ParamTarget` — criterion, Linux host (s2b-09)

`cargo bench --bench motion` from `perf/` (`benches/motion.rs`), one fixture window
(beats 4.0 → 8.0, 120 distinct beats per pass), same graph and cue, `motion = off` vs
`motion = sway` (`amp 0.10`, `period 3.0`) on every oscillation.

Host: **Intel Core i5-4570T** (4 threads, 15.6 GB shared), Linux, `rustc 1.101.0`,
`--release` defaults (`lto = "thin"`, `codegen-units = 1`), bench binary debug = true.
Measured on the wave-34 gate tree (`bb8134b`) with the box otherwise idle; criterion
default settings (3 s warm-up, 100 samples).

| Bench | Median | ± | Relative |
|---|---|---|---|
| `motion/static_scene` | **81.6 µs** | 79.4 – 84.1 µs | 1.0× |
| `motion/swaying_scene` | **148.7 µs** | 131.8 – 169.8 µs | 1.8× |

Morph plan builds over the same 120 frames (printed by the bench):

| Scene | Morph plan builds / 120 frames |
|---|---|
| static (`off`) | **1** |
| swaying | **120** |

**Reading.** The swaying frame costs ~1.8× a static one on this box, and the counter
says why: the track writes move the source transform every beat, which invalidates
the morph correspondence, so the plan is rebuilt on every frame instead of reused.
The correspondence is a function of the *geometry*, so this is inherent to morphing a
moving shape — not a leak. If motion-through-morph shapes ever become a hot path, the
candidate is keying the morph cache on the geometry fingerprint rather than on the
param vector. Outliers (1–13 %) are ordinary noise on a 4-thread non-isolated box; the
medians are what to compare.

---

## Show plugin real-time loopback

> **Retired (2026-12-28, #18).** `owb-show-plug` and this loopback test were removed with the
> plugin crates. The measurement below is kept as the record of that build.

The harness is the single test `rt_loopback_audio_callback_independent_of_show` in
`crates/owb-show-plug/src/tests.rs`. It runs two passes in one test — a no-show baseline
(`"show":"none"`) first, then the heaviest bundled showcase — each building
`OwbShowPlug::default()`, loading `tests/data/showcase/showcase.owb` for the loaded pass
(9 oscillations/cues, 3 transition kinds, 6 trigger rows; the only showcase fixture under
`tests/data/showcase/`), and driving 4000 blocks of 512 stereo frames through
`process_block` on the main thread (≈42.7 s of 48 kHz audio). Each block's `Instant`
duration is the only thing inside the timer; the timing `Vec<u32>` is preallocated before
the loop, and buffer refill, bit-identity checks and statistics happen outside the timed
region. A `std::thread::scope` visual thread concurrently drains the ring through
`TapConsumer::drain`, feeds `ShowHost::feed_transport` a fake 60 fps beat schedule and
sends a `handle_midi` note every ~0.5 s of fake time, stopping when the audio side sets
its atomic flag and doing a final drain. Assertions are structural only: every block is
bit-identical to its input (`f32::to_bits`), the audio loop finishes while the visual
thread is still alive, ring `drops()` satisfies `pushed + drops == requested` with whole
stereo pairs and an empty ring after the final drain, and a generous mean block-time
sanity guard (< 5000 µs) catches an accidental lock or wait. Run with
`cargo test -p owb-show-plug rt_loopback -- --nocapture`; the two printed
`RT-LOOPBACK {json}` lines carry `blocks` (4000), `samples` (512 frames per block),
`min_us` / `mean_us` / `p95_us` / `max_us` (per-block `process_block` time in µs),
`show` (`"none"` or `"showcase.owb"`), `visual_iters` (visual-thread loop iterations),
`visual_frames` (tap frames produced by `TapConsumer::drain`) and `drops` (ring samples
dropped as whole stereo pairs during the run).

Measured on the gate host (Linux, unoptimised `cargo test` profile, 2026-12-26; the audio
loop pushes far faster than real time so the visual thread gets only a few iterations and
the ring drops most of the pushed samples — that is the drop policy at work, not a
failure):

| pass | blocks × 512 | block µs min / mean / p95 / max | visual iters | visual frames | ring drops |
|---|---|---|---|---|---|
| none (baseline) | 4000 | 0 / 7.90 / 16 / 40 | 111 | 1213 | 2154880 |
| showcase.owb | 4000 | 0 / 8.09 / 16 / 28 | 2 | 1249 | 2097280 |

Raw lines:

```text
RT-LOOPBACK {"blocks":4000,"samples":512,"min_us":0,"mean_us":7.902,"p95_us":16,"max_us":40,"show":"none","visual_iters":111,"visual_frames":1213,"drops":2154880}
RT-LOOPBACK {"blocks":4000,"samples":512,"min_us":0,"mean_us":8.091,"p95_us":16,"max_us":28,"show":"showcase.owb","visual_iters":2,"visual_frames":1249,"drops":2097280}
```

The callback cost is the same with the show loaded as with no show at all (≈8 µs mean
per 512-frame block, p95 16 µs): the audio thread copies and pushes, and the show never
runs on it.

---

## GUI plate — live preview and interaction budgets (Linux host, 2026-12-27)

Measured in headless Chromium at 1440×880 against the static `app/web` UI with a mock
Tauri bridge (synthetic preview frames). Backend timings are mock-stamped; transport,
draw and DOM timings are the real front-end path. 256² preview / 512² sim, scope look,
60 fps target, 4 s playback window.

**Live preview — 256² preview / 512² sim, scope look**

| metric | budget | measured | ok |
|---|---|---:|---|
| frame period p50 / p95 | 16.7 ms / ≤ 20.8 ms (1.25× target) | **16.7 ms / 17.1 ms** (max 19.3 ms) | yes |
| achieved fps | 60 fps | **59.90 sent, 60.15 drawn** | yes |
| backend ms (mean) | ≤ 9 ms | 8.4 ms (mock backend) | mock |
| transport/IPC ms (mean / median / p95) | ≤ 5 ms at 256² RGBA (262 KB) | **0.088 / 0.088 / 0.2 ms** | yes |
| draw ms (mean / median / p95) | ≤ 2 ms | **0.097 / 0.10 / 0.2 ms** | yes |
| bytes per frame | 262 144 (256² RGBA) | **262 144** | yes |
| layouts / style recalcs | 0 / 0 per second | **0.0 / 0.0** | yes |
| TaskDuration | ≤ 10 % of a core at 60 fps | **3.44 %** (137.7 ms / 4.0 s) | yes |
| paused exposure edit → frame | ≤ 20 ms | 47.5 ms (LCD-entry / pointer edit; 30 ms look coalescing + exact frame) | **over** |
| paused rotate edit → frame | ≤ 40 ms (fast seek) | **28.0 ms** (pointer drag, fast seek) | yes |

Signal-class drag latency measured separately on `fit.margin` (24 single-move drags, all
`fastSeek: true`): medians **19.1 / 18.9 / 20.6 ms**, max **35.3 ms** — inside the ≤ 40 ms
fast-seek budget.

**CC-modulated Rack (`--cc-probe`)**

| metric | budget | measured | ok |
|---|---|---:|---|
| MIDI CC → visual change | ≤ 2 frames (33 ms) | echo path verified in the headless harness (arc/value follow, `MOD · SEEK` clears 300 ms after the last echo); numeric latency not timed — no MIDI input port in the headless environment | n/a |
| MIDI CC → audible change | ≤ 1 audio block + 5 ms ramp | dry-run play thread only; hardware MIDI + audio check pending | n/a |

**Reading.** The one over-budget row is the paused look edit: `writeParam` coalesces
`look.*` edits for 30 ms before the exact frame, and the frame itself adds the mock's
8 ms plus paint (47.5 ms total in this run). Signal-class edits take the fast-seek path
and stay inside 40 ms (28 ms here, 14.0–22.0 ms per drag in the 24-sample run). The
real backend, cpal output, MIDI input and a 512²-preview cadence are hardware checks for
the laptop run; the per-frame budgets above are the front-end measurements the UI
controls.

---

## GUI plate — paused look edit after the commit-path fix (Linux host, 2026-12-29)

Same instrument as the 2026-12-27 section (static `app/web`, headless Chromium at 1440×880,
mock Tauri bridge with synthetic preview frames, paused, 256² preview / 512² sim, scope look).
Probe: one pointer drag on the plate knob (`#rackLookGrid [data-param="look.exposure"] .pl-knob`),
stopwatch from the edit dispatch to the frame's readout update (`#mTotalMs` …) — the
`perf/gui_profile.py::measure_paused_edit` gesture. Baseline is `baafa17`; the fix is #8 (a
`look.*` edit coalesces only while its knob is under the pointer, and `noteParamCommit`
flushes the queued `set_param`). Raw rows: `perf/results/gui/gui_profile.json`.

| metric | budget | measured | ok |
|---|---|---:|---|
| paused exposure edit → frame, before (`baafa17`) | ≤ 20 ms | 37.7 ms median (n=24; 33.6–45.5) | **over** |
| paused exposure edit → frame, after | ≤ 20 ms | **15.1 ms median** (n=48; p95 19.9; 3.6–20.6, one 43.4 ms host-load outlier) | yes |
| paused rotate edit → frame, after | ≤ 40 ms (fast seek) | 17.0 ms median (n=8; 13.7–19.5) | yes |
| layouts / style recalcs (4 s playback, after) | 0 / 0 per second | **0 / 0** | yes |

**Reading.** Removing the 30 ms window from the committed path is most of the win: the
unconditional `scheduleRender(30)` in `writeParam` applied to the LCD-entry, keyboard and
pointer-up edits as well as to a drag, and the probe's pointer-up landed before the
`requestAnimationFrame` flush of its last `pointermove`, so the row paid the 30 ms window
plus a 0–16.7 ms rAF hop. With the window gated on `editState.knobDrag` and the commit
flushing `paramWriteQueue`, the app-side path is ~2.5 ms to `preview_update` and ~1.5 ms from
frame receipt to the readout; the rest of the 4–16 ms is the mock bridge's own frame-emission
timer (`setTimeout(0)`, clamped to 4.2 ms after five nested timers in headless Chromium) and
paint. A sample can still touch 20 ms when that timer aligns with a frame boundary (20.6 ms
once in 48; the 43.4 ms sample ran while the host was loaded). Signal-class edits are
untouched (17.0 ms after vs 16.7 ms before, inside 40 ms), and the steady-state DOM counters
are unchanged (0 layouts / 0 recalcs per second). The real preview thread's composite time is
the laptop run's number.

## Follow-up (2026-12-29): the engine hotspots re-measured on `main` (issue #21)

Issue #21 asked for three older numbers to be re-taken before optimising anything:
**dynamic morph at ~70 % of show CPU**, **dense parametric graphs at 55–63 ms/frame**, and
**`MorphPlan::build`'s alignment step at ~75 % of a moving morph frame**. This section replaces
them.

**Host and tree.** The §1 Windows laptop (Intel Core i7-10875H, 8 cores / 16 threads, 2.3 GHz,
Windows 11 Pro 10.0.26300), `rustc 1.101.0`, `--release` defaults; `main` @ `fcc35d8`
(v0.3.0-beta.1), `perf/`'s own workspace. Every number is the median of 5 runs, min–max in
brackets. `owb-geom::morph` and the `owb-project` engine are unchanged since §8.3 — the deltas
against §8.1/§8.3 are this box's numbers, not a code change.

**Harness.**
- `perf/examples/hotspots_21.rs` (committed): the whole 9-cue showcase timeline on the
  `project render` frame grid (`beat = (k + 0.5)·beats_per_frame`, 2 040 frames at 120 bpm), the
  morph part of the three morph windows from a 120-beat sweep each (a replica pass, the
  `frame_at_split` method), and the two dense-parametric fixtures below.
- The engine-internal split is a **probe worktree** (`probe/hotspot21`, not committed): thread-
  local `Instant` counters in `owb-geom::morph` around `MorphPlan::build`, `MorphPlan::eval`,
  `build_auto`'s matching, `make_pair`'s resample and `align`'s search / procrustes, read around
  the same sweeps in `perf/examples/hotspot_probe.rs`. It attributes the engine's **own** calls
  (no replica). The timers add ~10 µs to a moving morph frame, so read the shares, not the µs.

### 1. Dynamic morph share of the show CPU

Whole showcase timeline (2 040 frames):

| instrument | total | morph `build`+`eval` | share |
|---|---:|---:|---:|
| probe (engine-internal) | 234.1 ms = 114.8 µs/frame [110.6–133.7] | 20.1 + 3.5 µs/frame | **20.4 %** [18.5–21.3] |
| `hotspots_21` (replica split) | 226.0 ms = 110.8 µs/frame [107.5–138.5] | 51.1 ms | **22.9 %** [19.3–23.3] |

- The probe counts **301 `MorphPlan::build` and 301 `eval`** over the 2 040 frames: the three
  morph windows (300 frames) rebuild every frame; the rest of the show builds none.
- **~70 % survives only inside a morph window, not over the show**: a `cue7` (moving morph)
  frame is build 54.6 % + eval 9.7 % = **64 %** morph by the probe.

### 2. `MorphPlan::build`: where a morph frame goes now (probe, medians, µs/frame)

| window (120-beat sweep) | frame | build | eval | of build: match | resample | align | search | procrustes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `cue2_morph_linear` [12,16) | 139.2 | 53.4 (38.7 %) | 9.6 (6.8 %) | 0.23 | 19.7 | 31.1 | 5.8 | 25.1 |
| `cue4_morph_out` [28,30) | 91.9 | 23.0 (25.2 %) | 4.5 (4.8 %) | 0.21 | 8.0 | 13.8 | 3.0 | 10.7 |
| `cue7_morph_in_out` [52,56) | 509.3 | 277.7 (54.6 %) | 49.2 (9.7 %) | 0.29 | 120.6 | 153.1 | 35.2 | 117.6 |

- **The alignment step is no longer ~75 % of a moving morph frame — it is ~30 %** (`cue7`:
  153.1 of 509.3 µs) and 55 % of `build`; inside it the Procrustes solve weighs 117.6 µs and the
  cyclic offset search 35.2 µs. Resample is the other half of `build` (120.6 µs); matching
  0.3 µs. The rest of the frame (scan, `GeoFingerprint`, geometry reads, …) is 35.7 %.
- Replica cross-check (`hotspots_21`): `cue7` build 286.4 / eval 69.6 µs; `cue2` 52.5 / 9.5;
  `cue4` 21.5 / 4.1 — same picture inside the replica's extra pass.
- §8.3's "`build` is ~75 % of a moving morph frame" does not reproduce on this box: 54.6 %,
  with eval 9.7 %.

### 3. Dense parametric frames

`perf/fixtures/parametric-dense.owb`: cross-cue `morph` (4 beats) plus an oscillation-local
variant `morph` swept by `t`; the incoming side is `import-parametric` → `fit` → `resample` →
`xform` → `scan`. The cost note in `docs/project.md` does not name the generator; the fixture
uses `harmonograph` (its default `n` is 2048, matching the note, and the retune `n = 1024`),
which reproduces the note's ~10× retune ratio. 120-beat sweep, one plan build per frame:

| fixture | points / side | sweep µs/frame (median) | min of 32 at one beat | probe: build / eval | of build: resample / align (search / procrustes) |
|---|---:|---:|---:|---:|---:|
| dense `n=2048`, `step=0.002` | 95 467 | **15 359** [15 041–17 793] | 5 013 | 9 578 (62.8 %) / 2 287 (14.9 %) | 4 800 / 4 641 (1 223 / 3 425) |
| coarse `n=1024`, `step=0.02` | 9 555 | **1 592** [1 438–1 840] | 604 | 884 (55.5 %) / 247 (15.0 %) | 401 / 465 (117 / 348) |

- The note's 55–63 ms/frame is superseded: **15.3 ms/frame** on this build/host (one 60 fps
  frame), 1.6 ms/frame retuned (≈10 % of a frame) — a 9.6× ratio, the note's ~10×.
- A `lissajous a=2 b=3 n=2048` variant (7 034 points) is 1.8 ms/frame: the point count is the
  driver, not the generator.
- At 95k points the frame is still over a 16.7 ms budget, and every stage is a separate O(K)
  pass: resample 4.8 ms, Procrustes 3.4 ms, eval 2.3 ms, offset search 1.2 ms.

### Decisions

- **Showcase morph:** no new fix beyond what is filed — the correspondence work is #42 (plan
  keyed on topology so a moving side reuses its plan; exact assignment; score the offset after
  alignment); #49/#55 hold (301 builds = one per morph-window frame).
- **Dense parametric:** filed as **#57** — the 95k-point frame is 15 ms of O(K) passes paid
  every frame; lowering `n` / `resample.max_step` is still the only remedy today.

## Follow-up (2026-12-29): stroke ordering on 500 / 1 000 / 5 000-stroke fixtures (issue #38 — Linux host)

The #38 solver on deterministic fixtures: `order_scatter(n)` (short random segments in a 20×20
box) and `order_text(n)` (3-stroke `A`-like glyphs on a 40-glyph line grid) from `perf/src/lib.rs`.
Travel is deterministic so every run reads the same number; the ms column is median of 3 runs
after one warm-up of `owb_scan::order::solve_report` (the full plan-time solver).

Host: Linux container, 4 cores (shared), rustc 1.101.0, `perf` workspace `--release` profile
(`debug = true`, default codegen units). Absolute ms is on a shared box — read the ratios.

| fixture | strokes | naive | NN | +2-opt | +Or-opt | +3-opt | +ILS (solve) | solve/naive | solve/3-opt | plan ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| scatter | 500 | 2559.8 | 185.5 | 158.0 | 147.7 | 146.4 | 146.4 | 0.057 | 1.000 | 27.7 |
| scatter | 1000 | 5141.2 | 263.1 | 216.2 | 198.1 | 196.0 | 195.5 | 0.038 | 0.997 | 94.3 |
| scatter | 5000 | 26078.8 | 515.4 | 404.5 | 382.0 | 375.9 | 375.4 | 0.014 | 0.999 | 1103.5 |
| text | 500 | 426.2 | 342.8 | 248.2 | 236.5 | 231.4 | 228.4 | 0.536 | 0.987 | 30.4 |
| text | 1000 | 852.2 | 598.3 | 513.9 | 480.7 | 471.1 | 466.5 | 0.547 | 0.990 | 78.7 |
| text | 5000 | 4286.1 | 2993.9 | 2586.6 | 2401.3 | 2319.6 | 2317.8 | 0.541 | 0.999 | 609.2 |

- **Columns** are the travel after each stage of `solve_report`: import order (naive), NN with
  orientation, + cyclic 2-opt/reversal, + Or-opt, + 3-opt, + 16 ILS double-bridge kicks.
  `solve/3-opt` is ILS over the 3-opt local optimum (the "vs 3-opt" number).
- **Scatter** is far from import order (NN alone cuts travel 5.5–14×; 2-opt and Or-opt remove a
  further 12–25 %); **text** (the app's real shape — glyphs already arrive in reading order) gains
  46 % over naive, and 3-opt/ILS still shave ~1–6 % off the 2-opt tour.
- **3-opt finds the local optimum**: ILS recovers ≤0.4 % on scatter and ≤1.3 % on text at these
  sizes; the tour is at the 3-opt floor for this fixture family.
- The old `features.rs` `order_solve` entry solved the 5-stroke `OWB` text (676 B) and measured
  nothing; it is now `order_solve_1000` on `order_scatter(1000)`, and `benches/order.rs` covers
  the 500 / 1 000 / 5 000 matrix for criterion (`cargo bench --bench order`).

## 10. Issue #42: the morph correspondence is solved once per topology (2026-12-30)

The morph cache is two levels now (`owb-project::engine` module docs, "The morph cache"):
the **correspondence** — stroke assignment + offset/direction search — is keyed on the
pair's topology (`TopologyKey`) and solved once from a canonical pose (each side at its own
local beat 0); the plan **geometry** is re-fitted per pose from it (`MorphPlan::build_with`).
So a moving morph window no longer re-runs the search every frame.

A/B, same box, same bench, back to back, `5d5994f` (base) vs the #42 branch —
`cargo bench --bench project -- frame_at_sweep/showcase/cue7_morph_in_out
--warm-up-time 2 --measurement-time 5`:

| round | base | #42 |
|---|---:|---:|
| 1 | 860.3 µs — CI 763–1014 | 717.8 µs — CI 708–728 |
| 2 | 845.2 µs — CI 808–896 | 722.0 µs — CI 709–736 |

- **−16 % per frame** on the showcase's 4-beat morph-in/out window (≈855 → 720 µs), and the
  spread narrows (base 763–1014 µs vs 708–736 µs): the per-frame search was both the cost
  and the variance.
- The counters printed by the bench group state the mechanism: over the 120-frame sweep of
  the swaying fixture, base reports `moving-morph: 120` plan builds (one search per frame);
  #42 reports `moving-morph: 120` **geometry** builds and `correspondences solved: 1 / 1 / 1`
  (static fixture / swaying fixture / motion-off showcase — asserted in
  `perf/benches/project.rs`).
- **How much of a build the search was** depends on the geometry (`cargo bench --bench
  features -- morph_`, `text` → `other` fixture): `morph_build_auto` 100.6 µs ≈
  `morph_correspondence_auto` 76.8 µs + `morph_build_with_auto` 36.1 µs — the search is ~2/3
  of the build there, because its loops are closed on both sides and search `2·K` offsets.
  On the showcase window the search share is smaller (the refit — arc-length resample plus
  one Procrustes fit per pair — dominates there), which is why the frame saving is 16 % and
  not 2/3.
- **Caveat, stated plainly:** base here is ≈855 µs while §8 measured 569 µs for the same
  bench from the same window on 2026-12-25; this box is a shared, throttled i5-4570T. Only
  the within-session A/B is comparable — §8's table stands as measured on its own day.
- The small `motion` bench fixture (`perf/fixtures/morph-static.owb`, 4 strokes a side) does
  **not** resolve this window: swaying-scene means across four interleaved runs were
  2.53 / 2.54 ms (base) and 2.74 / 3.02 ms (#42), i.e. inside the ±0.4 ms noise — on 4
  strokes the search is a negligible share of a 3 ms frame. Do not quote that fixture for
  #42.
