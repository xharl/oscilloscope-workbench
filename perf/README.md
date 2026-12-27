# perf — profiling harness for owb

A side Cargo workspace (own lockfile, own `target/`) holding the microbenchmarks and the scripts
used for the Windows performance baseline in [RESULTS.md](RESULTS.md). Nothing here is part of
the product workspace or its CI gate.

| path | what it does |
|---|---|
| `benches/features.rs` | criterion: every importer, geometry op, scanner stage, DSP node, graph compile/eval, control codec, audio helper |
| `benches/sim.rs` | criterion: the five scope profiles (grayscale path), CRT one-shot vs cached tables at 256/512/1024², analog chain and beam deposit stages |
| `benches/project.rs` | criterion: `showcase.owb` parse, engine build, `frame_at` at one beat per cue kind |
| `examples/dhat_smoke.rs` | dhat heap profile of text → fit → scan → `render_rgb` 512² |
| `cli_matrix.sh` | hyperfine over the `owb` CLI subcommands (20 commands, outputs to `results/cli/`) |
| `gui_profile.py` | drives `owb-gui` over WebView2 CDP (port 9222): steps, V8 CPU profile, trace, metrics |
| `analyze_samply.py`, `symbolize_samply.py` | symbolise samply's Windows RVAs with dbghelp (local PDB) and print self-time tables |
| `summarize_criterion.py`, `summarize_hyperfine.py`, `summarize_dhat.py` | collect raw tool outputs into `results/*_summary.{md,json}` |
| `fixtures/demo.osc`, `fixtures/demo_graph.json` | small inputs for `owb osc render` / `owb run` in the CLI matrix |

## Run

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cd perf

# microbenchmarks (82 benchmarks, ~10 min; run alone)
cargo bench --bench project && cargo bench --bench features && cargo bench --bench sim
python summarize_criterion.py

# heap
cargo run --release --example dhat_smoke   # writes dhat-heap.json
python summarize_dhat.py

# CLI wall-clock (from the repo root; hyperfine is native Windows, the script hands it C:/ paths)
bash perf/cli_matrix.sh && python perf/summarize_hyperfine.py

# GUI: launch with the WebView2 debug port, then drive
#   WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS="--remote-debugging-port=9222" app/src-tauri/target/release/owb-gui.exe &
python perf/gui_profile.py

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
