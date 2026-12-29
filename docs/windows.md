# Windows build — MSVC, WASAPI, WinMM

How to build and run the workbench on Windows: prerequisites, the headless CLI,
real audio output through WASAPI, MIDI input through WinMM, the desktop GUI, and what breaks.

Status: the `windows` CI job (`windows-latest`) builds, tests and smoke-runs everything; the
artifacts were first run on real Windows hardware on 2026-12-25 (§10) — GUI, WASAPI output,
WinMM port list, `selftest`, `crt_profile`. Numbers and paths below are from the Linux build
unless marked (§7, §10); the code is portable (cpal/MIDI via the host backend, no `cfg(unix)`
in `crates/`).

## 1. Prerequisites

| what | why | how |
|---|---|---|
| **rustup + `stable-x86_64-pc-windows-msvc`** | the whole workspace | `winget install Rustlang.Rustup` (or rustup.rs), then in a new shell: `rustup default stable-msvc`. `rust-toolchain.toml` pins channel `stable` with `rustfmt`+`clippy`. |
| **Visual Studio Build Tools 2022** with *Desktop development with C++* | `link.exe`, the Windows SDK, C headers the MSVC target needs — **no Build Tools = no link** | `winget install Microsoft.VisualStudio.2022.BuildTools --override "--wait --quiet --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"` |
| **WebView2 runtime** | the Tauri GUI only; **preinstalled on Windows 11**, on Windows 10 usually present via Edge | `winget install Microsoft.EdgeWebView2Runtime` if missing |
| Git for Windows (optional) | a bash shell for the Linux-shaped commands in this repo's docs | `winget install Git.Git` |
| ffmpeg (optional) | only `--video out.mp4` | `winget install Gyan.FFmpeg`; put it on `PATH` |
| loopMIDI or a hardware interface (optional) | a virtual MIDI cable to drive `owb project play --clock midi` without hardware | tevirtualmidi.com |

Do **not** use the `-gnu` target for the real build: the check was done against
`x86_64-pc-windows-gnu` because that is the target available from a Linux host, but MSVC is the
supported Windows toolchain here (the linker, the SDK and the CI runner all assume it).

The Linux-side substitute for the app is **check-only** — it type-checks the GUI crate and its
tests against the Windows target but links and runs nothing (no linker for `-gnu` on this host,
and the native Linux build would need `glib-2.0`/`gtk` dev headers it does not have):

```sh
# put a local `windres` stub first on PATH (a few lines: writes an empty -o file)
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
cd app/src-tauri && cargo check --target x86_64-pc-windows-gnu --tests
```

The stub (`x86_64-w64-mingw32-windres`, 11 lines, writes an empty `-o` file) only satisfies
`tauri-winres`' resource step during the check; it is scratch tooling, never committed and never
referenced by the repo. Running the 9 tests for real is the `windows` job's job (§8).

Check the toolchain in a fresh PowerShell/`cmd` window:

```bat
rustc --version && cargo --version
where link
```

## 2. Build the workspace (headless CLI)

`app/` is excluded from the root workspace and carries its own `Cargo.lock`; the root build is
the eleven core crates plus `owb-cli`. Both `Cargo.lock` files are committed — keep them.

```bat
git clone https://github.com/xharl/oscilloscope-workbench.git owb
cd owb
cargo build --release --workspace
```

The binary lands at **`target\release\owb.exe`**. Release is the only profile worth running: the
workspace sets `lto = "thin"`, `codegen-units = 1` for the CRT/beam hot loops, so a full
release link takes **~5–10 min the first time** and seconds afterwards; a debug build is ~10×
slower at runtime and pointless for timing.

```bat
target\release\owb.exe --help
target\release\owb.exe selftest          :: 9/9 against tests\data\numbers.json
cargo test --workspace                   :: 840 tests; audio tests skip with no device
```

`selftest` is the acceptance gate — the simulator against the analytic oracle in
`tests/data/numbers.json`; add `--golden DIR` to also write the golden rasters for comparison.

## 3. Render on the virtual scope

