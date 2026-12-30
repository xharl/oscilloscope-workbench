# Shape × music mixer — offline, CLI and the desktop app

The `.owb` shape timeline is **summed** with one stereo music signal, and the sum is what
plays:

```text
out_x = shape_x · mix.shape_x + in_l · mix.music_l
out_y = shape_y · mix.shape_y + in_r · mix.music_r
```

Per channel, sample for sample, through `owb_dsp::mix::mix_into` — the one arithmetic every
mixer surface runs. Frame `k` covers `n` samples (beat `k·bpf .. (k+1)·bpf`,
`bpf = n / fs · bpm / 60`) and is rendered at its centre `(k + 0.5)·bpf`; the music slice for
frame `k` is `k·n .. k·n+n` of the input — the very rule the offline render uses for the
bed, so a live run at a beat and a render of the same project at the same beat agree sample
for sample.

| | |
|---|---|
| gains | `mix.shape_x`, `mix.shape_y`, `mix.music_l`, `mix.music_r` — ±8, defaults 1,1 (`--mix-shape`, `--mix-music`; `LiveOptions.mixShape`/`mixMusic`) |
| gain ramp | 5 ms per sample (`RampedGains`), so live gain and mute changes do not click |
| offline twin | `owb project render --music` ([`docs/project.md`](project.md)) and the Rack render (`RackRequest.mix`, below) |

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
mixing, so a GUI run and a CLI run at the same frame agree sample for sample.
The bed loader lives in `owb_audio::music::MusicBed` (shared by the CLI, the GUI and the
Rack mixer).

The SEQ preview pane draws the **post-mix** signal too. **While a live run is active the pane
draws the live thread's own post-mix block** (issue #36): `LiveRunner::turn` publishes the frame
it hands the sink — `xy` (document mixer + bed summed), `n`, the frame index, the gains echo
`[shape_x, shape_y, music_l, music_r]` and the beat — on the show's `FrameBus`, and the preview
snapshot carries `liveFrames: true` so the preview thread rasterises the newest block through the
document's own tube (`Engine::project_live_frame`). Nothing is re-evaluated for the picture: no
`frame_at`, no second bed read. `live_status` still publishes the bed path and gains (`music`,
`mixShape`, `mixMusic`) plus the live frame counter for the readouts.
**While paused** the pane evaluates the document itself: `Engine::project_frame_image` (shared by
`preview_frame` and `project_frame_raw`) loads the bed once per path (cached at 96 kHz) and runs
the same `mix_into` with bed slice `k·n..k·n+n` before the tube when the request carries `music` /
`mixShape` / `mixMusic` / `mixFrame` (= `frames − 1`); a scrubbed beat (no `mixFrame`) falls back
to `floor(beat / bpf)`.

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

**MIDI CC.** CC 20–23 are reserved for the mixer and refused for parameter bindings
(`owb-project::cc::RESERVED_MIXER_CCS`; the Rack's CC-learn shows
`MIDI refused · that CC is reserved for the mixer`). The mixer gains themselves are
signal-class registry ids (`mix.gain_a`, `mix.gain_b`, `mix.xfade`, `mix.law`) and follow the
same CC/knob rules as every other signal row.

## Headroom

Nothing limits the sum: shape XY spans most of ±1 and the music can too. The output is
unclamped f32 (the WAV writer clips at ±1); leave headroom with the gains (e.g. shape 0.7,
music 0.7) or a limiter downstream.

## Tests

- `owb-dsp::mix` (`cargo test -p owb-dsp`): the sum and per-channel gain
  (`mix_into_sums_each_channel_with_its_own_gain`), short music
  (`short_music_plays_the_shape_alone_but_still_gains_it`), non-finite inputs, the odd
  trailing sample, the 5 ms ramp (`ramp_reaches_the_target_and_settles`,
  `zero_length_ramp_steps_and_retarget_mid_ramp_is_continuous`), the fader laws
  (`fader_matches_the_spec_table`, `fader_endpoints_are_exact_for_every_law`, …) and the
  Rack gain resolver (`rack_gains_identity_at_default_for_every_law`,
  `rack_gains_absent_b_forces_music_zero`, `rack_gains_applies_db_gains_and_the_law`,
  `rack_gains_mute_zeroes_all_four_gains`).
- `owb-project` (`cargo test -p owb-project`): the `Oscillation.mix` block round-trip and
  validation, and the engine's per-frame mix rule —
  `frame_at_without_mix_or_with_the_default_mix_is_bit_identical`,
  `frame_at_with_a_file_mix_equals_hand_computed_mix_into_for_every_law`,
  `frame_at_ignores_a_stream_mix_and_notes_it_once`,
  `frame_at_applies_the_incoming_mix_through_blend_and_morph_transitions`,
  `engine_new_rejects_an_invalid_mix_block` — plus the Rack resolver tests in `rack.rs`
  (`rack_request_mix_block_deserializes_and_old_payloads_are_unchanged`,
  `mix_ids_and_the_request_mix_leave_the_graph_unchanged`,
  `mix_gains_defaults_are_shape_only`, `mix_gains_resolves_the_four_registry_ids`).
- `owb-cli` (`cargo test -p owb-cli`): `music_mix_with_a_zero_shape_plays_the_bed_then_silence`,
  `music_mix_sums_the_shape_and_the_bed_with_per_channel_gains`,
  `music_preview_png_is_the_post_mix_frame`,
  `music_usage_errors_exit_2_and_a_missing_bed_exits_1`,
  `live_music_flags_parse_and_are_validated`,
  `live_dry_with_a_music_bed_reports_it_and_a_missing_bed_is_exit_1`.
- `app` (`cd app/src-tauri && cargo test --no-fail-fast`, run by CI's `windows` and
  `app-linux` jobs): `live_runner_sums_a_music_bed_into_the_frames`,
  `render_mix_fields_scale_the_frame_before_the_tube`,
  `rack_request_carries_mix_block_and_the_four_mix_values`,
  `osc_save_open_round_trips_the_mixer_and_graph`,
  `cc_override_request_recomputes_the_mix_gains_from_the_overridden_values`,
  `project_render_preview_draws_the_post_mix_signal`,
  `stream_capture_mixes_channel_b_and_publishes_the_live_frame`.
