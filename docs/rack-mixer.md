# Rack mixer — channel A × channel B (design spec)

Status: **implemented** (rev 5, merged 2026-12-28; slice 3 landed with issue #11) — all three
slices are in: the registry rows `mix.gain_a` / `mix.gain_b` / `mix.xfade` / `mix.law`,
`owb-dsp::mix` (`FaderLaw`, `fader`, `db_to_gain`, `rack_gains`), the document `mix` block in
`.osc`/`.owb`, the Rack **G MIXER** panel, the audible `rack_play_*` thread with the 5 ms mute
ramp, the Render sheet's mixer line, and **slice 3 — stream capture**:
`owb-audio::capture` (`CaptureSource`, `input_devices`), the `audio_inputs` command, the
Rack's `STREAM` source row and the captured-frame preview while playing. Real-device
verification is the laptop checklist (`docs/laptop-test.md`, HW16–HW17).
Scope: the Rack's instrument-level mixer — channel A (the generator) × channel B (an audio
file or an audio input stream), per-channel gain, a crossfade fader with a **selectable
law**, the channel-B source, audible Rack play with a mute toggle, and the mixer state
saved in the **project (`.owb`) / oscillation (`.osc`) file**.

Rev 2 (Xavier, 2026-12-27): the crossfade **law is a choice**; the Rack plays **audibly by
default** through the configured output with a **mute** toggle; mixer state is **saved in
the `.owb` / `.osc` document** (not app settings).
Rev 3 decisions (Xavier, 2026-12-27): **`smooth` is the default law**; **the Show uses the
oscillation's mixer**; **`.osc` is the Rack's default save format** (`.owb` for projects);
**mute is remembered and saved in the files**; **the Render dialog uses the current mixer
settings** (no mix controls of its own).
Rev 4 (Xavier, 2026-12-27): **channel gains are in dB** (not linear `×`); a saved stream
device missing on the machine **falls back to the default input** with a visible note
(D7); stream capture (slice 3) was still to be scheduled at that point — O6 was resolved later
by issue #11 (§10.1, §11).
Rev 5 (Xavier, 2026-12-27): **mute applies everywhere** — live outputs, previews and
offline renders alike (D8).

This is not the Show's timeline music bed (`owb project render --music`, the Show live
panel): that stays. The arithmetic is shared (`owb_dsp::mix::mix_into`), the bed is
`owb_audio::music::MusicBed`.

## 0. What exists today (audited)

| piece | state |
|---|---|
| Rack generator | `owb_project::rack::rack_graph(req)` → `source → reflect → fit → xform → warp → project → scan`, one `Frame` (interleaved X/Y f32, `frame_samples(req)` samples at `fs` = 96 kHz) per frame index |
| Rack audio | the Rack's audible play thread (`rack_play_start`/`update`/`mute`/`stop`/`status`, driven by `G MIXER` and the `Space` transport) and `owb_cli::api::render_rack` (Render sheet WAV/MP4); `Space`/`#btnPlay` starts the preview and the play thread together |
| mixer arithmetic | `owb_dsp::mix::{MixGains, mix_into, RampedGains}` — `X[i] = x[i]·shape[0] + l[i]·music[0]`, `Y[i] = y[i]·shape[1] + r[i]·music[1]` |
| stereo bed | `owb_audio::music::MusicBed::load(path, fs)` — stereo WAV (16/24 PCM, 32f), resampled once, slice `k·n .. k·n+n` for frame `k` |
| capture (input) | `owb-audio::capture` — `CaptureSource::open(device, fs)` (cpal input stream → stereo ring at the device rate, stereo-linked resampler to `fs`, `read(&mut [f32]) -> CaptureRead` with underrun/overrun accounting, `status()`), `input_devices()` for the picker; no new dependency (`rtrb`, `cpal` already in the tree) |
| registry (`owb-params`) | no `mix.*` ids (`cam.* fit.* hatch.* inst.* look.* morph.* motion.* profile.* render.* resample.* scan.* select.* show.* source.* warp.* xform.*` exist) |
| documents | `.osc` = `Oscillation { name, profile, graph, motion, look, camera?, morph?, notes? }` (`owb.osc/1`); `.owb` = `Project` with an inline `oscillations` array of the same object; neither has a mixer block |
| Rack UI | left rail = SIGNAL block (Source + `RACK_LAYOUT`: Shape / Motion / Scan, `▸ 3D transform`, `▸ Advanced`) built from the registry; nothing mixer-shaped; the Rack's Save writes bare graph JSON |

## 1. The model (DECIDED)

The mixer is the instrument's output stage: after the generator produces the frame's XY
deflection (which *is* the audio), the mixer sums channel B into it and applies the gains.

```text
source → … → scan ──▶ frame A (X/Y, n samples) ─┐
                                                ├─▶ mixer ─▶ out (X/Y) ─▶ device / WAV / video
 file | input stream ─────▶ channel B (L/R) ────┘
```

