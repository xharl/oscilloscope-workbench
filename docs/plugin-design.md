# Unified plugin design — one CLAP instrument, two modes (DRAFT rev 2, 2026-12-27)

Status: **draft for iteration — direction agreed by Xavier 2026-12-27** (not yet implemented).
Supersedes the two-entry-point decision in
[`live-design.md`](live-design.md) §8 ("two plugin entry points because a CLAP binary exports
one plugin"). The separation of `owb-instrument` / `owb-show-plug` / `owb-mix-plug` was a
nih-plug limitation (`nih_export_clap!` emits one descriptor per cdylib — one id per binary),
not a design choice. The host-facing model below is the intended one.

Nothing has shipped a `.clap` file yet, so the plugin id is still free.

Revisions: rev 1 — model, modes, 51 parameters, mixer, ports. rev 2 — the mixer is an
instrument-level setting in both modes (§4); the audio input is not a second plugin identity
(§6); **one render path for every scenario** — the precomputed bank ladder is deleted (§5).

## 1. The model

| term | what it is | in the document today |
|---|---|---|
| **instrument** (a.k.a. generator) | one sound/image source: a graph + profile + motion + look + camera; produces the XY frame stream. Carries its own mixer setting | `Oscillation` (`crates/owb-project/src/osc.rs:803`) |
| **scene** | a named state of a generator: which oscillation, plus registry-id parameter overrides | `Scene { oscillation, params: BTreeMap<id, f64>, look, motion }` (`project.rs:216`) |
| **show** | a cue sheet over instruments + a clock — a composition of several instruments sequenced, cued, modulated and automated along a timeline | `Cue { oscillation \| scene, length_beats, transition }` (`project.rs:248`), `ShowRuntime` (`show.rs`) |
| **mixer** | an **instrument-level** setting: one additional audio stream (`none` / `file` / `input`) summed with the instrument's own shape frame. Part of the instrument in both modes | not yet in the document — new `Oscillation.mix` field (§4) |
| **plugin** | one CLAP instrument, one id, two modes over one runtime | new (§2) |

The two modes are **not** independent plugins: a show *contains* multiple instruments, and in
show mode the underlying instrument parameters stay live — that is the whole point of the
performance surface. The mixer is not a mode and not a separate role: it is a property of the
instrument.

## 2. One plugin, two modes

Same binary, same id, same state. `mode` is a stepped host parameter
(`instrument` | `show`), persisted in state; switching it happens on the main thread at a
block boundary behind a short fade (or under the host's `reset`).

| | `mode = instrument` | `mode = show` |
|---|---|---|
| clock | internal (the instrument's own beat clock); notes set the note rate | host transport (beat/tempo/playing) or internal |
| what drives the generator | MIDI note → loop rate + gate; CC/bend | cue sheet: beat → cue → scene → generator; `show.*` verbs; MIDI/CC/OSC/tap triggers |
| host params | 41 `inst.*` (live) + 4 `mix.*` | the same 41 `inst.*` (live, over the active scene) + 6 `show.*` + 4 `mix.*` |
| MIDI | `MidiConfig::MidiCCs` — notes, CC-learn | `MidiConfig::MidiCCs` — notes/CC as triggers per `ControlMap` |
| output | instrument frame loop, resampled at the note rate, mixed with its own audio stream | instrument frame stream for the active cue (transitions blend/morph two instruments), mixed with its own audio stream |
| preview | `owb scope` tap (D9), editor window still deferred | same |

The mixer is identical in both modes: `mix.source` / `mix.*` are instrument parameters, not a
mode-specific feature.

## 3. Parameters — one live block of 51, not one block per scene

Host-visible parameters are flat and few:

| group | count | ids | written to |
|---|---|---|---|
| `inst.*` | 41 | registry, signal class, automatable | the active generator |
| `show.*` | 6 | `show.scene/next/prev/go/hold/resume` (verbs) | the sequencer |
| `mix.*` | 4 | `mix.shape_x/shape_y/music_l/music_r` | the active instrument's mixer |
| `mode` | 1 | stepped `instrument`/`show` | the runtime |
| `mix.source` | 1 | stepped `none`/`file`/`input` | the active instrument's mixer |

**Addressing rule (recommended):** the 41 `inst.*` always refer to *the generator that is
currently sounding*. Per-scene values live in the document (`Scene.params`, already there);
live writes compose on top through the layered store that already exists —
`owb_params::resolve::ParamStore`, precedence
`Base (scene) < Track (motion/modulator) < Automation (host lane / CC-learn / OSC) < Trigger
(param action) < Manual (GUI drag)` (`crates/owb-params/src/resolve.rs:62`). Host parameter
sweeps write `Layer::Automation`, so DAW automation, CC-learn, OSC and the GUI all modulate
the same resolved value and hand it back on release.

Rejected: per-scene banks (`s03.inst.gain` …) — the parameter list becomes N×41, the host UI
is unusable, and every cue-sheet edit invalidates saved automation. If pre-automating a scene
that is *not* playing is ever needed, add one explicit indirection (`show.target_scene`) as
an extension; do not make it the default.

## 4. Mixer = an instrument-level setting

An instrument carries one additional stereo stream, summed into the same output pair by the
existing rule (`owb_dsp::mix::MixGains`):

```
out_X = shape_x · mix.shape_x + music_l · mix.music_l
out_Y = shape_y · mix.shape_y + music_r · mix.music_r
```

The mixer is a property of the instrument — the same in `instrument` and `show` mode, with no
separate plugin id and no separate mode:

- **source** `none` (default) | `file` | `input`.
- `file` — a WAV loaded off the audio thread (on state load / parameter change), the same
  path `OWB_MIX_OWB` uses today. The offline twin already exists:
  `owb project render --music <file.wav> [--mix-shape …] [--mix-music …]`, sample-for-sample
  the same rule.
- `input` — the plugin's own stereo audio input (the host track's audio), declared as part of
  the instrument's audio layout (§6). This is what `owb-mix-plug` does today as a separate
  effect; it becomes an instrument setting instead of its own plugin id.
- **In the document**: add `Oscillation.mix { source, path?, shape_gain: [gx, gy],
  music_gain: [gl, gr] }` so a show can carry per-instrument mix settings. The four `mix.*`
  host parameters override the active instrument's document values live (automation layer),
  exactly like `inst.*`.

## 5. One render path — the invariant

Rule (Xavier, 2026-12-27): **the DSP algorithm and the audio pipeline are identical in every
scenario.** Offline render, `owb play`, the GUI live thread, the plugin in `instrument` mode,
the plugin in `show` mode, with a music file or with the audio input — same stages, same
kernel, same arithmetic, same order. The offline render is the reference output; the plugin
is not a special case.

```
frame_at(beat)          generator, ProjectEngine, one frame
  → frame ring          producer thread, lookahead
  → audio thread:
      sample cursor
    → rate stage        note rate; 8-tap Blackman-windowed sinc, alias clamp,
                        frame-locked snap to k·fps
    → gate / gain ramp  velocity + deflection + gate
    → mix_into          RampedGains, shape gains + music gains
    → output + post-mix tap ring
```

- **The only per-mode difference is the frame *sequence*** — timeline (show: cue → scene →
  instrument, transitions blend/morph) vs loop (instrument: the same instrument's loop), both
  produced by the same `frame_at` rule the offline render uses. Nothing after the frame ring
  branches; instrument mode with no host transport just runs the producer on its own clock.
- **Deleted: the precomputed ladder.** `owb-instrument::voice` precomputes 17 log-spaced
  resampled copies × 2 frame rates at `initialize` (`BANK_COUNT = 17`, `Voice::new`,
  `rebuild_voice` at `lib.rs:675`) and blends two banks per block. Under one path the rate is
  applied at the cursor with the same kernel (`voice.rs::kernel`, `resample_loop`): no
  precompute, no bank memory, no rebuild. The ladder's two guards survive as pure functions
  in the shared stage — the alias clamp (`L ≥ max(stroke_count, 64)`) and frame-locked pitch
  (`sync_to_display`, snap to `k·fps`). `loop_build.rs` (`LoopSource` compiled from beat 0)
  goes with it: the instrument reads the same frame stream as the show.
- **Pitch and gain act on the audio thread** (note → rate, gate/velocity gain), so note-on
  never waits for a frame. **Geometry and look do not**: an `inst.*` geometry/look change
  invalidates the cached frame and the producer re-renders — ≤ 1 frame (~16.7 ms at 60 fps),
  the same quantisation the show already has. That is the price of one path, and it is the
  only one.
- This removes the stale-parameter gap structurally. Today only five of the 41 `inst.*` reach
  `process` (`apply_inst_params`, `lib.rs:448-483`: glide, keytrack, deflection, pitch_mode,
  gain); the other ~36 are baked into the ladder at `initialize` and never re-render. With no
  ladder the producer renders every frame from the resolved store (`ParamStore`, §3), so every
  parameter is live by construction.
- **Acceptance**, modelled on `live_output_matches_the_offline_rule_sample_for_sample`
  (already in `owb-mix-plug`): (a) show mode's audio-thread output equals an `owb project
  render` of the same document and parameters, sample for sample; (b) instrument mode with a
  fixed note script equals an offline run of the same shared pipeline; (c) the bit-exact
  pass-through configuration of §6. The invariant is enforced by construction (one function
  called from both sides) — the tests exist to keep it that way.

## 6. Ports, features, identity (the constraints)

- **Audio layout**: 2 in / 2 out, MIDI in (`MidiCCs`). `AUDIO_IO_LAYOUTS` is a per-plugin
  const, so the plugin always declares the stereo input; when the instrument's `mix.source`
  is not `input` the port is simply unconnected. There is no runtime 0-in/2-in switch.
- **The audio input is not a second plugin identity.** An instrument with audio inputs is
  ordinary: the features list is only classification keywords ("arbitrary list of keywords …
  used to classify the plugin", `clap/plugin-features.h`), and the audio port count comes
  from `clap_plugin_audio_ports` independently of it. nih-plug just stringifies
  `CLAP_FEATURES` into the descriptor (`src/wrapper/clap/descriptor.rs:49-56`) and builds the
  ports from `AUDIO_IO_LAYOUTS`. So: `[instrument, synthesizer, stereo, utility]` — no
  `audio-effect` keyword needed, and the mixer needs no effect identity.
- **Identity**: `CLAP_ID = com.owb.owb`, name `OWB`, vendor `OWB`. Free to choose: no
  `.clap` has been published.
- **Pass-through contract (D6)** survives as a parameter guarantee, not as a separate plugin:
  `mode = show`, `mix.source = input`, `mix.shape_x = mix.shape_y = 0`,
  `mix.music_l = mix.music_r = 1` ⇒ output bit-identical to input. Keep the existing
  `out == in` bit-exact test against that configuration.

## 7. Crate plan

- **New `crates/owb-plugin`** (or promote `owb-instrument`): `lib.rs` (the `Plugin` impl),
  `params.rs` (one `Params` struct: 41 + 6 + 4 + `mode` + `mix.source`), `state.rs`,
  `runtime.rs` (producer/ring for both modes), `mix.rs` (source selection + gains).
- **Absorbed as modules**: `owb-instrument::{midi, voice}` (note/gate state + the resample
  kernel and its two guards; the bank ladder and `loop_build.rs` are deleted, §5),
  `owb-show-plug::{show, clock, tap}` (sequencer), `owb-mix-plug::{rt, shared, producer, cc}`
  (the frame ring / cursor / mixer — the one pipeline, now instrument-level).
- **Deduplicated**: three near-copies of `preview.rs` (237 + 373 + 172 = 782 LOC) become one.
- **Retired**: `owb-plug` (the pre-registry prototype, 1153 LOC / 18 tests, unshipped);
  `owb-show-plug` and `owb-mix-plug` lose their ids. `owb-project` keeps the document and
  sequencing engine unchanged except the `Oscillation.mix` field.
- Existing test mass to keep green: 68 + 62 + 22 = 152 tests across the three crates.

## 8. State

One `PluginState`: `{ "params": {…51…}, "fields": { "mode", "owb" (the .owb text),
"overrides" (id → f64, the live layer), "mix" {source, path?}, "tap", "preview" } }`.
`STATE_FORMAT` bumped. No migration path needed — no state has ever shipped.

## 9. What does *not* change

- `.owb` document model (`Oscillation` / `Scene` / `Cue` / `Transition`), `ShowRuntime`,
  `Session`, `TriggerEngine`, the layered `ParamStore`, `owb_dsp::mix`, the tap ring and
  `owb-react`, `owb scope` as the standalone preview (D9), the offline CLI.
- The GUI's three surfaces (Rack / Timeline / Stage) are the same model: the plugin simply
  exposes it to a host instead of to a window.

## 10. Build order

1. **Identity + features + id**: decide Q1, set `com.owb.owb`. Nothing else depends on it.
2. **Scaffold `owb-plugin`**: `Params` (51 + 2), `state.rs`, `mode`, one `Plugin` impl with
   the 2-in/2-out layout and `process` that warns "no generator" — host-loadable and
   validated early (the `clap_entry` export + one host load is the cheap gate).
3. **The one pipeline**: lift the frame ring / cursor / resample stage / `mix_into` / tap out
   of `owb-mix-plug` into the shared crate and make `owb project render` call the same
   function — the invariant of §5 is established here, before any mode code lands. Then move
   `midi` + the resample kernel and its guards, delete the ladder and `loop_build`; keep the
   68 instrument tests green (the ladder-specific ones get rewritten against the stage).
4. **Show mode**: move `show` / `clock` / `tap`; wire the 41 `inst.*` to
   `Layer::Automation` in `ParamStore`; keep the 62 tests green plus one asserting host
   param → scene override → frame change.
5. **Mixer**: add `Oscillation.mix` + `mix.source`, the file loader off the audio thread, and
   the pass-through bit-exact test. `cc` moves with it (reserve CC 20–23 for the gains —
   CC-learn must refuse them).
6. **One preview**, retire the three crates, update `README.md`, `live-design.md` §8,
   `instrument.md`, `live.md`, `mix.md`, `windows.md`.
7. **Release packaging** (see the earlier `release.yml` plan): one `-p owb-plugin`, one
   `.clap` per platform, `clap_entry` + one headless host load in the job.

## 11. Open questions

1. **Target CLAP host(s)** — Bitwig / Reaper / Cubase 14 / FL. Not a design decision any more
   (an instrument with an audio input is ordinary); needed only to pick the host for the
   smoke test in step 2 of §10.
2. **Per-scene live automation** — is pre-automating a scene that is not currently playing
   needed (§3 Option C), or is "automate the generator that is sounding" enough?
3. **Per-scene mix in the document** — `Oscillation.mix` in the `.owb` (portable, needs a
   schema addition and validation) vs only in plugin state. Recommended: document.
4. ~~**Instrument-mode voice**~~ — **decided (§5)**: one render path, the precomputed 17-bank
   ladder is deleted, the note rate is applied at the cursor. Open sub-question: the note-to-
   sound law stays the same (`rate_hz` 20…2000 Hz, `L = fs / rate_hz`, alias clamp,
   frame-locked snap), so the instrument keeps its voice — confirm that against the current
   voice's numbers once the stage exists.
5. **Scope/timing** — do this before any plugin ships (recommended: no `.clap` in the next
   release; the merge is its own wave), or publish the three ids now and merge later.
