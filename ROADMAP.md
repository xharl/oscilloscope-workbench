# Roadmap

Oscilloscope Workbench v0.3.0-beta.1 is a working headless core + CLI + desktop workbench.
Directions for the next releases:

## Next (0.2)

- **GUI live wiring — done** (verified on Windows for WASAPI output and the OSC verbs, #31):
  audio-device playback from the GUI (cpal sink), MIDI clock input, and an OSC listener on the
  `/owb/session/*` verbs, with session state shown in the UI. Left: a DAW MIDI-clock check on a
  host with a MIDI port (the test machine has none), and making the MIDI dependency optional so
  Linux GUI builds do not need ALSA headers (CI installs `libasound2-dev`).
- **Live surfaces — show + tap — implemented; CLAP plugins retired**: the `.owb` as a VJ show
  (scene/parameter triggers, quantised launches, `owb show --dry`, an audio tap via
  `owb show --tap` and the `owb-react` feature extractor), the standalone `owb scope` preview
  and the chrome-less Stage view; the UI is trimmed to three surfaces (Rack / Sequencer /
  Stage). The CLAP instrument, show and mixer plugins are retired — DAW control is
  protocol-level (MIDI CC, OSC, MIDI clock, audio in/out) and the plugin crates are removed.
  Hardware verification (audio device, MIDI controller, a real capture device) stays on the
  laptop checklist.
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
- Shipping a CLAP/VST plugin: external control is protocol-level — MIDI CC bindings, OSC
  (`/owb/session/*`, `/owb/param/*`), MIDI clock, and audio in/out.

See `CHANGELOG.md` for what has already landed.
