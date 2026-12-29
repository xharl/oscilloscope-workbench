# `owb-mix-plug` — shape × music mixer (CLAP effect)

The live mixer: the `.owb` shape timeline is **summed** with one stereo input — the music
signal — and the sum is the plugin's output. One stereo input, one stereo output, four
gain parameters, no MIDI:

```text
out_x = shape_x · mix.shape_x + in_l · mix.music_l
out_y = shape_y · mix.shape_y + in_r · mix.music_r
```

Per channel, sample for sample, through `owb_dsp::mix::mix_into` — the same arithmetic
`owb project render --music` runs offline. Frame `k` covers `n` samples of the host stream
(beat `k·bpf .. (k+1)·bpf`, `bpf = n / fs · bpm / 60`) and is rendered at its centre
`(k + 0.5)·bpf`; the music slice for frame `k` is `k·n .. k·n+n` of the input — the very
rule the offline render uses for the bed, so a live run at a host beat and a render of the
same project at the same beat agree sample for sample.

| | |
|---|---|
| CLAP id | `com.owb.owb-mix` |
| I/O | 2 in (music) → 2 out (the mix); stereo effect, no MIDI |
| params | `mix.shape_x`, `mix.shape_y`, `mix.music_l`, `mix.music_r` — ±8, defaults 1,1 |
| state | the `.owb` text under the `"owb"` field (save/restore with the DAW project) |
| bootstrap | `OWB_MIX_OWB=<path.owb>` environment variable (read on activation) |
| gain ramp | 5 ms per sample (`RampedGains`), so automation steps never click |

## Install and load in a DAW (Linux)

```sh
cargo build --release -p owb-mix-plug
cp target/release/libowb_mix_plug.so ~/.clap/owb-mix.clap
```

Rescan plugins in the host. Insert **OWB Mix** as an effect on the music track (or on a bus
the music and a kick-only send reach), with the DAW transport playing — the host transport
is the timeline clock: beat = `pos_beats`, tempo = `tempo`.

To hand the plugin a show without a saved state, launch the DAW from a shell with the file
named:

```sh
OWB_MIX_OWB=/path/to/show.owb reaper
```

(or any host). The variable is re-read on every activation, so editing the file and
toggling the plugin reloads it. The loaded document is part of the plugin state from then
on: saving the DAW project saves the show too. A malformed document is refused with the
parser's message and the previous show stays loaded.

## Signal flow

```text
.owb text ──▶ doc::Timeline (parse_project + ProjectEngine)
                  │ producer thread: frame_at((k + 0.5)·bpf) for the frames the host
                  │                  will need next (lookahead 3 frames, 2 ms passes)
                  ▼ frame ring (rtrb SPSC, 16 entries of (k, Frame))
   host transport ─▶ Shared atomics ─▶ audio callback (rt::MixRt): frame cursor + mix
   music in ─────────────────────────▶ sum ─▶ out (the scope pair) ─▶ post-mix tap ring
```

- **Audio callback** (`rt::MixRt::process`): re-snaps the (frame k, sample pos) cursor to
  the host beat at each block start — a DAW seek, a tempo change or a stop all show up as a
  different frame index — then walks `pos += 1`, wrapping to the next frame at the frame's
  end. When the ring has no entry for the frame index the cursor needs — activation, a
  seek, or an offline (freewheel) bounce that outruns the producer — it renders that frame
  inline from the document (`frame_at((k + 0.5)·bpf)`, the `FrameSource` the plugin
  supplies; this takes the document mutex and allocates the frame). The frame used for
  grid index `k` is always that one pure function of `k`, whether the producer rendered it
  ahead or the callback rendered it on the miss: the ring is a **prefetch cache, not the
  clock**, so an offline bounce is deterministic and equals `owb project render --music`
  sample for sample. With no document loaded (no ring entry and no source) the callback
  repeats the last valid frame and bumps the underrun counter (architecture §6); a seek
  that lands behind frames rendered ahead clears the ring so the producer restarts in
  order. In steady playback the ring is ahead: no lock and no render in the callback.
- **Producer** (`producer::Producer`): renders ring entries ahead of the beat from the
  compiled timeline, nudged by the audio side's `want` index; a seek bumps `epoch` and
  re-lines it up. It holds the document lock the host-side state load and the audio-side
  render-on-miss path also take. It is an optimisation: correctness never depends on it
  being on time.
- **Transport stopped**: the cursor holds on the frame of the stop position and the frame
  loops (a held picture) while the music input keeps being mixed. Scrubbing the playhead
  while stopped jumps to the frame under the playhead.
- **Gains**: host parameters read once per block, ramped per sample (5 ms at the host
  rate). Automate them straight from the DAW — no CC needed.
