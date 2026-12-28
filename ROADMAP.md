# Roadmap

Oscilloscope Workbench v0.3.0-beta.1 is a working headless core + CLI + desktop workbench.
Directions for the next releases:

## Next (0.2)

- **GUI live wiring — done** (verified on Windows for WASAPI output and the OSC verbs, #31):
  audio-device playback from the GUI (cpal sink), MIDI clock input, and an OSC listener on the
  `/owb/session/*` verbs, with session state shown in the UI. Left: a DAW MIDI-clock check on a
  host with a MIDI port (the test machine has none), and making the MIDI dependency optional so
  Linux GUI builds do not need ALSA headers (CI installs `libasound2-dev`).
- **Live surfaces — instrument + show — implemented** (`owb-instrument`,
  `owb-show-plug`, `owb-react`, `owb scope`, `owb show --tap`; docs in
  [docs/instrument.md](docs/instrument.md) and [docs/live.md](docs/live.md), design in
  [docs/live-design.md](docs/live-design.md)): a playable CLAP instrument (notes →
  pitch/image, CC/automation from the shared parameter registry), the `.owb` as a VJ show
  (scene/parameter triggers, quantised launches, audio tap), an `owb-show` plugin
  following the DAW transport, and the chrome-less Stage view; UI trimmed to three
  surfaces (Rack / Timeline / Stage). The embedded in-plugin editor windows stay deferred
  (D7/D9): the plugins ship the host-free preview core and `owb scope` is the standalone
  preview window. Hardware verification (real CLAP host, audio device, MIDI controller)
  is tracked in #31.
- **Installers — NSIS + `.deb` + `.AppImage` shipped** (`release.yml`, v0.3.0-beta.1): per-user
  NSIS setup `.exe` (no admin prompt, Start Menu shortcut, WebView2 bootstrapper when missing),
  Debian/Ubuntu `.deb`, AppImage. Left: MSI (WiX) and code signing — SmartScreen warns until the
  Windows binaries are signed.
- **Windows re-measure** — re-profile the GUI and simulator on an 8-thread Windows laptop and
  refresh `perf/RESULTS.md`.
- **Windows binaries signed** and release provenance (checksums are published per archive).

## Later

- **Ableton Link** — the `link` feature of `owb-control` (`LinkPeer` over the pure-Rust `ablink`
  backend) follows a session's tempo, beat and transport; wire the CLI and GUI transports to a
  Link clock.
- **Real-scope calibration** session (harness exists; needs a physical oscilloscope).
- **GUI polish** — `.osc`-layer editing, cue reorder, oracle preview in the project screen,
  live re-render tuning.
- **More importers / graph nodes** driven by user requests.
- **macOS** — untested; the Tauri app should build, no artifacts are produced.

## Non-goals

- Being a DAW or a full vector editor: the renderer is a deterministic file → geometry →
  scan → phosphor-energy pipeline, and the GUI exposes its controls.
- Replacing real oscilloscope hardware calibration.

See `CHANGELOG.md` for what has already landed.