- **Channel A** is always the generator (`rack_graph` output).
- **Channel B** is `none`, a **file** (stereo WAV) or a **stream** (an audio input device:
  sound-card line-in, or a DAW's output seen through a loopback/monitor device).
- Convention unchanged: B's **left → X**, B's **right → Y** (the `mix_into` rule; no swap).

### Crossfade law — selectable (`mix.law`)

Per stereo pair, with `x = xfade ∈ [0, 1]`, `(a, b) = law(x)`, and the channel gains
given in **dB** and converted once per update:

```text
g(db) = 0 if db ≤ −60 (or non-finite)         # −60 dB is the off detent (silence)
      = 10^(db / 20) otherwise                 # 0 dB = 1.000, −6.02 dB = 0.500, +6.02 dB = 2.000

X[i] = A_x[i] · (g(db_a) · a) + B_l[i] · (g(db_b) · b)
Y[i] = A_y[i] · (g(db_a) · a) + B_r[i] · (g(db_b) · b)
```

| `mix.law` | (a, b) | mid-point (x = 0.5) | character |
|---|---|---|---|
| `linear` | `a = 1 − x`, `b = x` | 0.500 / 0.500 (−6 dB each) | constant **gain**: plain amplitude crossfade; correlated material stays flat, uncorrelated dips |
| `equal_power` | `a = cos(x·π/2)`, `b = sin(x·π/2)` | 0.707 / 0.707 (−3 dB each) | constant **power**: the mixer-desk law for uncorrelated sources (a scanned shape and music) |
| `smooth` (default) | `s = x²(3 − 2x)`, `a = 1 − s`, `b = s` | 0.500 / 0.500 | S-curve: zero slope at both ends, so no slope jump when the fader starts/leaves an end stop |

| `x` | 0 | 0.25 | 0.5 | 0.75 | 1 |
|---|---|---|---|---|---|
| `linear` a / b | 1.000 / 0.000 | 0.750 / 0.250 | 0.500 / 0.500 | 0.250 / 0.750 | 0.000 / 1.000 |
| `equal_power` a / b | 1.000 / 0.000 | 0.924 / 0.383 | 0.707 / 0.707 | 0.383 / 0.924 | 0.000 / 1.000 |
| `smooth` a / b | 1.000 / 0.000 | 0.844 / 0.156 | 0.500 / 0.500 | 0.156 / 0.844 | 0.000 / 1.000 |

All three laws satisfy `a(0) = 1, b(0) = 0, a(1) = 0, b(1) = 1`, so the **identity contract**
holds for every law: registry defaults (gains `0 dB`, `xfade = 0`, law `smooth`) with
`mix` absent or `source = none` give `MixGains::SHAPE_ONLY` and the output equals today's
output **sample for sample**. Switching the law mid-sound goes through the same 5 ms ramp
as a gain change (no click).

- **Channel B absent ⇒ b = 0**, whatever the fader says: `source = none` forces the B gain
  to 0 in the backend (the UI also disables `B gain`, `Crossfade` and `Law`, see §5).
- **Headroom**: nothing limits the sum (as `docs/mix.md` §Headroom says); the WAV writer
  clips at ±1, the device hardware clips. The gains span `−60 dB … +12 dB` (the `−60 dB`
  end is the off detent: exact 0.0, so a channel can be silenced from its fader; `+12 dB`
  is ×3.98) with `0 dB` (unity) the default. No meter, no limiter in v1 (§12).
- **Mute ⇒ silence everywhere**: `mute = true` makes the mixer output exactly zero (both
  channels, after the gains and the fader) **wherever the mixer is applied** — the Rack's
  play thread, the Show live run, the previews and the offline renders (WAV/MP4/PNG) and
  `owb osc render` / `owb project render`. It is one rule inside `rack_gains` / the
  document mix step (`mute` ⇒ `MixGains` all zeros), not a separate stage, so every
  consumer gets it from the same function.

### Parameters — four registry ids (`owb-params`)

The Rack rail is registry-driven (`buildRackGroup` → `param_registry()`, `get_params()` /
`set_param()`), and all four are signal-class (they change the audio), so they are
registry params like every other Rack fader — free UI row, `reset_params`, clamping,
CC-learn/host automation later:

| id | label | class | min | max | default | step | notes |
|---|---|---|---|---|---|---|---|
| `mix.gain_a` | `A gain` | Signal | −60 | 12 | 0 | 0.1 | unit `dB`; −60 = off (0.0), 0 = unity |
| `mix.gain_b` | `B gain` | Signal | −60 | 12 | 0 | 0.1 | unit `dB`; −60 = off (0.0), 0 = unity; inert while `source = none` |
| `mix.xfade` | `Crossfade` | Signal | 0 | 1 | 0 | 0.01 | 0 = A only, 1 = B only |
| `mix.law` | `Crossfade law` | Signal | 0 | 2 | 2 | 1 | discrete `["linear", "equal_power", "smooth"]` (index); **default `smooth`** |

They are **not** graph targets: `rack_graph` ignores them like `look.*`; every audio path
reads them through one function, `owb_project::rack::mix_gains(&values, has_b) ->
MixGains`, which resolves each id through its registry spec (clamp, step, non-finite →
default), converts each gain with `g(db)` above, applies the law, and returns
`shape = [g(db_a)·a, g(db_a)·a]`, `music = [g(db_b)·b, g(db_b)·b]` (`[0, 0]` when
`!has_b`).

**Why the source is not a registry param**: the registry is a numeric store; a file path
and a device id are not. Source selection rides the `RackRequest` (§7) and the document
(§6).

## 2. Channel B sources

### 2.1 `none` (default)
Channel B is silent; the mixer is a straight wire from the generator. UI: `B gain`,
`Crossfade` and `Law` rows disabled with the title `no channel B source`.

### 2.2 `file`
A stereo WAV **bed**, the Show/`--music` semantics: `MusicBed::load(path, 96 kHz)` once per
`(path, sample rate)` in the worker (the Show's `mix_bed_for` rule), frame `k` takes
samples `k·n .. k·n+n`.

- The bed is indexed by the **absolute frame counter** `k` of the run / render; it does
  **not** restart per loop. A bed shorter than the run plays silence for channel B after it
  ends (the Show rule); a longer one is cut at the last frame. No "loop the bed", no start
  offset in v1.
- Picked with the existing dialog: `pick_file { kind: 'music' }` (unfiltered today — the
  `pick_file_filter` table has no `music` arm; slice 1 adds `"music" => ("Audio bed",
  &["wav"])`, since `MusicBed` decodes WAV only).
- In a document the path is stored **relative to the document's directory** when the file
  sits inside it (the `owb-project` asset rule, `lib.rs:55`), absolute otherwise.
- Errors are the loader's, prefixed `rack: mix file …` (wrong channel count, unreadable,
  missing).

### 2.3 `stream` — an audio input (sound card, or a DAW via a loopback device)
New module `owb-audio::capture` (cpal **input**; `cpal 0.18.2` is already a dependency):

- `CaptureSource::open(device: Option<&str>, fs: 96_000)`:
  - `device = None` → the host's default input device; `Some(id)` → that device by cpal id
    (`alsa:hw:1,0`, WASAPI endpoint id, …); unknown id → `rack: input device <id> not
    found` plus the ids that exist (the `CpalSink` error style).
  - Opens the device's default input config; **1 channel** is duplicated to L/R; **2
    channels** map straight; **more than 2** → first two; integer formats converted to f32
    (`cpal::Sample::to_sample`), non-finite samples → 0 (the repo DSP rule).
  - Device rate ≠ 96 kHz → `StereoResampler` (one kernel, stereo-linked — the `MusicBed`
    rule), so the rest of the mixer sees 96 kHz like every other source. The converter is
    primed with its kernel half-width of silence so the first rate-matched read delivers a
    full frame (no start-up look-ahead shortfall reported as a dropout; issue #68).
  - The callback pushes interleaved f32 into an SPSC ring (`rtrb`, the `CpalSink` ring
    pattern), ~**40 ms** default capacity. The stream is built **stopped** and started by
    the first `read` (`CaptureSource::start`): starting it in `open` let the ring fill and
    overflow during the rest of run set-up (~100 ms before the first read on the Windows
    box — 2880 frames dropped, issue #68).
- Read side, once per frame: `read(&mut out[..2n]) -> CaptureRead { filled, underrun,
  overrun }`: pops what the ring holds; shortage zero-fills and counts `underrun`; a frame
  the callback could not push into a full ring is dropped and counted `overrun`. A live
  stream primes its buffer at start-up — reads stay start-up silence, not counted as
  `underrun`, until one frame plus one device callback block's worth is buffered (bounded
  by a 1 s timeout) — so the 60 fps read cadence and the device's callback-block beat cannot
  starve it. Scripted sources never prime (tests rely on immediate counted shortage).
- **What "from a DAW" means here**: the DAW plays into a device the host also exposes as an
  input — on Windows a WASAPI *output* endpoint opened for capture is loopback mode
  (`cpal`'s documented behaviour: "if you use a WASAPI output device as an input device it
  will transparently enable loopback mode"); on Linux/PipeWire the DAW's output monitor
  (`alsa` loopback / a `pw` null-sink monitor). `audio_inputs` (§7) lists both kinds:
  `kind: "input" | "loopback"`.
- **Not sample-locked to the DAW clock.** The stream runs on its own device clock with a
  40 ms buffer; drift shows up as the occasional `underrun`/`overrun` count in the status
  readout, not as a glitch. Sample-exact DAW integration would need a plugin inside the DAW
  (the DAW is the host and the clock); that path is retired. The Rack stream source is a
  monitor-grade path, and the UI says so
  (`#mixStreamNote`: `input stream — not sample-locked to the DAW`).

## 3. The Rack is audible by default; optional mute

**Play sounds.** The Rack transport's Play (`#btnPlay`, `Space`) starts the preview *and*
the audio: `rack_play_start` opens the configured output, the `owb-rack-play` thread runs
the mixer, and the preview follows the thread's frame counter (the Show live strip's
pattern). Pause/Stop (and leaving the Rack for Show, closing the window) calls
`rack_play_stop`. No separate "monitor" button — the Rack just plays sound, like any
instrument in a DAW.

```text
thread "owb-rack-play" (started by Play, stopped by Pause):
  loop k = 0, 1, 2, …:
    1. snapshot   ← latest RackRequest (values + source + mix), swapped by rack_play_update
    2. graph      = rack_graph(&req with frame = k)      (recompiled only when the snapshot changed)
    3. frame A    = plan.eval_frame(FrameCtx::new(k, n, fs))
    4. channel B  = bed.frame(k, n)  |  capture.read(2n)  |  (none)
    5. gains      = mix_gains(snapshot.values, has_b, muted)  →  RampedGains::set (5 ms at 96 kHz)
       mix_into(&mut frame.xy, b, gains)   (per sample through RampedGains::next while ramping;
                                             muted ⇒ MixGains all zeros, so the ramp silences/unsilences)
    6. sink.write(&frame)                  — CpalSink ring; blocks when full = the pacing
```

- **Device**: the app setting **`audioOutputDevice`** (the `⚙ Settings → Audio output
  device` select; `null` = system default). Changing it while playing restarts the thread
  on the new device. `RackPlayOptions { device?: String, dry?: bool }` overrides it; `dry`
  runs the loop with a `NullSink` at frame-rate pacing (tests, headless CI).
- **Mute** (`#btnMute`, key `M`): `rack_play_mute { muted }` sets a flag the thread reads
  each frame; while muted the loop still renders, captures and writes **zeros** (the gain
  target goes to zero through the same 5 ms ramp, so toggling does not click), so
  un-muting is instant and the frame counter / capture ring / dropout counters keep their
  place. Mute is **part of the mixer state and saved in the document** (`mix.mute`, §6): a
  run starts muted when the loaded document says so and the flag travels with the file;
  default `false` (audible). Mute applies **everywhere** (§1, §6): the preview, the Show
  live run and every render are silent too while it is set.
- **Device or bed failure**: if `rack_play_start` is refused (no device, bad device
  setting, missing bed, unknown input) the transport still runs the preview and the
  transport's `#audioState` line shows the error (`preview only — <error>`); the next Play
  (or a fixed Settings/bed) retries. It never blocks the Rack UI.
- **Live edits**: `rack_play_update { request }` swaps the snapshot, consumed at the next
  frame boundary. Gains, law, fader, bed path and source change take effect there with the
  5 ms `RampedGains` ramp; a change of `values` or `source` recompiles the graph, a change
  of gain/fader/law only never recompiles.
- **Status** (`rack_play_status`, polled ~15 Hz like `live_status`):
  `{ running, muted, device, fs, n, fps, requestedFs, rateFallback, frames, bufferedMs, latencyMs,
     dropouts, underruns, underrunsStartup, underrunsDrain, underrunsXrun, realtimeDenied, error,
     mix: { source, gainA, gainB, xfade, law, file, device, bufferedMs, underruns, overruns,
            deviceRate, deviceChannels, deviceNote } }` — `underruns` sums the startup / drain /
  xrun split (#49; drain stays 0 for a play thread that never drains) and `realtimeDenied` says
  the backend refused the real-time promotion; the capture fields are `None`/0
  without a stream; `device` is the id the capture is open on and `deviceNote` carries the D7
  fallback or a stream error. `requestedFs` is the rate the snapshot asked for; when the output
  device runs a fallback rate (`rateFallback`), `fs` / `n` / `fps` describe the stream built at
  the device's rate (`N = fs_device / fps`: 800 at 48 kHz for the 96 kHz / 1600 request, #39).
- **While paused**: no audio thread, no capture; the preview renders on its own timer as
  today and `Preview` is generator-only or file-mixed (§4).
- **Loop**: frames run `k = 0, 1, 2, …` continuously (the Rack has no stop bar); the
  frame scrubber sets `k` on the next Play (start frame passed as `RackPlayOptions
  .fromFrame`). `motion.loop` keeps its registry meaning for the preview.

## 4. Preview

- **File source**: the Rack preview draws **post-mix**, like the Show preview
  (`ProjectRenderRequest.music / mixShape / mixMusic / mixFrame` → `mix_into` before the
  tube; `Engine.music_bed` cache exists). `RenderRequest` gains the same four optional
  fields (`music`, `mixShape`, `mixMusic`, `mixFrame`); the frontend sends `music =
  state.mix.file` and the gain pairs from its own registry values when `source = file`.
- **Stream source while paused**: the preview stays **generator-only** (there is no
  deterministic slice); the mixer group notes `preview shows channel A only while paused`.
- **While the play thread runs** (any channel-B source) the preview draws the play thread's
  own frames — one frame bus (issue #36): the runner publishes every post-mix block (`xy` =
  the slice the sink gets, `n`, the frame index, the gains echo, the beat) on
  `RackPlayHandle`'s `FrameBus`, the preview snapshot carries `liveFrames: true`, and the
  preview thread draws the newest block latest-wins through the Rack's own tube
  (`Engine::preview_live_frame` — the same `sim` the paused graph render uses, so pausing at
  the play thread's last frame composites the cached beam instead of replaying). The scope
  shows exactly what the device was fed, captured channel B and the tap-modulated values
  included; a tick with no new block sends nothing. Paused keeps the rules above, and a
  refused/absent play thread leaves `liveFrames` off so the preview stays on the graph path.
- **Muted**: the preview draws the silenced output — a flat trace at the centre (the beam
  at rest) — because mute is applied in the mix step, not in the device write. The
  `#audioState` / `#btnMute` state says `muted`.

## 5. Rack UI — the **MIXER** group and the transport

A new group at the bottom of the **SIGNAL** block in the left rail, after `Scan`
(`RACK_LAYOUT` signal groups: Shape / Motion / Scan / **Mixer**). It is signal class — it
changes the audio — so it never goes to `⚙ Settings` with the screen class. Rendered by a
dedicated builder (like the Source group), which mixes custom rows (source, path, device)
with registry rows built by the existing `buildRackGroup` row builder so they participate
in `applyParamValues` / `set_param` exactly like Shape's rows.

```text
MIXER                              A = generator · B = file | input
  SOURCE B   [ Off │ File │ Stream ]
  ── File ──────────────────────────────────────────────   (source = file)
     #mixFile  /home/xeyve/bed.wav        [ … ]  [ × ]
  ── Stream ────────────────────────────────────────────   (source = stream)
     #mixDevice [ default input ▾ ]  [ ↻ ]   #mixStreamStat  input stream — not sample-locked
  ─ A gain     ─────────●────────  0.0 dB
  ─ B gain     ─────────●────────  0.0 dB      (disabled while source = none)
  ─ Crossfade  ●─────────────────  A 0.000 · B 0.000
  ─ Law        [ smooth ▾ ]                   (disabled while source = none)
```

| id | role |
|---|---|
| `#mixerSection` | `section.rack-group[data-rack-group="mixer"]`, head `MIXER`, note `A = generator · B = file \| input` |
| `#mixSourceTabs` | segmented `#mixSrcTabs` buttons `data-mix-src="none\|file\|stream"` (the `#sourceTabs` pattern), default `none` |
| `#mixFileRow` / `#mixFile` / `#mixFilePick` / `#mixFileClear` | shown when `source = file`; read-only path (title = full path), `pick_file { kind: 'music' }`, clear returns `source` to `none` |
| `#mixStreamRow` / `#mixDevice` / `#mixDeviceRefresh` / `#mixStreamStat` | shown when `source = stream`; `#mixDevice` fed by `audio_inputs` (`default input` + devices), `↻` re-lists, `#mixStreamStat` shows device rate/channels + `bufferedMs` + dropouts while playing |
| `mix.gain_a` → `#mixGainA` / `#vMixGainA` | registry row, label `A gain`, `−60…+12 dB`, default 0; readout `0.0 dB` (`−60.0 dB` shows `off`) |
| `mix.gain_b` → `#mixGainB` / `#vMixGainB` | registry row, label `B gain`, same range, disabled while `source = none` |
| `mix.xfade` → `#mixXfade` / `#vMixXfade` | registry row, label `Crossfade`, `0..1`, readout `A 0.707 · B 0.707` (the law's two coefficients — the readout is the law made visible) |
| `mix.law` → `#mixLaw` | registry row (select), label `Law`: `Linear` / `Equal power` / `Smooth` (discrete `linear` / `equal_power` / `smooth`; default `smooth`), disabled while `source = none` |
| `#btnMute` | **transport** button beside `#btnPlay` (speaker icon, `aria-pressed`): mute/unmute the Rack output; key `M`; tooltip `Mute the Rack output (M)`; seeded from and written to the document's `mix.mute` |
| `#audioState` | **transport** text: `audio: default output · 60 fps` / `muted` / `preview only — <error>` |

State gating (`syncMixRows()` on source change and on boot, the `syncMotionRows()`
precedent): `B gain`, `Crossfade`, `Law` → `disabled = (source === 'none')` with a
`title`; the file row only for `file`; the stream row only for `stream`.

- Frontend state: `state.mix = { source: 'none' | 'file' | 'stream', file: '', device: '',
  muted: false }` plus the registry values (`mix.gain_a`, `mix.gain_b`, `mix.xfade`,
  `mix.law`). It rides `rackGraphRequest()` as `mix` (§7), the Render dialog's rack job
  unchanged, and the document (§6: `muted` ↔ `mix.mute`).
- **Rack Reset** (`#rackReset`) resets the registry ids (`gain_a = 0 dB`, `gain_b = 0 dB`,
  `xfade = 0`, `law = smooth`); it does **not** change `state.mix` (the source is not a
  registry value; the `Off` tab is the way back).
- Keyboard: `Space` plays (audibly), `M` toggles mute; `?` gains the mute row;
  `docs/gui.md` Rack section, `docs/laptop-test.md` run sheet (`4.27` mixer, `4.28`
  audible play + mute) and `CHANGELOG` updated in the same change.

## 6. Persistence — the mixer state lives in the `.osc` / `.owb` document

The mixer is a generator-level setting, so its state is part of the **oscillation**
document: a new optional `mix` block on `owb_project::osc::Oscillation`. It is therefore
saved in a standalone **`.osc`** file and in every inline oscillation of a **`.owb`**
project — one struct, both files, no sidecar and no app setting.

```jsonc
// .osc (owb.osc/1) — project oscillations carry the identical object
{
  "format": "owb.osc/1",
  "name": "intro",
  "profile": "ideal-dc",
  "graph": { "nodes": [], "edges": [] },
  "mix": {
    "source": "file",              // "none" | "file" | "stream"
    "path": "bed.wav",             // source = file: relative when inside the doc dir, else absolute
    "device": "alsa:hw:1,0",       // source = stream: host-local cpal id; absent = default input
    "law": "smooth",               // "linear" | "equal_power" | "smooth" (default smooth)
    "gain_a": 0.0,                 // dB, −60 (off) … +12; 0 = unity
    "gain_b": -1.9,                // dB
    "xfade": 0.25,
    "mute": false                  // the monitor mute, remembered with the file
  }
}
```

- Rust: `pub struct OscMix { source: MixSource, path: Option<String>, device: Option<String>,
  law: MixLaw, gain_a: f64, gain_b: f64, xfade: f64, mute: bool }` in `owb-project::osc`
  (`gain_a` / `gain_b` in **dB**; the registry spec carries the unit);
  `Oscillation.mix: Option<OscMix>` with `#[serde(default, skip_serializing_if =
  "Option::is_none")]`. **Absent = mixer off with the defaults** (source `none`, law
  `smooth`, gains 0 dB, xfade 0, mute `false`), so existing documents round-trip
  byte-identical (no `mix` key is written until the mixer is configured) and older builds
  keep reading new files (`Oscillation` does not deny unknown fields; `format` stays
  `owb.osc/1` / `owb.project/1` — additive).
- **Validation** (`Oscillation::validate`, errors name the oscillation): `gain_a`/`gain_b`
  finite in `−60..=12` dB; `xfade` finite in `0..=1`; `source = file` ⇒ `path` present and
  non-empty; `source = stream` ⇒ `device` optional (absent = default input); `law` is the
  enum. The bed file itself is resolved against the document directory and checked when
  the document is prepared (the `prepare_project` asset rule, issue #90): a missing bed is
  a load error naming the oscillation.
- **The Rack saves and opens `.osc`**:
  - **Save** (`#btnSave` on the Rack): default extension becomes `osc` → `to_osc_json` of
    the current oscillation: `name` = file stem, `profile` = `profile.kind`, `look` from
    the look registry values, `motion` from the motion values, `graph` = the live graph
    (`state.customGraph` when one is open, else `rack_graph` at frame 0), `mix` = the
    mixer state (`state.mix` + the four registry values). Choosing a `.json` name still
    writes the bare graph JSON (today's behaviour, no mixer).
  - **Open** (`#btnOpen` on the Rack): picks `.osc` as well; `parse_osc` → `graph` becomes
    `state.customGraph`, `mix` seeds `state.mix` (source, path, device, `muted` ↔
    `mix.mute`) and the four registry ids (`set_param`), `profile`/`look`/`motion` seed
    their registry ids where one exists. Picking a `.json` keeps today's graph-only load
    (mixer untouched).
- **The Show honours the document's mixer** (decided): `owb project render`, `owb project
  play`, the GUI SEQ preview and live run apply the cue's oscillation `mix` (source
  `file`) through the same `mix_gains` rule before the tube — a saved mixer is not dead
  data. A `source = stream` block in a project is **Rack-only** (capture is a live-Rack
  device path): project/offline consumers render channel A only and say so once
  (`project: oscillation "intro" mix source "stream" is Rack-only — channel B silent`).
  - **`mix.mute` applies everywhere** (decided): the oscillation's output is silence (zero
    samples) in every consumer — the Rack's play thread, the Show live run (a `MUTED`
    badge on the live strip so a saved mute is never a silent mystery), the Rack and Show
    previews (a flat centre trace) and the offline renders (`owb project render`,
    `owb osc render`, the Render dialog: WAV = silence, MP4 = flat frames). The CLI
    prints one note when a muted oscillation is rendered
    (`note: oscillation "intro" mix mute on — output silent`) and the Render dialog's
    read-only `MIXER` line says `mute on — output silent`. The generator frame (channel
    A) is still computed; only the mixer output is zeroed, so un-muting is lossless.
  - The Show's own timeline bed (`--music`, the live panel's `MUSIC` / `MUSIC G` fields)
    is unchanged and sums on top of the oscillation mix: the oscillation's `mix` is the
    generator's, `--music` is the show's bus.
- **Stream device portability**: `device` is host-local. When the saved id does not exist
  on the machine (another computer, unplugged interface) the Rack keeps `source = stream`
  and falls back to the default input, showing `saved device not found — using default
  input` in `#mixStreamStat` until the user picks a device (then Save rewrites the id).
### The Render dialog uses the current mixer settings (decided)

The dialog carries **no mix controls of its own**; it renders with the mixer state in
force and only reports it:

- **Rack job**: `request.mix` + `values` come from the Rack's live state exactly as the
  preview does (`rackGraphRequest()`), so the WAV/MP4 is the post-mix signal with the
  current source, gains, fader and law. The dialog keeps its `DESTINATION` / `RASTER` /
  `FRAME RATE` / `SOURCE` fields; a read-only `MIXER` line shows
  `B: bed.wav (file) · law smooth · A 0.0 dB · B −1.9 dB · xfade 0.25`.
- **SEQ timeline job**: the document's per-oscillation `mix` blocks are applied by the
  engine (above); the dialog's read-only line says `mix: per oscillation (document)`.
- **Removed from the dialog**: the Show-only `MUSIC BED` block (`#renderShowBlock`:
  `#renderMusic`, `#renderMusicPick`, `#renderMusicClear`, and the `mixShape`/`mixMusic`
  fields read from `#wbMixShape`/`#wbMixMusic`) — it was a second, dialog-only mixing
  path. `RenderJob::Project`'s `music` / `mixShape` / `mixMusic` fields stay accepted by
  the backend for compatibility, the dialog stops sending them. The timeline bed remains
  a CLI (`owb project render --music`) and Show-live-panel control.
- `mute` is applied like everywhere else: a muted oscillation renders silence / a flat
  trace (see §6, §1) and the line says `mute on — output silent`.

## 7. Backend contract

### `RackRequest` (additive, `deny_unknown_fields` stays)

```jsonc
{
  "source": { "kind": "text", "text": "OWB", "height": 1 },
  "values": { "mix.gain_a": 0.0, "mix.gain_b": -1.9, "mix.xfade": 0.25, "mix.law": 2, /* … all registry ids … */ },
  "frame": 12, "samples": 1600, "fs": 96000.0, "bpm": 120.0,
  "mix": { "source": "file", "path": "/path/bed.wav", "mute": false }   // optional; absent = none, mute false
          // { "source": "stream", "device": "alsa:hw:1,0", "mute": false }  (device null = default input)
}
```

- Rust: a flat `pub struct RackMix { source: MixSource, path: Option<String>, device:
  Option<String>, mute: bool }` with `#[serde(rename_all = "camelCase",
  deny_unknown_fields)]` (`MixSource` = `none` / `file` / `stream`; `path`/`device`/
  `mute` `#[serde(default)]`); `RackRequest.mix: Option<RackMix>` with `#[serde(default)]`
  — absent = `none` with `mute = false`, old payloads unchanged. The registry ids (gains,
  fader, law) travel in `values`, as they already do.
- Validation (the Rack's error style `rack: …`): empty / missing file path, unreadable or
  non-stereo bed, unknown input device id, `stream` in an offline render
  (`rack render: a stream cannot be rendered — choose a file or turn channel B off`).

### Registry (`owb-params/src/table.rs`)

`mix.gain_a`, `mix.gain_b`, `mix.xfade`, `mix.law` as in §1, `ParamClass::Signal`,
`automatable: true`.

### `owb-dsp::mix`

```rust
/// The crossfade law: linear, equal-power (cos/sin) or smoothstep, selected by name.
pub enum FaderLaw { Linear, EqualPower, Smooth }
/// Fader pair (a, b) for x ∈ [0, 1] under `law`: all laws give (1, 0) at 0 and (0, 1) at 1.
pub fn fader(law: FaderLaw, x: f32) -> (f32, f32);
/// dB → linear gain: `db <= -60.0` (or non-finite) is 0.0 (the off detent), else 10^(db/20).
pub fn db_to_gain(db: f32) -> f32;
/// The mixer gains for (db_a, db_b, x, law, has_b, mute):
/// has_b = false ⇒ music gains 0; mute = true ⇒ all four gains 0 (silence everywhere).
pub fn rack_gains(
    db_a: f32, db_b: f32, x: f32, law: FaderLaw, has_b: bool, mute: bool,
) -> MixGains;
```

`mix_into` and `RampedGains` are reused as-is (the ramps act on `MixGains`, which is what
the fader produces; a law change is just a new target).

### `owb-cli::api::render_rack`

Applies the mixer per frame before the tube/pipeline: `A` = the frame,
`B` = `MusicBed::frame(k, n)` (source `file`), gains from `rack::mix_gains(values, has_b)`
(which reads `mix.law`), constant (no ramp — offline parity). `RenderSummary` unchanged.
Video is rendered from the **post-mix** frame (the Show render's rule).

### `owb-project` (documents)

`osc.rs`: `OscMix` (incl. `mute`), `MixSource`, `MixLaw`, `Oscillation.mix`, validation,
`.osc` round-trip. `engine.rs`/`project.rs`: `frame_at` applies a file `OscMix` (bed
cached like the Show's `music_bed_for`), `stream` ignored with the note above; live
outputs (the Show's `LiveRunner`), the previews and the renders honour `mute` (it zeroes
the mixed frame); `prepare_project` resolves and checks the bed path.

### Tauri commands (`app/src-tauri`)

| command | contract |
|---|---|
| `rack_play_start { request: RackRequest, options: { device?, dry?, fromFrame? } }` | opens the device (or a null sink when `dry`), loads the bed / opens the capture, starts the `owb-rack-play` thread from `fromFrame` (default 0), returns `RackPlayStatus`; a refusal (bad bed, dead device, unknown input) is the `Err` and nothing runs — the frontend then previews only |
| `rack_play_update { request: RackRequest }` | swaps the request snapshot (next frame boundary); no-op reply when not running |
| `rack_play_mute { muted: bool }` | sets the mute flag (the loop zeros the output, keeps running); returns `RackPlayStatus` |
| `rack_play_stop` | stop, join, last status |
| `rack_play_status` | the polled snapshot (§3) |
| `audio_inputs` | `[{ id, name, kind: "input" \| "loopback", isDefault }]` — cpal input devices (+ WASAPI output endpoints as loopback); `[]` when the host reports none |
| `osc_open { path }` | parse a `.osc` → `{ oscillation, mix, graph }` for the Rack's Open (the Show still uses `project_open`) |
| `osc_save { path, oscillation }` | `to_osc_json` + write (the Rack's Save when the name ends in `.osc`) |
| `pick_file` | `kind: "music"` gains the `wav` filter (§2.2) |
| `render_start` (rack job) | unchanged shape; the job's `request` carries the live mixer state (`mix` + `values`), so the Dialog's Rack WAV/MP4 is the post-mix signal; `mix.mute` silences the render like everywhere else |
| `render_start` (project job) | unchanged; `music` / `mixShape` / `mixMusic` stay accepted (compat) but the dialog no longer sends them — the document's oscillation `mix` is the mix |
| `pick_save_path` | unchanged (the Rack Save passes `extension: 'osc'`) |

### `owb-audio::capture` (new)

`CaptureSource::open(device, fs)`, `read(&mut [f32]) -> CaptureRead`, `status() ->
CaptureStatus { device, rate, channels, bufferedMs, underruns, overruns }`, `close()`;
`input_devices() -> Vec<InputDevice { id, name, kind, is_default }>` (the
`output_devices()` sibling). cpal 0.18.2; no new dependency.

## 8. Files

| file | change |
|---|---|
| `crates/owb-params/src/table.rs` | 4 registry rows (`mix.gain_a/b`, `mix.xfade`, `mix.law`) |
| `crates/owb-dsp/src/mix.rs` | `FaderLaw`, `fader`, `db_to_gain`, `rack_gains` + tests |
| `crates/owb-audio/src/capture.rs` (**new**) | cpal input capture, ring, device list |
| `crates/owb-project/src/{osc.rs, rack.rs, engine.rs, project.rs}` | `OscMix`/`MixSource`/`MixLaw`, `Oscillation.mix`, validation, `RackMix`, `RackRequest.mix`, `mix_gains`, `frame_at` applies a file mix, `prepare_project` bed check |
| `crates/owb-cli/src/api.rs` | `render_rack` mixes per frame (bed file; refuses stream) |
| `app/src-tauri/src/{rack_play.rs (**new**), lib.rs}` | `rack_play_*`, `audio_inputs`, `osc_open`/`osc_save`, `RenderRequest` mix fields, `pick_file_filter` music arm |
| `app/web/{index.html, app.js, plate.css, rack.css, dialogs.css}` | Rack `G MIXER` panel (source rocker `OFF │ FILE │ STREAM`, file row, stream input row `#rackMixStreamRow` / `#rackMixDevice` / `#rackMixDeviceRefresh` / `#rackMixStreamStat`, `mix.gain_a/b/xfade/law` rings, `#rackMuteKeyBtn` + `M`), audible Play, `#rackAudioLine`, `state.mix` (incl. `muted`) + `state.mixInputs`, `.osc` open/save on the Rack, preview mix fields + `liveFrames`, Render sheet read-only `MIXER` line (`#renderMixerLine`) |
| `docs/{gui.md, laptop-test.md, mix.md, project.md}`, `CHANGELOG.md` | contract, run sheet, mixer section in mix.md, the `mix` block in the `.osc`/`.owb` schema (project.md), changelog |

## 9. Tests & parity

- `owb-dsp::mix`: each law's table in §1, endpoints (1,0)/(0,1) for all laws,
  `db_to_gain` (0 dB → 1.0, −6.0206 dB → 0.5, +6.0206 dB → 2.0, −60 dB → 0.0, −80 → 0.0,
  NaN → 0.0), `rack_gains` identity at 0 dB / xfade 0 for every law, `has_b = false`
  ignores the fader (`a = 1`, `b = 0`: channel A keeps its own gain for any law and any
  fader position), per-channel mapping (B left → X), law switch as a ramp
  target.
- `owb-project::osc`: `.osc` round-trip without `mix` writes no key and keeps old files
  byte-identical; with `mix` round-trips all eight fields (incl. `mute`); a `mix` block
  without `mute`/`law` takes the defaults (`false`, `smooth`); validation errors (gain out
  of range, NaN, `xfade` 1.5, `file` with no path, bad law); `.owb` inline oscillations
  carry the same block.
- `owb-project` engine: `frame_at` with a file `OscMix` equals a hand-computed `mix_into`
  of the plain frame (bit-identical); `mix: none` equals today's frame; `stream` renders
  channel A and reports the note once; `mute: true` zeroes the frame in `frame_at` (and
  in the live runner) — bit-exact silence, while the generator's own frame still
  evaluates; a muted render prints the one-line note; missing bed fails at prepare with
  the oscillation named.
- `owb-project::rack`: `RackRequest` with and without `mix` deserializes; `mix_gains`
  clamps through the registry (out-of-range, NaN, discrete law index).
- `owb-cli::api` (`render_rack`): 3-frame render with a bed, each law at `xfade = 0.5`
  equals the hand-computed `mix_into` — **bit-identical**; `mix: none` / defaults equal the
  pre-mixer golden bytes (identity); `source: stream` is refused.
- `owb-audio::capture`: device list shape on a device-less host (`[]`, no panic);
  `CaptureSource::open("no-such-device")` error names the device; ring read/underrun/
  overrun accounting with a scripted producer (no hardware — the `CpalSink` test pattern);
  a rate-matched 48 kHz stream read at 96 kHz over 120 frames fills every frame with zero
  under/overrun (issue #68), a live-like start (empty ring, 7/10/20 ms callback blocks,
  60 fps reads with the first two back-to-back) primes without counted dropouts, and
  priming times out to counted underruns after 1 s.
- `app/src-tauri`: `RackRunner` dry run — `rack_play_start { dry: true }` for N frames
  yields exactly `mix_into(rack_graph frame k, bed.frame(k, n), gains)` per frame for each
  law; `rack_play_update` mid-run changes law/gains at the next frame boundary and ramps
  over 5 ms; `rack_play_mute` ramps the output to zero while the frame counter keeps
  rising; `rack_play_start` with a muted `mix.mute` starts muted; `rack_play_stop` is
  clean;
  `osc_save` → `osc_open` round-trips the Rack state including `mute`; the Show live run's
  tests stay green (plus one: a muted oscillation's frames are zeros in the live path).
- Frontend: selector audit (every new id resolves, no duplicate), mock handlers for
  `rack_play_*` / `audio_inputs` / `osc_open` / `osc_save`, state gating (`B gain` /
  `Crossfade` / `Law` disabled at `source = none`), `M` toggles mute and the state round
  trips through `osc_save`/`osc_open`, Play starts the audio with the mock device and
  falls back to preview-only on a mocked refusal, the Render dialog shows the `MIXER`
  line and posts a rack `request` carrying the live `mix` + `values` and a project job
  without `music`/`mixShape`/`mixMusic`.
- CI: the existing `test` job (fmt, tests, selftest, CLI smoke) covers the Rust side; the
  capture test skips on a host with no input device, like the cpal output tests do.

## 10. Slices (delivery order) — all three landed

1. **Mixer core, UI and the document block** — 4 registry ids (dB gains, law default
   `smooth`), `FaderLaw`/`fader`/`db_to_gain`/`rack_gains`, `RackRequest.mix`
   (`file` only), `render_rack` mix,
   the MIXER group (source tabs, file row, gain/fader rows, law select), `RenderRequest`
   preview mix, `Oscillation.mix` (incl. `mute`) in `.osc`/`.owb` + Rack `.osc` open/save
   (default `osc`), Show applies a file mix, Render dialog drops its music block and
   shows the read-only `MIXER` line (rack job carries the live state), docs. No audio
   device, no capture: deterministic, testable headless.
2. **Audible Play + mute** — `owb-rack-play` thread, `rack_play_start/update/mute/stop/
   status`, Play opens the configured output, `#btnMute` + `M`, `#audioState`, preview
   follows the thread's frames, preview-only fallback on a refusal.
3. **Stream channel B** — `owb-audio::capture`, `audio_inputs`, `#mixStreamRow`,
   `source = stream` in the live Rack (refused in offline renders), status readouts,
   captured-frame preview while playing.

Each slice is a separate branch/PR; 1 is useful alone (gains/law applied in renders and in
a saved document), 2 is what makes the Rack an audible instrument in the GUI, 3 is the
only slice that needs new audio-hardware code.

### Slice 3 brief (landed with issue #11 — kept for the record; O6 resolved, §11)

What slice 3 is, concretely:

- **New code**: `crates/owb-audio/src/capture.rs` (~300–400 lines + tests) — a cpal
  **input** stream (the crate already depends on `cpal 0.18.2`; today it only opens
  outputs): open a named or default input device, read its native sample format / rate /
  channels into a `rtrb` ring at 96 kHz (1 ch → duplicated, >2 ch → first two,
  `StereoResampler` for rate), `input_devices()` for the picker. Plus the Rack wiring:
  `audio_inputs` command, the `#mixStreamRow` UI, `source = stream` in the `owb-rack-play`
  thread (`capture.read(2n)` with underrun/overrun accounting), status readouts.
- **No new dependency**: cpal and `rtrb` are already in the tree (`CpalSink`).
- **Everywhere else it is a no-op**: offline renders refuse `stream` (already specified),
  the Show treats it as Rack-only, the bed paths are untouched. Slices 1 and 2 do not
  depend on it; the UI can ship with `Stream` hidden until the backend answers
  `audio_inputs` with a non-empty list.
- **What it buys**: channel B from a sound card or a DAW (Windows: any WASAPI output
  endpoint opened as input = loopback; Linux/PipeWire: the DAW's output monitor). Without
  it channel B is file-only and a DAW's live output cannot be mixed.
- **What it costs / risks**:
  - **Hardware verification cannot happen here** (the container has no audio device and
    the GUI crate does not build here — GTK/WebKit dev libs missing); the device-less CI
    can only exercise the ring/accounting with a scripted producer and the device-list
    error paths. Real-device verification is Xavier's laptop (Linux DAW + Windows WASAPI
    loopback), the same manual gate as cpal output.
  - **Device behaviour is host-specific**: WASAPI loopback on an output endpoint, ALSA /
    PipeWire monitor naming, devices with 6–8 channels, exclusive-mode or 44.1 kHz-only
    devices, hotplug. Most bugs in this area are only visible on real hardware.
  - **Not sample-locked**: the capture runs on its own clock with a ~40 ms buffer;
    dropouts are counted, not hidden. It is a monitoring mix, not a bounce path.
- **Rough sizing**: slice 1 (core + UI + documents) is the largest by touched files but
  deterministic; slice 2 (the play thread) is mid-sized and also testable dry; slice 3 is
  modest in lines but the only slice needing a hardware loop before it can be called
  done.
- **Recommendation stays: 1 → 2 → 3.** Ship and verify the audible Rack with a file bed
  first (it exercises the whole mixer path, including the 5 ms ramps, without a new input
  device); add capture once the laptop can test it. The alternative — all three in one
  branch — delays a usable mixer for the least certain piece.

## 11. Decisions

Resolved by Xavier (2026-12-27):

- **D1 — default law: `smooth`** (`mix.law` default index 2). `linear` and `equal_power`
  remain selectable; the default fader position `xfade = 0` keeps the identity contract.
- **D2 — the Show uses the oscillation's mixer** (`source = file`): `owb project
  render|play`, the Show preview and the Show live run apply `Oscillation.mix`; `stream`
  stays Rack-only (noted once); `mix.mute` silences the live output (badge on the live
  strip) and is ignored by renders. The Show's timeline bed (`--music`, live panel) stays
  additive.
- **D3 — `.osc` is the Rack's default Save format** (`.owb` for projects); a `.json` name
  still writes the bare graph.
- **D4 — mute is remembered and saved in the files** (`mix.mute` in `.osc` and in `.owb`
  oscillations).
- **D5 — the Render dialog uses the current mixer settings**: no mix controls in the
  dialog (the Show `MUSIC BED` block is removed); a Rack job sends the live state, a Show
  job renders the document's per-oscillation mix; a read-only `MIXER` line reports it.

- **D6 — channel gains are in dB** (not linear `×`): `mix.gain_a` / `mix.gain_b` are
  `−60 … +12 dB`, default `0`, step `0.1` dB; `−60 dB` is the off detent (exact 0.0),
  `db_to_gain(db) = if db ≤ −60 { 0 } else { 10^(db/20) }`. Document fields `gain_a` /
  `gain_b` hold dB; validation `−60..=12`. No separate L/R trims (v1).
- **D7 — a missing saved input device** falls back to the default input with the visible
  note in `#mixStreamStat` (§6) — recommended option accepted.
- **D8 — mute applies everywhere**: Rack live, Show live (with the `MUTED` badge), the
  Rack and Show previews (flat trace), and all renders (`owb project render`,
  `owb osc render`, the Render dialog WAV/MP4) — one rule inside `rack_gains` / the mix
  step, with the CLI note and the dialog `MIXER` line `mute on — output silent`.

Resolved by issue #11 (slice 3):

- **O6 — stream capture**: built. `owb-audio::capture` + `audio_inputs` + the Rack's `STREAM`
  row (offered when `audio_inputs` is non-empty) + the `#mixStreamStat` readout + the
  captured-frame preview while playing (§4). Hardware end-to-end is the laptop sheet.

## 12. Non-goals (v1)

- Sample-locked DAW sync — that would need a plugin inside the DAW (retired path). The
  stream source is monitor-grade with a visible dropout count.
- Per-channel L/R trims, polarity invert, a limiter, meters, an EQ/effects chain.
- Looping the bed in step with the Rack loop, bed start offsets, a sync/LTC chase.
- Recording the live Rack output to disk (the Render dialog already writes WAV/MP4).
- Stream capture in offline renders and in the Show (Rack-only in v1); stream capture
  while the Rack is paused (no audio thread, no capture).
- A per-oscillation mixer editor in the SEQ surface (the `.owb` block is applied and
  round-trips; editing it in the GUI is the Rack's job).