- **Post-mix tap + preview raster**: every output sample is copied into a lock-free ring
  (`OwbMixPlug::drain_tap`), and `preview::MixPreview` drains it into an RGB8 scope frame
  (`MixPreview::step(&plug)` → `frame_rgb()`, same raster rules as the show plugin's
  `ScopePreview`: `(x, y)` clamped to ±1 mapped to a `raster²` square, trace colour added
  with saturation). What the preview draws is the signal after the mix — the sum, not the
  shape alone. No embedded editor window (D7/D9): the rasterizer is the host-free core an
  `Editor` backend wraps, and `owb project render --music --out frame.png` is the same
  post-mix picture offline.

## Automation: host parameters or MIDI CC

The four gains can be driven two ways, and they combine per channel:

- **Host parameters** — `mix.shape_x`, `mix.shape_y`, `mix.music_l`, `mix.music_r`
  (automatable lanes in the DAW; the parameter value is the gain until a CC for that
  channel arrives).
- **MIDI CC** — CC 20 → shape X, CC 21 → shape Y, CC 22 → music left, CC 23 → music
  right. A 7-bit value maps linearly to `0 ..= 2.0` (0 = silence, 64 ≈ unity, 127 = +6 dB).
  Once a controller has been seen it overrides the parameter for its channel; the 5 ms
  per-sample ramp turns each 1/127 step into a glide. Other CCs are ignored.

```
CC 20 -> mix.shape_x   |  CC 22 -> mix.music_l
CC 21 -> mix.shape_y   |  CC 23 -> mix.music_r
```

## Standalone: `owb project play --music` and the GUI live run

The same mixer without a DAW:

```sh
owb project play show.owb --music bed.wav [--mix-shape 0.7,0.7] [--mix-music 0.5,0.5]
owb project play show.owb --dry --frames 240 --music bed.wav     # deterministic, no device
```

The bed is read and converted to 96 kHz (the live stream rate, stereo-linked) before the
device opens, and every frame pushed to the device — and every frame a `--dry` run
renders — is `frame(k) · gs + bed[k·n .. k·n+n] · gm`. A stopped transport still plays the
music (the shape is the silence frame). The GUI live run (`live_start`) takes the same
three options in `LiveOptions` — `music`, `mixShape`, `mixMusic` (camelCase) — and the
live panel's **MUSIC / SHAPE / MUSIC G** fields send them; `LiveRunner::turn` does the
mixing, so a GUI run, a CLI run and the plugin at the same frame agree sample for sample.
The bed loader lives in `owb_audio::music::MusicBed` (shared by the CLI, the GUI and the
plugin's sibling tools).

The SEQ preview pane draws the **post-mix** signal too: `live_status` publishes the bed path
and gains (`music`, `mixShape`, `mixMusic`) plus the live frame counter, and the front end
passes `music` / `mixShape` / `mixMusic` / `mixFrame` (= `frames − 1`) on its preview request
(`preview_start`/`preview_update`, and on `project_render` when that command is used).
`Engine::project_frame_image` — shared by `preview_frame` and `project_frame_raw` — loads the
bed once per path (cached at 96 kHz) and runs the same `mix_into` with bed slice `k·n..k·n+n`
before the tube — so the panel draws the pair the device is fed, not the shape alone. A
scrubbed beat (no `mixFrame`) falls back to `floor(beat / bpf)`.

## Rack mixer — the oscillation document block

The Rack's instrument-level mixer — channel A (the generator) × channel B (a stereo WAV bed
or an audio input stream) — is stored in the **oscillation document**. One optional `mix`
block on `Oscillation` (`owb-project::osc::OscMix`) is saved in a standalone `.osc` file and
in every inline oscillation of a `.owb` project:

```json
"mix": {
  "source": "file",          // "none" | "file" | "stream"
  "path": "bed.wav",         // source = file: relative inside the document, else absolute
  "device": "alsa:hw:1,0",   // source = stream: host-local cpal id; absent = default input
  "law": "smooth",           // "linear" | "equal_power" | "smooth" (default smooth)
  "gain_a": 0.0,             // dB, -60 = off ... +12; 0 = unity
  "gain_b": -1.9,            // dB
  "xfade": 0.25,             // 0 = A only ... 1 = B only
  "mute": false              // monitor mute, remembered with the file
}
```

- `path` and `device` are omitted when unset; an **absent `mix` key** is the mixer off with
  the defaults (source `none`, law `smooth`, gains `0 dB`, xfade `0`, unmuted), and no `mix`
  key is written back — existing documents round-trip byte-identical.
- In the desktop GUI the block is edited in the Rack **G MIXER** panel (source rocker
  `OFF │ FILE │ STREAM`, file row, stream input row with `#rackMixDevice` fed by
  `audio_inputs` and the `#rackMixStreamStat` readout, gain/xfade rings and law switch;
  `M`/`MUTE` is the monitor mute remembered with the document). The Rack play thread
  (`rack_play_*`) applies the same `mix_gains` through a 5 ms `RampedGains` per sample so a
  gain or mute change does not click; the offline Rack render uses `RackRequest.mix` below;
  the Render sheet shows the resulting mixer state read-only on its `MIXER` line. The
  `STREAM` source is offered only when the host reports a capture device (`audio_inputs`
  non-empty — `owb_audio::capture::input_devices`), and `source = stream` is accepted by
  the live Rack only: `owb-cli::api::render_rack` still refuses it.
