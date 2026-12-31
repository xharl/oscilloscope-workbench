# perf — profiling harness for owb

A side Cargo workspace (own lockfile, own `target/`) holding the microbenchmarks and the scripts
used for the Windows performance baseline in [RESULTS.md](RESULTS.md). Nothing here is part of
the product workspace or its CI gate.

| path | what it does |
|---|---|
| `benches/features.rs` | criterion: every importer, geometry op, scanner stage, DSP node, graph compile/eval, control codec, audio helper |
| `benches/sim.rs` | criterion: the five scope profiles (grayscale path), CRT one-shot vs cached tables at 256/512/1024², analog chain and beam deposit stages |
| `benches/project.rs` | criterion: `showcase.owb` parse, engine build, `frame_at` at one beat per cue kind |
| `benches/order.rs` | criterion: stroke ordering (#38) on the 500 / 1 000 / 5 000-stroke scatter and text-like fixtures |
| `examples/order_fixtures.rs` | travel after every ordering stage (naive → NN → 2-opt → Or-opt → 3-opt → ILS) + plan time for those fixtures — the table in `RESULTS.md` |
| `examples/dhat_smoke.rs` | dhat heap profile of text → fit → scan → `render_rgb` 512² |
| `cli_matrix.sh` | hyperfine over the `owb` CLI subcommands (20 commands, outputs to `results/cli/`) |
| `gui_profile.py` | drives `owb-gui` over CDP (port 9222): interactive steps, V8 CPU profile, trace, metrics, the performance-budget rows (frame cadence, per-frame split, steady-state UI cost, paused-edit latency), optional `--cc-probe`, `--self-test` |
| `analyze_samply.py`, `symbolize_samply.py` | symbolise samply's Windows RVAs with dbghelp (local PDB) and print self-time tables |
| `summarize_criterion.py`, `summarize_hyperfine.py`, `summarize_dhat.py` | collect raw tool outputs into `results/*_summary.{md,json}` |
| `fixtures/demo.osc`, `fixtures/demo_graph.json` | small inputs for `owb osc render` / `owb run` in the CLI matrix |

## Run

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cd perf

# microbenchmarks (~95 benchmarks, ~12 min; run alone)
cargo bench --bench project && cargo bench --bench features && cargo bench --bench sim && cargo bench --bench order
python summarize_criterion.py

# ordering stage table (issue #38): 500 / 1 000 / 5 000-stroke fixtures, travel + ms
cargo run --release --example order_fixtures

# heap
cargo run --release --example dhat_smoke   # writes dhat-heap.json
python summarize_dhat.py

# CLI wall-clock (from the repo root; hyperfine is native Windows, the script hands it C:/ paths)
bash perf/cli_matrix.sh && python perf/summarize_hyperfine.py

# GUI: launch with the WebView2 debug port and the telemetry log, then drive
#   WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS="--remote-debugging-port=9222" \
#   OWB_GUI_PROFILE_LOG=perf/results/gui/profile.jsonl \
#   app/src-tauri/target/release/owb-gui.exe &
OWB_GUI_PROFILE_LOG=perf/results/gui/profile.jsonl python perf/gui_profile.py

# same pass, pointing at an existing log and checking against a 60 fps target
python perf/gui_profile.py --log perf/results/gui/profile.jsonl --target-fps 60

# MIDI CC latency probe (needs a MIDI input port + a bound parameter; skips cleanly otherwise)
python perf/gui_profile.py --cc-probe
python perf/gui_profile.py --cc-probe=echo

# CI-able: synthetic JSONL + metrics assertions, stdlib only, no browser or app
python perf/gui_profile.py --self-test
python perf/gui_profile.py --help
python perf/gui_profile.py --step-ids          # DOM ids the interactive pass drives

# CPU sampling (needs Administrator; one elevated batch)
cargo build --profile profiling -p owb-cli      # target/profiling/owb.exe (+ .pdb)
samply record -n -s -o perf/results/samply/render.json.gz -- target/profiling/owb.exe render --text HELLO --frames 30 --out x.png --wav x.wav
python perf/symbolize_samply.py && python perf/analyze_samply.py
```

Notes:
- `samply` on Windows records through ETW and asks for elevation on every launch — run it from
  one elevated batch, not from the interactive shell. `--save-only` (`-s`) output stores raw RVAs;
  `symbolize_samply.py` resolves them against the `--profile profiling` PDB next to the exe.
- `hyperfine` runs commands through `cmd.exe`: give it `C:/…` paths (`cygpath -m`), not MSYS `/c/…`.
- Criterion spends ~3 s warm-up + ~5 s per benchmark; don't run anything else meanwhile.
- `results/` and `target/` are not committed (regenerate with the commands above).

## `gui_profile.py`

The interactive pass keeps its original artefacts (`gui_profile.json` with `steps`,
`play_perf_delta`, `js_profile_play`, `trace_pause_exposure`, `save_png`, `perf_metrics_end`,
plus `js_profile_play.json.gz` and `trace_pause_exposure.json.gz`) and adds a `performance`
object with the budget rows below.

| flag | what it does |
|---|---|
| `outdir` (positional, optional) | output directory for `gui_profile.json`, the `.json.gz` artefacts and `cc_probe.json` (default `perf/results/gui`) |
| `--log PATH` | `OWB_GUI_PROFILE_LOG` JSONL path for the frame-cadence and per-frame rows (default `$OWB_GUI_PROFILE_LOG` when set) |
| `--target-fps FPS` | preview target used for the frame-period p95 budget check (default 60) |
| `--cc-probe [midi\|echo]` | run only the MIDI CC latency probe and exit. `midi` (default) drives a CC at 20 Hz into a bound parameter for 2 s; `echo` injects the preview-header CC echo and measures the UI-side arc lag |
| `--self-test` | run the inline synthetic JSONL + metrics assertions without a browser or the app (stdlib only) and exit 0 on success |
| `--step-ids` | print the interactive step table (what each step does and the DOM ids it drives) and exit |
| `--port N` | CDP remote-debugging port (default 9222) |

### Telemetry line shapes

The log is one JSON object per line (`profile_note` appends the front-end's batched lines). The
parser accepts both shapes and ignores blank/unparseable lines:

- the flat per-frame line: `ts, frame, playing, res, simRes, look, profile, mime, backendMs,
  evalMs, crtMs, encodeMs, advanceMs, imageBytes, ipcMs, applyMs, decodeMs, drawMs, liveFps,
  debugBytes`;
- the preview-transport line: the same fields plus `transportMs` (send→receive from the header's
  `sentAtMs` stamp, #50) and `handleMs` (JS work in the channel callback) and an optional nested
  `header` object (`header.fps`, `header.frame`, `header.imageBytes`, `header.previewRes`,
  `header.simRes`, `header.sentAtMs`). Older lines carrying `ipcMs` / `sendMs` (both callback
  handling, mislabelled as transport) are still parsed as the legacy shapes.

Common aliases (`t`/`time`/`timestamp`, `frameIndex`, `totalMs`, `frameBytes`, `fps`) are also
accepted. Frame-cadence and per-frame rows use the playback lines (`playing: true`), split into
runs at `playing: false`; a log with no `playing` field treats every line as playback.

### What each row means (`gui_profile.json` → `performance`)

| row | what it measures |
|---|---|
| `log` | the JSONL actually read: `path`, `lines_parsed`, `lines_bad`, `detected_fields` (`ipcMs` / `sendMs` / `header` / `transportMs` / `handleMs`), or a `skip` / `error` when no log is available |
| `frame_cadence` | frame-period `mean` / `p50` / `p95` in ms over the playback window and the **achieved fps** from the timestamps (`fps_source: "timestamps"`; falls back to the reported `header.fps` / `fps` / `liveFps` when the log has no timestamps). Also reports the rolling reported fps series |
| `frame_budget` | per-frame budget split, each as `mean` / `median` / `p95` (and `min` / `max` / `n`): `backendMs` (`backendMs` or `totalMs`), `transportMs` (`transportMs` from the header's `sentAtMs` stamp when present; legacy fallback `sendMs`, then `ipcMs`), `handleMs` (`handleMs`, else the legacy `ipcMs`; `ipcMs` and `sendMs` are also reported separately when the log has them), `drawMs`, and `imageBytes` (top-level `imageBytes` or `header.imageBytes`) |
| `steady_state` | `Performance.getMetrics` deltas over the 4 s playback window: `layouts` and `layouts_per_s`, `recalcs` and `recalcs_per_s`, `layout_ms`, `recalc_style_ms`, `script_ms`, `task_ms`, `task_pct` (`TaskDuration` as % of the window), `js_heap_kb` + byte delta, `nodes_delta`; `budget` flags for 0 layouts/s, 0 recalcs/s and TaskDuration ≤ 10 % |
| `paused_edit` | one screen-class edit (`look.exposure`) and one signal-class edit (`xform.rz`, rotate) timed end-to-end in the page: `performance.now()` from the edit until the next frame is applied. Uses the page's frame hooks when present (`window.__owbPerf` / `window.__owbTest` frame counter, or an `owb:frame-applied` event) and falls back to the DOM readouts (`#mTotalMs`, `#mCrtMs`, `#mAdvanceMs`, `#mApplyMs`, `#mTransportMs`, `#mHandleMs`); reports `exposure_ms`, `rotate_ms` and the method |
| `budget_checks` | the measured rows compared with the budgets table below (`ok` / `OVER`), printed after the pass |

`--cc-probe` writes `cc_probe.json`: `mode`, `skipped`, `skip`, and when it ran, `summary`
with `frames_behind` (frames between each injected CC and the frame where the knob value first
reflects it), `arc_lag_ms` (the page's exposed arc lag when present, else the measured UI-side
lag), `arc_lag_source`, `frame_counter` (`frame-counter` or `raf`), plus the raw per-sample
`values` / `changed` / `frames_behind` / `lag_ms` / `arc_lag_page`. The probe never shells out
to virtual-MIDI tools: `midi` mode asks the app for its MIDI input ports (`midi_ports`, then
`live_ports`) and skips cleanly with `skip: no MIDI input port` when there are none; `echo`
mode uses the page hook `injectCcEcho(id, value)` (the preview header `cc` echo) and skips with
`skip: no CC echo injection hook` when the page does not provide one. The probe also skips
cleanly when no CDP page is reachable.

### Budgets the GUI is measured against

| path | budget |
|---|---|
| knob drag → value printed on screen | **≤ 1 frame** (16.7 ms at 60 fps) — local optimistic update, no round trip |
| MIDI CC → visual change (arc + LCD + preview frame) | **≤ 2 frames (33 ms)** end-to-end from the MIDI callback |
| MIDI CC → audible change (Rack play) | **≤ 1 audio block + 5 ms ramp**, no zipper, no click |
| live preview sustained, 256² preview / 512² sim scope | **60 fps**, p95 frame period ≤ 1.25 × target; render ≤ 9 ms + transport ≤ 5 ms + draw ≤ 2 ms |
| live preview at 512² preview / 512² sim | ≥ 30 fps (state the achieved number in the status strip) |
| steady-state per-frame UI cost | **0 layouts, 0 style recalcs, 0 DOM writes** except changed text; main-thread TaskDuration **≤ 10 %** of a core at 60 fps |
| paused screen-class (look) edit → new frame | **≤ 20 ms** |
| paused signal-class edit → new frame, modulating | **≤ 40 ms** (fast seek), exact convergence when idle |
| preview transport per frame (XFER) | **≤ 5 ms** send→receive at 256² RGBA (262 KB), **one** message, no request round-trip; JS callback work (HANDLE) is reported separately |
| memory | flat JS heap and Rust RSS over 60 s playback; zero per-frame allocations on either side |
| audio under preview load | 0 underruns while preview drops frames (preview is droppable, audio never) |

### Result rows for `RESULTS.md` (template — fill at the laptop run)

`gui_profile.py` does not edit `RESULTS.md`; paste these two rows into its GUI section with the
numbers from `gui_profile.json` → `performance` and `cc_probe.json`.

**Live preview — 256² preview / 512² sim, scope look**

| metric | budget | measured | ok |
|---|---|---:|---|
| frame period p50 / p95 | 16.7 ms / ≤ 20.8 ms (1.25× target) | `frame_cadence.period_ms` p50 / p95 | |
| achieved fps | 60 fps | `frame_cadence.fps` | |
| backend ms (mean / median / p95) | ≤ 9 ms | `frame_budget.backendMs` | |
| transport ms (mean / median / p95) | ≤ 5 ms at 256² RGBA (262 KB) | `frame_budget.transportMs` | |
| draw ms (mean / median / p95) | ≤ 2 ms | `frame_budget.drawMs` | |
| bytes per frame | 262 144 (256² RGBA) | `frame_budget.imageBytes` | |
| layouts / style recalcs | 0 / 0 per second | `steady_state.layouts_per_s` / `recalcs_per_s` | |
| TaskDuration | ≤ 10 % of a core at 60 fps | `steady_state.task_pct` | |
| paused exposure edit → frame | ≤ 20 ms | `paused_edit.exposure_ms` | |
| paused rotate edit → frame | ≤ 40 ms (fast seek) | `paused_edit.rotate_ms` | |

**CC-modulated Rack (`--cc-probe`)**

| metric | budget | measured | ok |
|---|---|---:|---|
| MIDI CC → visual change | ≤ 2 frames (33 ms) | `cc_probe.json` `summary.frames_behind` median / p95 and `summary.arc_lag_ms` | |
| MIDI CC → audible change | ≤ 1 audio block + 5 ms ramp | hardware / Rack-play check (not in this script) | |
