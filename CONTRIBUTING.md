# Contributing to Oscilloscope Workbench

Thanks for taking a look. This is a small, self-contained Rust workspace plus a Tauri v2 desktop
app; the build gate is strict (formatting, tests, simulator self-test, CRT accuracy), so a change
is "done" only when all of it passes locally as CI runs it.

## Getting set up

**Linux (Debian/Ubuntu)**

```sh
sudo apt-get install -y build-essential pkg-config libasound2-dev \
  libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
  librsvg2-dev libsoup-3.0-dev
```

No root? `scripts/alsa-dev.sh` unpacks the ALSA headers into a user prefix (for the CLI);
print-and-export the line it emits.

**Windows** — Rust (MSVC toolchain), Build Tools, WebView2 runtime: see
[docs/windows.md](docs/windows.md).

## The gate

```sh
cargo fmt --all -- --check
cargo test --workspace
cargo run -q -p owb-cli -- selftest
cargo run -q -p owb-cli --example crt_profile -- --res 256 --reps 1 --quick
# app workspace (own Cargo.lock):
cd app/src-tauri && cargo test --no-fail-fast
```

CI (`.github/workflows/ci.yml`) runs exactly this on Linux and Windows. The CRT accuracy line
printed by `crt_profile` must stay within **1 LSB @ 512² / 2 LSB @ 1024²** against the
pre-optimisation replica; `owb selftest` must stay `ALL PASS (9/9)`.

## Ground rules

- **Byte-identity is a contract.** The simulator, scan, morph and composite paths have byte-level
  parity tests (`fresh == paused`, `direct == sequential`, `render_with_into == render_with`,
  `issue_*_*` tests). An optimisation is accepted only with bit-identical output; a deliberate
  behaviour change must be opt-in and documented.
- **Never weaken a test.** If a test encodes behaviour you are changing, update it knowingly and
  say so in the commit message / PR.
- **Public APIs live in the crate sources** (`crates/*/src/*.rs`) — additive changes are fine;
  keep public items documented and note signature changes in the pull request.
- **No new dependencies without a reason**; keep the dependency tree small. The app cannot add
  audio/MIDI crates that pull system libraries unconditionally (see `#31` in ROADMAP).
- **The simulator is the display**: changes to the beam/phosphor model must keep `selftest`
  green and the calibration numbers in [docs/calibration.md](docs/calibration.md) honest.
- Don't commit build outputs (`target/`, `app/src-tauri/target/`) or scratch files.

## Pull requests

- Small, focused commits; reference the issue you are fixing.
- State what you measured (hardware/box, release or debug profile, ratios rather than absolute
  timings when on a shared box).
- If you change perf numbers quoted in `perf/RESULTS.md`, append a dated section instead of
  rewriting the old table.

## Reporting issues

Use the templates under `.github/ISSUE_TEMPLATE/`. For bugs, include the `owb` command line or
the GUI step, the file you rendered (or a minimal one), and the `owb selftest` output.

## License

By contributing you agree your contributions are licensed under MIT OR Apache-2.0 (see
`LICENSE-MIT`, `LICENSE-APACHE`).