- Validation (`Oscillation::validate`, errors name the oscillation) rejects a non-finite or
  out-of-range gain (`-60..=12` dB), a non-finite `xfade` or one outside `0..=1`, and
  `source = file` without a non-empty `path`; `stream` needs no device. `prepare_project`
  resolves the bed path against the document's directory (the same asset rule imports
  follow) and checks it reads as a stereo WAV — a missing or non-stereo bed is a load error
  naming the oscillation.

The arithmetic is the same everywhere. The four registry ids `mix.gain_a` / `mix.gain_b`
(dB, Signal), `mix.xfade` and `mix.law` (discrete `linear` / `equal_power` / `smooth`,
default `smooth`) resolve through their specs (clamp, non-finite → default) in
`owb_project::rack::mix_gains(values, has_b)` → `MixGains`:

```text
g(db) = 0 if db <= -60 (or non-finite) else 10^(db / 20)
X[i] = A_x[i]·(g(db_a)·a) + B_l[i]·(g(db_b)·b)
Y[i] = A_y[i]·(g(db_a)·a) + B_r[i]·(g(db_b)·b)
```

with `(a, b) = fader(law, xfade)`. Channel B absent (`has_b = false`) forces the B gains to
0; `mute = true` makes all four gains 0 (exact silence everywhere). The registry defaults
give `MixGains::SHAPE_ONLY` — no channel B, 0 dB, xfade 0 — so the identity contract holds
for every law.

Where it is applied:

- **`owb-cli::api::render_rack`** (the Rack's WAV / MP4 export): `RackRequest.mix`
  (`RackMix { source, path, device, mute }`, camelCase, `deny_unknown_fields`; absent =
  none, mute false, old payloads unchanged) picks the source. Per frame, channel B is
  `MusicBed::frame(k, n)` for `file` (path resolved against the caller's CWD), the gains
  are `rack::mix_gains(values, has_b)` applied constantly (no ramp — offline parity)
  through `owb_dsp::mix::mix_into`, and `mute` zeroes the frame. The WAV and the video are
  the post-mix signal. `stream` is refused offline
  (`rack render: a stream cannot be rendered — choose a file or turn channel B off`); a
  missing / empty path, unreadable or non-stereo bed is an error prefixed `rack:` (`rack:
  mix file …`).
- **`ProjectEngine::frame_at`** (the SEQ and every oscillation render: `owb osc render`,
  `owb project render`, `owb project play`, `owb show`, the GUI SEQ preview/live run and
  `render_project_file`): each side's `Oscillation.mix` is applied to its scanned frame
  before the tube — the bed is cached by path at the profile's stream rate, the slice is
  the side's local frame index `k`, gains are constant. `source = stream` is Rack-only:
  channel A renders and channel B stays silent, noted once per project (`project:
  oscillation "intro" mix source "stream" is Rack-only — channel B silent`); `mute` zeroes
  the frame and notes `note: oscillation "intro" mix mute on — output silent`. The Show's
  own `--music` timeline bed still sums on top of the oscillation mix.

## Headroom

Nothing limits the sum: shape XY spans most of ±1 and the music can too. The output is
unclamped f32 (the WAV writer clips at ±1); leave headroom with the gains (e.g. shape 0.7,
music 0.7) or use the DAW's gain staging / limiter after the plugin.

## Tests

`cargo test -p owb-mix-plug` — 26 host-free tests (no DAW, no audio device): the block
cursor and frame map (beat-0 play, frame roll, seek jump, backward seek recovery,
starvation repeat, stopped hold, no-document music pass-through, non-finite input, gain
ramp, post-mix tap), the producer (lookahead, seeks, idle when stopped), document + state
round-trip with a refused malformed document, the layout/params/pin, the CC mapping (CC
20..=23 → the four gains, 0..=2.0, overrides over the parameters), the preview raster
(post-mix pixel for pixel, not the shape alone, settings validation),
`live_output_matches_the_offline_rule_sample_for_sample` — the whole live path driven over
three frames of the fixture against the offline `frame k ↔ (k+0.5)·bpf, bed k·n..k·n+n`
rule — and the render-on-miss determinism set:
`a_missed_frame_is_rendered_at_the_frame_centre_not_repeated` (empty ring, block 128 and
1024, every sample equals the offline rule), `the_frame_source_does_not_change_the_output`
(ring-filled vs inline-rendered, per-sample bit-identical), `grid_beat_is_the_offline_render_beat`
and `a_timeline_with_unsorted_oscillations_matches_the_sorted_one` (the cue→oscillation map
is by name).