```bat
target\release\owb.exe render --text HELLO --out hello.png --wav hello.wav
target\release\owb.exe sim hello.wav --out hello-sim.png
target\release\owb.exe bench --frames 10
```

`render` defaults to the photoreal CRT look (`--look scope`, P31 phosphor, graticule, glass);
`--look oracle` gives the grayscale raster the self-tests compare. `--profile` picks one of
`ideal-dc`, `ac-soundcard-15.9hz`, `tek-2205-like`, `vectrex-like`, `dso-xy-like`; `--fs` /
`--fps` set the sample budget (`n = round(fs/fps)`, 96 kHz/60 fps = 1600 by default).

`bench` is the per-frame budget meter — the question the whole project asks is "does one frame
fit in 16.7 ms?"; on the Linux test laptop the answer for 1024² is "no" (see §7).

## 4. Real audio out — WASAPI

cpal's Windows host is **WASAPI**, so this is the same `owb play` path that drives ALSA on Linux.
Left channel = X, right channel = Y: wire the two outputs to the scope's X and Y inputs (or to
the sound card's line-out pair and a stereo → two-BNC cable).

```bat
target\release\owb.exe play --list-devices
target\release\owb.exe play hello.wav
target\release\owb.exe play hello.wav --device "Speakers (Realtek(R) Audio)" --trim-db -6 --loops 2
```

- `--device` takes the cpal device id **or** name; omit it for the default output.
- `--fps` must match the WAV's frame rate (60 by default), `--trim-db`/`--dc` go through the
  output chain (gain, DC blocker, limiter), `--loops <n>` repeats the WAV (default 1, `0` is a
  usage error — the CLI has no "forever").
