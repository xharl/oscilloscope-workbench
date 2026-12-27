#!/usr/bin/env bash
# CLI feature matrix: hyperfine over every owb subcommand (release binary).
# Usage: bash perf/cli_matrix.sh [outdir]      (ROOT = repository root)
# Env: RUNS (default 5), WARMUP (default 1)
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OWB="$(cygpath -m "$ROOT/target/release/owb.exe")"
OUT="${1:-$ROOT/perf/results/cli}"
mkdir -p "$OUT"
cd "$ROOT" || exit 1

# hyperfine is a native Windows program and runs commands through cmd.exe:
# hand it C:/ paths, not MSYS /c/ ones.
OUTW="$(cygpath -m "$OUT")"

RUNS="${RUNS:-5}"
WARMUP="${WARMUP:-1}"

bench() {
  local name="$1"; shift
  echo "########## $name"
  hyperfine --style basic --warmup "$WARMUP" --runs "$RUNS" \
    --export-json "$OUTW/$name.json" "$@" 2>&1 | tail -9
}

bench selftest "$OWB selftest"
bench render_text "$OWB render --text HI --out $OUTW/r_hi.png --wav $OUTW/r_hi.wav"
bench render_text_oracle "$OWB render --text HI --look oracle --out $OUTW/r_hi_o.png"
bench render_text_frames10 "$OWB render --text HI --frames 10 --out $OUTW/r_hi10.png --wav $OUTW/r_hi10.wav"
bench sim "$OWB sim $OUTW/r_hi.wav --out $OUTW/r_hi_sim.png"
bench sim_oracle "$OWB sim $OUTW/r_hi.wav --look oracle --out $OUTW/r_hi_sim_o.png"
bench convert_svg "$OWB convert tests/data/showcase/assets/logo.svg --out $OUTW/c_logo.png --wav $OUTW/c_logo.wav"
bench convert_svg_512 "$OWB convert tests/data/showcase/assets/logo.svg --res 512 --out $OUTW/c_logo512.png"
bench convert_dxf "$OWB convert tests/data/showcase/assets/board.dxf --out $OUTW/c_board.png"
bench convert_gcode "$OWB convert tests/data/showcase/assets/toolpath.gcode --out $OUTW/c_tp.png"
bench convert_obj "$OWB convert tests/data/showcase/assets/gem.obj --out $OUTW/c_gem.png"
bench convert_raster "$OWB convert tests/data/showcase/assets/wave.png --out $OUTW/c_wave.png"
bench convert_csv "$OWB convert tests/data/showcase/assets/path.csv --out $OUTW/c_path.png"
bench run_graph "$OWB run perf/fixtures/demo_graph.json --frames 4 --out $OUTW/run --wav $OUTW/run.wav"
bench bench_cmd "$OWB bench --frames 10"
bench osc_render "$OWB osc render perf/fixtures/demo.osc --out $OUTW/osc.png --wav $OUTW/osc.wav"
bench project_play_dry "$OWB project play tests/data/showcase/showcase.owb --dry --frames 240"
bench project_render_png "$OWB project render tests/data/showcase/showcase.owb --out $OUTW/proj_b14.png --beat 14 --res 256"
bench project_render_wav "$OWB project render tests/data/showcase/showcase.owb --wav $OUTW/proj.wav"
bench play_list_devices "$OWB play --list-devices"
