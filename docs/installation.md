# Installation

How to get Oscilloscope Workbench onto a machine: the prebuilt beta packages, what each one
installs, the runtime requirements, and how to build from source.

Current beta: **v0.3.0-beta.1** (prerelease). Every artifact is listed on the
[Releases page](https://github.com/xharl/oscilloscope-workbench/releases) with a `.sha256`
checksum beside it. No binary is code-signed yet; signing and the remaining packaging gaps
(no MSI, no macOS artifacts) are tracked in [ROADMAP.md](../ROADMAP.md).

## Prebuilt packages

| platform | file | how to install | what you get |
|---|---|---|---|
| Windows x86_64 | `owb-0.3.0-beta.1-windows-x86_64-setup.exe` | Double-click and follow the wizard — per-user, no administrator prompt; Start Menu shortcut; uninstall from *Settings → Apps*. | `owb-gui.exe` (desktop app) |
| Linux x86_64, Debian/Ubuntu | `owb-0.3.0-beta.1-linux-x86_64.deb` | `sudo apt install ./owb-0.3.0-beta.1-linux-x86_64.deb` (apt pulls the WebKitGTK runtime). | `/usr/bin/owb-gui`, desktop entry and icons (no CLI) |
| Linux x86_64, other distros | `owb-0.3.0-beta.1-linux-x86_64.AppImage` | `chmod +x owb-0.3.0-beta.1-linux-x86_64.AppImage && ./owb-0.3.0-beta.1-linux-x86_64.AppImage` — needs FUSE 2 (`libfuse2` / `fuse2`). | `owb-gui` (bundles WebKitGTK and GTK 3) |
| Linux x86_64, portable | `owb-0.3.0-beta.1-linux-x86_64.tar.gz` | Extract and run; nothing to install. | `owb` (CLI) + `owb-gui`, licenses, README |
| Windows x86_64, portable | `owb-0.3.0-beta.1-windows-x86_64.zip` | Extract and run; nothing to install. | `owb.exe` + `owb-gui.exe`, licenses, README |

The installers install the desktop app only. The `owb` command-line tool ships in the two
portable archives.

## Verify the download

Every file has a `.sha256` beside it. Check it before running anything:

```sh
# Linux portable archive
tar -xzf owb-0.3.0-beta.1-linux-x86_64.tar.gz
cd owb-0.3.0-beta.1-linux-x86_64
sha256sum -c ../owb-0.3.0-beta.1-linux-x86_64.tar.gz.sha256
./owb selftest                     # -> ALL PASS (9/9)
./owb render --text HELLO --out hello.png --wav hello.wav
./owb-gui
```

```powershell
# Windows (PowerShell)
Get-FileHash .\owb-0.3.0-beta.1-windows-x86_64.zip -Algorithm SHA256
# compare with the value in the .sha256 file beside it
```

`owb selftest` is the acceptance gate: the simulator against the analytic oracle in
`tests/data/numbers.json`. A pass means the binary on this machine renders the same way it
did on the build host.

## First launch

- **Windows SmartScreen** shows *Windows protected your PC* because the installer is not
  code-signed: *More info → Run anyway*. The `.sha256` beside the file is what proves it is
  the exact archive published on the Releases page.
- **WebView2 runtime** is required by `owb-gui.exe`. It is preinstalled on Windows 11 and
  usually present on Windows 10 via Edge; the installer fetches it only when the machine
  lacks it.
- **Linux AppImage** needs FUSE 2 (`libfuse2` on Debian/Ubuntu, `fuse2` on Fedora).

## Runtime requirements

| | requirement |
|---|---|
| Linux glibc | 2.35 or newer (the release is built on `ubuntu-22.04`; covers Ubuntu 22.04+, Debian 12+, RHEL 9) |
| Linux audio out (`owb play`, the Rack's audible play) | ALSA — `libasound2` |
| Linux desktop GUI | WebKitGTK 4.1 + GTK 3 (`libwebkit2gtk-4.1-0`, `libgtk-3-0`, `libayatana-appindicator3-1`, `librsvg2-2`); the `.deb` declares them, the AppImage bundles them |
| Windows audio / MIDI | WASAPI and WinMM, built into the OS |
| Video export (MP4) | `ffmpeg` on `PATH` — optional; `owb render --video`, `owb project render --video` and the GUI Render sheet need it |
| Physical oscilloscope | a stereo output (sound card line-out or interface) wired to the scope's X and Y inputs — L = X, R = Y |

## Build from source

Rust 1.80+; `rust-toolchain.toml` pins the stable channel with `rustfmt` and `clippy`. The
workspace (`crates/` + `owb-cli`) and the desktop app (`app/src-tauri/`, its own workspace
with its own committed `Cargo.lock`) are built separately.

**Linux (Debian/Ubuntu)**

```sh
sudo apt-get install -y build-essential pkg-config libasound2-dev \
  libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
  librsvg2-dev libsoup-3.0-dev

cargo build --release -p owb-cli                  # -> target/release/owb
cd app/src-tauri && cargo build --release         # -> target/release/owb-gui
```

No root? `scripts/alsa-dev.sh` extracts the ALSA dev headers into a user prefix and prints
the `PKG_CONFIG_PATH` line to export (CLI only — the GUI still needs the webkit dev
headers).

**Windows (MSVC toolchain, Build Tools, WebView2)** — [windows.md](windows.md).

**Optional features**

| feature | how | needs |
|---|---|---|
| NDI output for the Stage surface | `cd app/src-tauri && cargo build --release --features ndi` | Rust 1.88 and the NDI 6 runtime installed at run time |
| Ableton Link backend (library only) | `cargo build -p owb-control --features link` | nothing extra (pure-Rust `ablink`) |

### The gate (what CI checks)

```sh
cargo fmt --all -- --check
cargo test --workspace
cargo test -p owb-control --features link
cargo run -q -p owb-cli -- selftest
cargo run -q -p owb-cli --example crt_profile -- --res 256 --reps 1 --quick
( cd app/src-tauri && cargo test --no-fail-fast )
```

CI runs this on Linux and Windows (`.github/workflows/ci.yml`); the GUI release link is
`workflow_dispatch`-only, and docs-only changes run no CI at all. `crt_profile` must stay
within 1 LSB at 512² / 2 LSB at 1024² and `owb selftest` at `ALL PASS (9/9)`. See
[CONTRIBUTING.md](../CONTRIBUTING.md) for the ground rules and
[release.md](release.md) for how the archives and installers are cut.