- **Sample rate**: the WAV from `render` is 96 kHz. WASAPI *shared* mode (what cpal opens)
  requires the endpoint to accept a rate; when it does not offer the rate the sink now falls
  back to the device's default rate (or the nearest supported one) and resamples the stream
  stereo-linked on the producer side, printing
  `owb play: … does not offer 96000 Hz stereo; resampling 96000 -> 48000 Hz …`. Use
  `--no-resample` to get the hard error instead, `--buffer <frames>` for a fixed device buffer
  (`BufferSize::Fixed`, validated against what the device reports) and `--ring-ms <ms>` to size
  the SPSC ring (default: the device rate rounded up to a power of two — 682.7 ms at 48/96 kHz;
  the Rack play thread sizes its own ring from the frame instead, #35).
- **The Rack negotiates the rate before it builds (issue #39).** The live play thread asks the
  endpoint what rate it will accept (`CpalSink::negotiate_rate`) *before* it compiles a frame:
  on an endpoint that only runs 48 kHz the 96 kHz / 1600-sample request becomes 48 kHz / 800
  (`N = fs_device / fps`, the same 60 fps), the scan and its filters are built at the device's
  rate, and the sink opens at that exact rate — no producer-side resampling behind the scan.
  `rack_play_status.requestedFs` / `rateFallback` and the audio line
  (`· 48 kHz device (96 kHz requested)`) say when the device took a fallback. Only a caller
  whose frames are fixed at another rate (a WAV through `owb play`) still resamples.
- **Shared mode resamples and can skew L/R** through the Windows mixer APO chain. A phase-exact
  trace wants an exclusive-mode sink or ASIO (`docs/architecture.md` §2 error budget #1 and §15);
  the cpal sink is shared-mode only and has no exclusive-mode switch (#41), so for measurement
  work compare against `owb sim` on the same WAV rather than trusting the audio path's timing.

## 5. MIDI in — WinMM

midir uses the **WinMM** MIDI backend on Windows; no driver of its own. Ports are whatever
Windows lists — hardware interfaces and virtual cables alike.

```bat
target\release\owb.exe project play --list-ports
target\release\owb.exe project play demo.owb --clock midi --midi-port "loopMIDI Port 0"
target\release\owb.exe project play demo.owb --dry --frames 240      :: no device, no clock
```

`--clock midi` follows MIDI clock/start/stop from the chosen port (default: the first input);
`--list-devices` on the same command lists the cpal outputs. Without hardware, point a DAW or a
clock generator at the loopMIDI port. `--dry` runs the timeline with no audio device and no
MIDI — the way to smoke-test a project file on a machine with no rig attached.

## 6. The desktop GUI (`owb-gui.exe`)

Tauri v2 app: zero-build static frontend in `app/web/`, Rust engine in `app/src-tauri/`.
`bundle.active` is `true` in `tauri.conf.json`: `cargo build --release` links `owb-gui.exe` against
the WebView2 runtime already on the machine, and `cargo tauri build --bundles nsis` (Tauri CLI
2.13.x) also produces the NSIS setup `.exe` that `release.yml` publishes. A non-technical user
installs from that `.exe`: per-user (no administrator prompt), Start Menu shortcut, uninstaller
under *Settings → Apps*, WebView2 fetched only when missing.

```bat
cd app\src-tauri
cargo build --release
target\release\owb-gui.exe
```

`cargo run --release` does the same thing in one step. To run the app's 9 lib tests (engine
parity — `direct` vs `sequential`, `fresh` vs `paused`, graph eval, PNG export) use the debug
profile; no exe link is needed:

```bat
cd app\src-tauri
cargo test --no-fail-fast
```

The frontend is embedded at build time
(`frontendDist: ../web`), so the exe runs from anywhere; the icons in `app/src-tauri/icons/`
(including `icon.ico`, which `tauri-build`'s Windows resource step requires) are baked in.
First link is slower than the CLI — thin LTO with 4 codegen units over the whole Tauri stack.

What the window does (Scope/Debug views, rack, profiles, tube controls, transport, Analyze
panel, Open/Save JSON + Export PNG): [`../app/README.md`](../app/README.md) and
[`docs/gui.md`](gui.md). Audio-device playback, MIDI/OSC input and the `Go live` transport are
wired in the SEQ surface (§11); the CLI keeps its own `owb play` / `owb project play` paths.

## 7. What to expect for speed

Measured on the Linux test laptop (i7-3520M, 4 threads, `--release`, thin LTO + 1 CGU) — same
arithmetic, so treat these as the ballpark for a recent laptop CPU:

| measurement | value |
|---|---:|
| `CrtLook::render` 1024², tables built | 122.1 ms |
| `CrtLook::render_with`, tables cached | 46.5 ms (5.7×) |
| `ScopeSim::render_rgb` 1024² end-to-end | 63.2 ms (≈ 15.8 fps) |
| 512² `render_rgb` | 18.5 ms (≈ 54 fps) |
| budget for 30 fps at 1024² | 33.3 ms |

So: 512² is comfortable live, 1024² needs the cached-table path for anything interactive.
Measured on a Windows test laptop (i7-10875H, 16 threads, Windows 11, MSVC release): 512²
`render_rgb` 7.5 ms (≈ 133 fps), 1024² 22.7 ms (≈ 44 fps) with cached tables, one-shot
36.5 ms — see §10 below for the first-run measurements.

## 8. What CI runs on Windows

`.github/workflows/ci.yml` job `windows` (`windows-latest`, `timeout-minutes: 45`,
`defaults.run.shell: bash` = Git Bash), mirroring the Linux gate in the debug profile:
`cargo test --workspace` (also builds every bin and example), `owb selftest`, the
`crt_profile` harness at 256², a CLI smoke pair (`render --text HI` then `sim` on the WAV,
files in `$RUNNER_TEMP`, checked non-empty — no `file`/`ffprobe` on the runner), then
`cd app/src-tauri && cargo test --no-fail-fast` for the 9 GUI lib tests, and finally
`cd app/src-tauri && cargo build --release` for `owb-gui.exe`. No installer in CI — the NSIS
bundle runs in `release.yml` (tag pushes, and a manual dispatch of that workflow for a pre-tag
check).

The `GUI lib tests (app/src-tauri)` step exists because the root workspace `exclude`s `app/`, so
neither `cargo test --workspace` run in CI ever built those tests: they are the engine parity
gates (`direct.png_base64 == sequential.png_base64`, `fresh.png_base64 == paused.png_base64`,
graph eval, PNG export). It is a **debug** build — the lib tests need no GUI exe, so this is a
test-harness compile plus run, not a second Tauri release link — and it runs **before** the
release build so a red test fails the job in minutes instead of after the ~11 min link.
`--no-fail-fast` reports every failing test rather than stopping at the first. The
`Swatinem/rust-cache` `workspaces:` entry for `app/src-tauri -> target` covers it.

CI cost controls: `Swatinem/rust-cache` caches **both** cargo workspaces (root and
`app/src-tauri` — the cold Tauri release build is ~11 min, a warm cache is a re-link); a new
push cancels the superseded run (`concurrency`); docs-only pushes (`**.md`, `docs/**`) run no
CI. The gates run the debug profile on purpose: `selftest` is 0.04 s,
`crt_profile --quick` ~5 s, the CLI smoke ~2 s — the release profile (`codegen-units = 1`,
thin LTO) only made those builds ~45 s slower per job. The only release build left in CI is
`owb-gui.exe`. Measured ubuntu `test` job on a cache hit: **2 min 43 s** (41 s setup —
toolchain, ALSA apt, cache restore; 79 s tests incl. compile; 25 s CLI build + selftest;
10 s harness + smoke).

To reproduce exactly what the job does, from Git Bash on Windows:

```sh
cargo test --workspace
cargo run -q -p owb-cli -- selftest
cargo run -q -p owb-cli --example crt_profile -- --res 256 --reps 1 --quick
```

## 9. Troubleshooting

| symptom | cause / fix |
|---|---|
| `error: linker 'link.exe' not found` | Visual Studio Build Tools (or the *Desktop development with C++* workload) missing — install it, then open a **new** shell so `PATH`/`INCLUDE` come from the VS environment. |
| `error: failed to run custom build command for tauri-build` / `icon.ico … not found` | `app/src-tauri/icons/icon.ico` was deleted (it is committed, and `tauri-build` embeds it as the exe icon). Regenerate from `icons/icon.png`: `cargo install tauri-cli --locked`, then `cd app\src-tauri && cargo tauri icon icons\icon.png` (writes the whole set back into `icons\`), or write a multi-size `.ico` (16/32/48/256) with any icon tool. |
| `error: couldn't create a file … (os error 3)` / path length errors | `MAX_PATH` (260 chars). Enable long paths (`reg add HKLM\SYSTEM\CurrentControlSet\Control\FileSystem /v LongPathsEnabled /t REG_DWORD /d 1`) or clone into a short root such as `C:\owb`. The Rust target dir is deep: `target\release\build\<crate>-<hash>\out`. |
| release build takes 5–10 min, CPU pegged | expected: `lto = "thin"`, `codegen-units = 1` for the CRT/beam loops. Leave it; incremental rebuilds are seconds. Defender scanning `target\` makes it worse — exclude the repo folder. |
| `cannot start ffmpeg for … (is ffmpeg installed?)` | only `--video` needs it; install ffmpeg and put `ffmpeg.exe` on `PATH`, or export PNG+WAV instead. |
| `CpalSink: device … has no 2-channel configuration at 96000 Hz` | WASAPI shared mode is locked to the endpoint's format — the sink normally falls back to the device rate and resamples (a notice is printed); the error only appears with `--no-resample`, or when the device has no 2-channel configuration at any rate. Set the device's advanced default to 96 kHz (24-bit) for a native 96 kHz path, or render with `--fs 48000`/`--fs 44100`. |
| `CpalSink: no default output device (host reports none)` | no audio endpoint (RDP session, disabled device, or a laptop in a dock with the interface removed). `owb play --list-devices` shows what WASAPI actually offers; use the sim for visual work. |
| clicks/underruns on playback | close exclusive-mode apps (DAWs), raise the buffer by rendering at 48 kHz, drop `--trim-db`; the CLI prints its underrun/stream-error counters on exit. |
| `cargo: command not found` right after installing rustup | the installer only updates new shells' `PATH` — open a new terminal (`$env:Path` refresh) or log out/in. |
| `owb-gui.exe` starts and shows a blank window | WebView2 runtime missing (Windows 10 without Edge WebView2) — install it; the frontend is embedded, so a blank window is always the runtime, never a missing `web/` folder. |
| `cargo test --workspace` reports skipped audio tests | intended: the cpal tests skip when the host has no output device. |

## Known limits on this platform

- No code signing: the NSIS installer works (per-user, no admin prompt) but SmartScreen shows
  *Windows protected your PC* on first launch — *More info → Run anyway*. No MSI installer.
- WASAPI **shared** mode only (no exclusive/ASIO backend), so the audio path is not
  phase-exact — see §4. An exclusive-mode sink behind a device option is tracked as #41.
- The GUI's audio and MIDI paths are wired — **Go live** plays through WASAPI (verified
  2026-12-26, §11); MIDI clock needs a MIDI port and CC learn a MIDI controller; firing scene
  triggers from the UI is not wired yet (#24).
- The CLAP plugin crates were retired (#18); the `owb` CLI and the GUI are the product.

## 10. Verified on Windows (2026-12-25)

First run of the Windows artifacts on real hardware (issue #39). Host: a Windows test laptop —
Intel Core i7-10875H (8 cores / 16 threads, AVX2), 31.7 GB RAM, Windows 11 Pro 10.0.26300,
rustc 1.101.0 (stable-msvc), `--release` (thin LTO, 1 CGU).

| what | command | result |
|---|---|---|
| workspace tests | `cargo test --workspace` | before the fix: 845 passed, 1 failed of 846 (the `owb-audio` WASAPI test below, issue #44); with the fix: **846 passed, 0 failed** |
| selftest | `target\release\owb.exe selftest` | ALL PASS (9/9) |
| WASAPI devices | `owb play --list-devices` | `* Speakers (Realtek(R) Audio)  id=wasapi:{0.0.0.00000000}.{d7217a31-e55d-4bfc-8fc7-e9f82eec7f07}  default=48000 Hz 2ch F32` |
| WASAPI playback | `owb play hello.wav --loops 1` | opens the speakers at 96000 Hz stereo F32: `3 frames x 1600 samples x 1 pass`, `played 9600/9600 samples in 8 callbacks`, 0.050 s, 0 stream errors |
| WinMM ports | `owb project play --list-ports` | `no MIDI input ports reported by the host` (no MIDI interface on this laptop) |
| WinMM MIDI clock | `owb project play showcase.owb --clock midi --frames 30` | exit 1, clean error: `cannot follow the MIDI clock: no MIDI input ports: no MIDI device is connected` |
| GUI | `app\src-tauri\target\release\owb-gui.exe` | window opens, WebView2 renders the workbench (first frame drawn), title-bar icon visible (the original Windows capture was retired; current captures: `docs/images/owb-gui-rack.png`, `owb-gui-sequencer.png`) |
| crt_profile | `target\release\examples\crt_profile.exe --res 1024 --reps 5` and `--res 512 --reps 5` | numbers measured on this host (see §7) |

Notes:

- `--dry` and `--clock midi` are mutually exclusive (`--dry steps the internal clock
  deterministically; drop --clock midi`), so the MIDI clock path needs a real port; none on
  this host, and the error above is the expected one.
- The playback row quotes the **current** `owb play` summary: the counts are pluralised since
  #83 (`1 frame`, `1 pass` — not `1 frames`, `1 pass(es)`), so this `--loops 1` run ends
  `… x 1 pass`. The run itself was on a pre-#83 binary, which printed `x 1 pass(es)`.
- **Defect found**: `owb-audio::cpal_sink::tests::cpal_open_write_close_against_default_device`
  fails on this host — a fixed 100 ms sleep vs a cold WASAPI stream (open 668 ms, first
  callback 173 ms cold, 35–42 ms warm). Filed as issue #44; the fix landed
  and the suite is 846/846 green afterwards.
- GUI icon: `WM_GETICON(SMALL)` returns a valid HICON and the title-bar icon from
  `app/src-tauri/icons/icon.ico` (embedded by `tauri-build`) was visible in the earlier
  Windows capture (retired with the old UI). No taskbar capture: this 1536×864 desktop session shows
  no taskbar at all (checked with Win+D), so the taskbar button could not be photographed.

## 11. Live playback verified on Windows (2026-12-26, issue #31)

`owb-gui.exe` release build (`cargo build --release` in `app/src-tauri`, 2 min 24 s) and driven in the real window through the WebView2 CDP port (9222). The showcase
opened through the native *Open .owb* dialog (the file-name field of the dialog filled through
`WM_SETTEXT`, then `IDOK`) → `cold-start-showcase`, 9 cues, 68 beats, 9 table rows. The live
strip was then driven with real DOM input events (`#wbDry`, `#wbOscPort`, `#wbQuantise`,
`#wbLiveStart`, `#wbLiveStop`) and `live_status` polled every 150 ms.

**Dry run + OSC verbs** (`dry` checked, OSC 9123, quantise `now`, internal 120 bpm):

| what | observation |
|---|---|
| beat vs time | 0.200 → 4.900 in 2.350 s = **120.00 bpm** |
| frame cadence | 7 → 148 frames in the same span = **60.0 fps** |
| cue follows the beat | cue 0 `boot-title` → 1 `badge` (the beat crossed 4.0) |
| OSC `goto 5` | cue 5 `raster-scan`, beat 36.47, `oscMessages` 1, `lastMessage` `/owb/session/goto` |
| OSC `next` | cue 6 `waypoints`, beat 44.47, `oscMessages` 2 |
| OSC `prev` | cue 5 `raster-scan`, beat 36.47, `oscMessages` 3 |
| OSC `hold` | `held: true`, `state: "held"`, `oscMessages` 4; beat frozen 36.5 → 36.5 over 0.6 s |
| OSC `resume` | `state: "playing"`, `held: false`, `oscMessages` 5 |
| OSC `tempo 140` (f32) | `bpm: 140.0`, `oscMessages` 6 |
| OSC `transport 0` / `transport 1` | `stopped` (osc 7) → playing from head: cue 0, beat 0.47, bpm 120 (osc 8) |
| stop | `running: false`, 315 frames, `error: null` |

**Audio device (WASAPI)** (dry unchecked, OSC off, device = default, quantise `beat`):

| what | observation |
|---|---|
| `live_devices` | `"Speakers (Realtek(R) Audio)"  wasapi:{0.0.0.00000000}.{d7217a31-e55d-4bfc-8fc7-e9f82eec7f07}  isDefault: true` — the only output |
| Go live | `device: "\"Speakers (Realtek(R) Audio)\" (wasapi:…)"`, `underruns: 0`, `error: null`, `state: "playing"` |
| beat vs time | 0.068 → 5.934 in 2.935 s = **119.9 bpm** |
| frame cadence | 3 → 179 frames in the same span = **60.0 fps** |
| UI readout | `PLAYING · device · internal clock · 120.0 bpm · cue 1 boot-title · B1.83 · 56 frames · "Speakers (Realtek(R) Audio)" (wasapi:…)`; OSD `BOOT-TITLE` / `B1.83` (a second run: 56 frames, beat 1.83, cue 1) |
| stop | `running: false`, 69 frames, `underruns: 0`, `error: null` |

The original device-run screenshot was retired with the old UI; the current captures are under
`docs/images/` (`owb-gui-rack.png`, `owb-gui-sequencer.png`, `owb-gui-stage.png`).

**MIDI**: `live_ports` returns `[]` (no MIDI interface on this laptop). *Go live* with
`CLOCK = MIDI` is refused cleanly:

```
live: cannot follow the MIDI clock: no MIDI input ports: no MIDI device is connected
  available MIDI input ports: (none)
  live_ports lists them; clock "internal" plays without one
```

and the state stays `LIVE OFF` (`running: false`).

**Audible**: confirmed by ear on the laptop speakers (2026-12-26) while `cold-start-showcase`
looped in the workbench: `PLAYING · device · 120.0 bpm · cue 4 crystal`, 0 underruns.

**Not observed**: a DAW's MIDI clock 120 → 130 bpm (no MIDI port on this host), Linux/ALSA
audible playback. Linux GUI builds now run in CI (`app-linux` job, 39 GUI tests green).
