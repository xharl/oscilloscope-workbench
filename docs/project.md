# Oscillation, project, and the project workbench

Design note for the timeline layer (2026-12-25). Vocabulary (user-fixed):

| word | file | what it is |
|---|---|---|
| **oscillation** | `.osc` | One animation, self-contained: graph + tube look + motion + scanner. Opened in the desktop GUI's **Rack** (instrument plate). |
| **project** | `.owb` | A setlist: project settings, **all** its oscillations, their order, lengths (bars/beats) and transitions, the MIDI trigger map. A project is one portable file. |
| **project workbench** | — | The desktop GUI's **Sequencer (SEQ)** surface: cue deck, scene signal/Look, transitions, transport, triggers, live config. Implemented on the TEK-2400 plate. |

Transition kinds in v1: **`blend`** and **`morph`** (plus the implicit `cut` when a cue has no
transition). Sync: internal tempo now, **MIDI clock** next; Ableton Link later.

CLI entry points (crate `owb-cli`): `owb osc render <file.osc>` (one oscillation, honouring the
file's look), `owb project render <file.owb>` (the timeline to WAV / PNG at a beat / mp4) and
`owb project play <file.owb>` (live: internal or MIDI clock, `--dry` device-free, `--quantise`).

- Render surface (`owb project render`): every frame plays through the **look of the cue that
  owns its beat** (`Project::locate` — the incoming cue during a transition), the same look
  `owb osc render` plays a one-oscillation file with. The tube *profile* stays the first cue's
  for the whole render (`owb project render` has no `--profile`). In `--video` one simulator
  runs while the look is unchanged, so the phosphor carries over; a cue whose look differs
  starts a fresh tube (tables rebuilt, phosphor and analog state reset) at its first frame.
  `--out` builds a fresh simulator for the cue at `--beat`.

- **Mixer — offline parity first** (`owb project render --music <file.wav>`): the music signal
  is summed into the shape pair before anything is drawn or written, sample for sample:
  `X = shape_x·shape[0] + music_l·music[0]`, `Y = shape_y·shape[1] + music_r·music[1]`
  (`owb_dsp::mix::mix_into`). The gains are per channel — `--mix-shape <g|gx,gy>` (default
  1,1) and `--mix-music <g|gl,gr>` (default 1,1 with `--music`; `|g| <= 8`). Frame `k` takes
  bed samples `k·n .. k·n+n` of the stream (the bed is converted to the render's `--fs`
  once, stereo-linked; a bed that ends plays zero music), so the WAV, the MP4 and the
  `--out` PNG all carry the **post-mix** signal — the preview draws what the scope draws.
  The same `mix_into` is what the live paths call for their frame slice — `owb project play
  --music`, the GUI live run and the Rack mixer (`docs/mix.md`): an offline render and a live
  run at the same position agree sample for sample. There is no limiter: the sum can exceed
  ±1 and the WAV writer clips at ±1 — leave headroom with the gains.

## 1. `.osc` — one oscillation

```json
{
  "format": "owb.osc/1",
  "name": "intro",
  "profile": "ideal-dc",
  "graph": { "...": "owb-graph Graph JSON (source → fit → transform → scan)" },
  "motion": { "preset": "sway", "period_beats": 2.0, "amp": 0.10, "phase": 0.0, "tracks": [] },
  "look":  { "exposure": 3.6, "bloom": 0.35, "halo": 0.06, "slow_frac": 0.04, "slow_tau_ms": 50.0 },
  "mix":   { "source": "file", "path": "bed.wav", "law": "smooth",
             "gain_a": 0.0, "gain_b": -1.9, "xfade": 0.25, "mute": false },
  "cc_bindings": [ { "cc": 74, "param_id": "xform.tx" } ],
  "tap_modulators": [ { "target": "warp.amount", "feature": "low", "amount": 0.6, "offset": 0.1 } ],
  "camera": { "mode": "persp", "dist": 5.0, "yaw": 0.3, "pitch": 0.2, "fov": 50.0, "ortho_h": 1.0 },
  "morph":  { "target": { "kind": "oscillation", "name": "logo" }, "mode": "auto", "t": 0.0 },
  "notes": "optional text"
}
```

- `graph` is the existing graph JSON (same as the editor's Project tab). The scan node owns
  `n` (samples per frame) and its order/budget/blanking.
- `motion` is a `MotionSpec`: `preset` (the `MOTION_PRESETS` index list — `off`, `sway`, `spin_x`,
  `spin_y`, `spin_z`, `tumble`, `orbit`, `bob`, `pulse`, `roll`, `flip_x`, `flip_y`, `wobble`,
  `custom`), the preset's numbers (`period_beats`, `amp`, `phase`), an optional `loop` (written
  only when `false`; it is the preview/loop length in frames) and `tracks` — the `custom`
  preset's own list of `{ target, source, amount, offset, period_beats, phase, mode }` rows
  (`source` = `{ "kind": "keyframes" | "lfo" | "envelope", … }`, `mode` = `add` | `set`, `target`
  an `xform.*` registry id). The same transform modulation as the old sway/spin/pulse, but
  **phase is a function of the beat** (`phase = local_beat / period_beats + phase0`) instead of
  the frame index, so a project's animation is beat-synchronised. A legacy `{"mode": "...",
  "period_beats": …, "amp": …, "phase": …}` block still parses (its `mode` resolves to the
  matching preset, `spin` → `spin_z`); absent = the default spec (preset `off`, empty `tracks`).
  A document whose `tracks` is empty and whose `loop` is the default writes the five-key shape.
  See [`docs/gui.md`](gui.md) §Motion Tracks sheet for the GUI editor and
  [`docs/live-design.md`](live-design.md) §4.2.1 for the track model.
- `look` is the tube (the editor's "Tube" inspector); absent = `CrtLook::default()`.
- `mix` is the oscillation's output stage (`docs/mix.md` § "Rack mixer — the oscillation
  document block"): channel A is the generator, channel B is a stereo WAV bed
  (`source: "file"`, `path` relative to the document when inside it, else absolute) or a
  live audio input (`source: "stream"`, `device` = host-local cpal id, absent = the default
  input; Rack-only — project/offline consumers render channel A only). `gain_a` / `gain_b`
  are in **dB** (`-60` = off … `+12`, `0` = unity), `xfade` is the crossfade position
  `0…1`, `law` is `linear | equal_power | smooth` (default `smooth`) and `mute` silences
  the output everywhere. **Absent = the mixer is off with those defaults**, so an existing
  document writes no `mix` key and round-trips byte-identical. Validation: gains finite in
  `-60..=12`, `xfade` finite in `0…1`, `source = file` needs a non-empty `path`; the bed
  itself is resolved and checked when the document is prepared (a missing or non-stereo
  bed is a load error naming the oscillation, the same asset rule imports follow).
- `cc_bindings` is the oscillation's live MIDI CC map (`owb-project::cc`): an array of
  `{ "cc": <0..127>, "param_id": "<registry id>" }` entries — the same flat snake_case
  schema as the instrument's CC-learn binding (`cc`, `param_id`, unknown fields refused).
  Each entry binds one CC number to one **signal-class** registry parameter (`xform.tx`,
  `motion.preset`, `mix.xfade`, …); validation refuses `cc > 127`, **CC 20–23** (reserved
  for the mixer — the instrument's reservation), screen/look/verb ids (preview-only /
  actions, never values) and a duplicate `cc` inside one oscillation (one CC → one
  param). Bindings ignore the MIDI channel: the latest value seen on any channel 0–15
  wins. **Absent = no bindings**, so an existing document writes no `cc_bindings` key
  and round-trips byte-identical; an inline `.owb` oscillation carries the same array.
  Live scaling (`owb_project::apply_cc_overrides(values, bindings, tap)`): each binding's
  latest 7-bit value maps linearly onto the registry spec's `min..=max` (`0` → min, `127`
  → max, `64` ≈ mid; a stepped selector rounds to the nearest index) and resolves through
  `owb_params::resolve`; only ids whose value changed are reported and `values` is left
  untouched when a CC has not been seen.
- `tap_modulators` (issue #25) is the oscillation's audio-tap modulator list: `{ "target": "<registry
  id>", "feature": "level" | "low" | "mid" | "high" | "flux", "amount": 1.0, "offset": 0.0 }` rows
  (`amount` defaults to `1.0`, `offset` to `0.0`; unknown fields are refused). Each row maps one
  tap feature of the live music input onto the parameter's native range: `t = clamp(offset +
  amount · feature, 0, 1)`, `value = min + t · (max − min)`, latched into the parameter store's
  `Layer::Track` **once per tap frame** (one tap frame per video frame) — the Rack play thread
  latches from channel B (bed slice or capture read, pre-mix) and a live run from its `--music`
  bed ([`docs/live.md`](live.md) §tap). **Absent = no modulators**, so an existing `.osc` writes
  no key and round-trips byte-identical.
- `camera` is the oscillation-level default `project` node (`{ "mode": "ortho" | "persp", "dist",
  "yaw", "pitch", "fov", "ortho_h", "target_x", "target_y", "target_z" }`; defaults `ortho`,
  `dist 5.0`, `fov 50.0`, `ortho_h 1.0`, the angles and target 0). Absent (or the identity
  camera) leaves the graph untouched; a graph that already carries its own `project` node keeps
  that camera — the document's default is appended before the scan only when the graph has none.
- `morph` is the oscillation-local morph ([`docs/live-design.md`](live-design.md) §4.3):
  `{ "target": …, "mode": …, "t": …, "sweep"?: … }`. `target` is `{ "kind": "variant", "fit"?:
  {…}, "xform"?: {…}, "warp"?: {…}, "cam"?: {…} }` (shape B is the same source through a second
  parameter set) or `{ "kind": "oscillation", "name": "<embedded oscillation>" }` (shape B is
  that oscillation's pre-scan geometry; `Project::validate` refuses a name that is missing or is
  the oscillation itself). `"mode"` is `"auto" | "pair" | "single"` (default `auto`), `"t"` in
  `0..=1` (default `0`) and an optional `"sweep": { "from", "to", "ease" }` drives `t` across the
  playing cue's span (`from`/`to` in `0..=1`, `ease` `linear | in | out | in_out`; when present
  the static `t` is ignored). Absent = no local morph.
- `profile` names a `ScopeProfile` (`ideal-dc`, `ac-soundcard-15.9hz`, `tek-2205-like`,
  `vectrex-like`, `dso-xy-like`); absent = `ideal-dc`.
- Everything needed to recreate the oscillation is inside the file: no external references.

## 2. `.owb` — one project

```json
{
  "format": "owb.project/1",
  "name": "set-1",
  "bpm": 120.0,
  "meter": [4, 4],
  "clock": "internal",
  "loop": true,
  "settings": { "resolution": 512, "preview_resolution": 256 },
  "oscillations": [ { "...": "Oscillation, inline (same object as the .osc body without format)" } ],
  "scenes": [
    { "name": "intro", "oscillation": "intro", "params": { "look.exposure": 0.6 },
      "look": { "exposure": 2.4 }, "motion": { "mode": "sway" } }
  ],
  "cues": [
    { "oscillation": "intro", "length_beats": 16.0, "transition": { "kind": "cut" } },
    { "scene": "intro", "length_beats": 32.0,
      "transition": { "kind": "morph", "beats": 4.0, "ease": "in_out" } },
    { "oscillation": "intro", "scene": "intro", "length_beats": 16.0,
      "transition": { "kind": "blend", "beats": 2.0, "ease": "linear" } }
  ],
  "triggers": [
    { "on": { "note": 60 }, "action": "next" },
    { "on": { "cc": 21 }, "action": "goto", "cue": 0 },
    { "on": { "cc": 22, "value": 0.5 }, "action": "scene", "scene": "intro",
      "quantise": "next_bar" },
    { "on": { "osc": "/owb/session/next" }, "action": "param", "id": "warp.amount",
      "range": [0.0, 1.0], "curve": "linear" },
    { "on": { "audio": { "kind": "onset", "band": "low", "threshold": 0.6 } },
      "action": "next" }
  ],
  "automation": [
    { "sample": 0, "id": "warp.amount", "value": 0.25 },
    { "sample": 48000, "id": "warp.amount", "value": 0.75 }
  ],
  "tap_modulators": [
    { "target": "fit.margin", "feature": "flux", "amount": 0.5, "offset": 0.2 }
  ]
}
```

- **oscillations are embedded** (array, referenced by `name`); importing an `.osc` copies it in.
  Names are unique; every cue's `oscillation` must resolve; the project is self-contained.
  Each inline oscillation carries the same optional blocks as a standalone `.osc` (§1): `mix`,
  `cc_bindings`, `tap_modulators`, `camera`, `morph` — one struct, both files, and a project that
  sets none of them writes none of those keys.
- **timing**: cues are contiguous, `length_beats` in beats, in the meter the UI displays as
  bars/beats (`meter: [4,4]` → 4 beats per bar). Cue *i* starts at `Σ_{j<i} length_beats`.
  `loop: true` wraps from the end of the last cue back to cue 0 (its transition applies); `false`
  holds the last cue at its final beat.
- **transition** belongs to the incoming cue and happens over its first `beats` beats
  (`cut` → `beats = 0`). `ease`: `linear | in | out | in_out`. `beats ≤ length_beats` (validated).
- **triggers**: see §6.3 for the full source/action table; every trigger field except `on`
  and `action` is optional, and the old `note`/`cc` rows still parse exactly as before.
- **scenes**: optional (see §6.1); a project with no `scenes` writes no `scenes` key, a cue
  without `scene` writes no `scene` key, and a trigger without `quantise` writes no
  `quantise` key — an old `.owb` round-trips byte-for-byte in structure.
- **automation** (issue #24): the recorded control track — a live take written into the
  document as `{ sample, id, value }` moves, in sample order. `sample` is a position on the
  96 kHz show grid (`AUTOMATION_FS`), not a beat: `automation_sample(beat, bpm) = round(beat ·
  60/bpm · 96000)` is the one mapping, so a take keeps the timing it was performed at even if
  the tempo is edited later. A move is sample-and-hold — it stays in force until the next move
  of the same id — and `Project::automation_at(sample)` returns the set in force. `ProjectEngine`
  applies it per frame: the moves in force at the frame's sample are written after the motion
  track, so a recorded move beats a motion write of the same id. `id` must be a registry value
  id and `value` finite (a verb id, an unknown id, a non-finite value or an out-of-order track
  is a document error, named by the writer). A project with no take writes **no** `automation`
  key, so an older `.owb` round-trips unchanged and renders bit-identically.
- **tap_modulators** (issue #25): the show-level audio-tap modulators, the same row shape as the
  oscillation's list (§1) — registry ids driven by the live music tap. The live runs (`owb
  project play`, the GUI live session, `owb show`) install them on the `Session` and latch them
  once per tap frame into `Layer::Track`; `Session::new` reads them from the document, so the
  mapping survives save/load instead of living in a runtime. The Rack's own modulators are the
  `.osc`'s `Oscillation.tap_modulators`; a project with neither writes no key. Details and the
  acceptance table: [`docs/live.md`](live.md) §tap.
- **validation errors** name the offending cue/oscillation/scene/trigger/automation move (load must fail
  cleanly, never panic).

## 3. Engine semantics (`ProjectEngine`, crate `owb-project`)

A **pure function of beat** (no wall clock, no RNG): `frame_at(beat) -> Result<Frame, String>`
(and the matching audio path: the same frames scanned already contain XY). Given beat `b`:

1. locate the cue: `i` with `start_i ≤ b < start_i + length_i` (wrap with `loop`).
2. each side of a transition is evaluated at its own **local beat**:
   - incoming: `b − start_i`;
   - outgoing (when `b < start_i + transition.beats`): `b − start_{i−1}` (it keeps animating
     past its nominal length; beat-driven motion wraps by `period_beats`).
3. amount `a = ease(progress)` where `progress = (b − start_i) / transition.beats`.
4. compose:
   - **cut** (or `a = 0`): the incoming frame.
   - **blend**: both sides scanned to frames of the same `n` (validated: all oscillations in a
     project must yield the same samples per frame, else load error). Weighted sample
     **selection** (Bresenham accumulator over `a`): each output sample comes from A or B with
     proportion `1−a : a`. Both shapes keep their full amplitude; their *brightness* cross-fades
     (fewer samples drawn per frame on the fading side). Same arithmetic for any beat.
   - **morph**: both sides evaluated to **Geo** (the graph's pre-scan geometry node), each side
     read with **its own motion at its own local beat** (`in_local` for the incoming cue,
     `out_local` for the outgoing one — same rule as step 2, so both keep animating for the whole
     window), a `MorphPlan` built between them (`owb_geom::morph::MorphMode` default), `eval(a)` →
     the morphed Geo → scanned with the incoming scan params. The read is the geometry node's
     ancestor closure only (the scan does not run again). Cached in two levels (issue #42): the
     **correspondence** (stroke pairing, direction, seam) is keyed on the pair's topology and
     solved once from a canonical pose (each side at its own local beat 0), and the **plan
     geometry** is re-fitted at the current pose whenever either side's points move — so a
     static pair builds one plan for the window, a swaying pair keeps one correspondence for the
     whole window, and the frame is always the current pose. A topology change (stroke count,
     id, point count, closed flag) solves a new correspondence. At the endpoints (`a ≤ 0` /
     `a ≥ 1`) no correspondence is built: that side's own Geo, motion included, is scanned, so
     `a = 0` is the outgoing side's frame at `out_local` and `a = 1` the incoming side's at
     `in_local` (only the frame index stays the incoming cue's).
5. `ctx.frame` for the scan = `floor(local_beat_s · fs / n)` per side (so `scan`'s own frame-based
   behaviour follows the beat too).
6. **scene overrides** (`docs/project.md` §6.1): when a cue names a scene, that cue's side
   applies the scene's state on top of its oscillation, at that side's own local beat. The
   scene's `params` are written on top of the oscillation's graph values: every registry id
   that resolves to a graph node slot (`owb-project`'s `targets::target_for` →
   `targets::write`, clamped through the registry spec) replaces that node parameter —
   `fit.margin`, `warp.amount`, `xform.*`, `scan.order` / `scan.budget` / `scan.blank_samples`
   / `scan.blanking`, `morph.t`, … — while ids with no graph slot (`look.*`, `inst.*`, `mix.*`,
   `render.*`, `show.*`, `warp.kind`) and ids whose node the oscillation's graph lacks touch
   no frame. `motion.*` ids are motion fields, not graph parameters: they refine the cue's
   motion spec (`motion.amp`, `motion.period_beats`, `motion.phase` replace its numbers,
   `motion.preset` selects the `MOTION_PRESETS` entry by rounded index, `motion.loop` is
   accepted but is a preview loop length with no frame effect). `Scene.motion` replaces the
   oscillation's motion for that cue (the `motion.*` params refine that override; absent =
   the oscillation's own). The engine compiles each distinct (oscillation, scene) override
   pair once at `ProjectEngine::new`: the cue renders a variant of its oscillation whose graph
   carries the scene's node values and whose motion is the scene's motion spec, while a cue
   without a scene — or a scene whose overrides change neither the graph nor the motion
   spec (empty `params`/`motion`, screen-class ids only) — reuses the oscillation's own
   compiled plan and renders byte-identically. A cue that names only a scene borrows the
   scene's oscillation for the compile. The frame budget `n` stays the project's
   `samples_per_frame` (a scene `scan.samples` entry does not change it — `blend` requires
   one frame length; the other `scan.*` ids take effect). During a blend or morph transition
   each side's scene applies to that side at its own local beat, exactly like motion.
   `Scene.look` is **screen-class**: the engine does not composite it. `Project::appearance_at(beat)`
   returns `(Option<&OscLook>, &str)` for the cue that owns the beat (the incoming cue during
   a transition): the scene's `look` override or `None` when the cue has no scene or its
   scene leaves the look to the oscillation, plus the name of the oscillation the cue
   resolves to (its own, or the scene's when the cue names none). The app/CLI reads that
   getter to choose the preview tube; `owb osc render`/`project render` keep the
   per-cue look rule of §5.
7. each side's document mixer (`Oscillation.mix`, §1) is applied to that side's scanned frame
   **before the tube** — `X = A_x·(g(db_a)·a) + B_l·(g(db_b)·b)`,
   `Y = A_y·(g(db_a)·a) + B_r·(g(db_b)·b)` through `owb_dsp::mix::mix_into` with the gains
   `owb_dsp::mix::rack_gains(db_a, db_b, xfade, law, has_b, mute)` (constant — no ramp,
   offline parity). For `source = file` channel B is the stereo bed slice `k·n .. k·n+n`
   of the side's local frame index `k` (the bed is loaded once per path at the profile's
   stream rate and cached). `source = stream` is Rack-only: the side renders channel A
   only and the project notes it once
   (`project: oscillation "intro" mix source "stream" is Rack-only — channel B silent`).
   `mute = true` makes the mixed frame exact zeros for every source and notes
   `note: oscillation "intro" mix mute on — output silent` once. A blend/morph transition
   therefore blends/morphs the two mixed sides. `owb osc render`, `owb project render`,
   `owb project play`, `owb show` and the GUI's SEQ/preview paths all read this one
   `frame_at` rule; the Show's own `--music` timeline bed still sums on top of it.

Caching: compiled graph plans per oscillation are kept across calls; a `ProjectEngine` is
sequential-friendly (called once per frame in increasing beat order by a live loop, or at
arbitrary beats by a seek — both must give the same frame for the same beat; any state that
cannot be re-derived from the beat must be rebuilt on a backwards seek).

Out of scope for the engine (explicitly): Ableton Link (the optional `ablink` peer in
[`docs/link.md`](link.md) is not wired to a transport or to `Session`), per-cue OSC triggers
beyond the existing `/owb/` mapping, and MIDI-note play (the CLAP instrument is retired).
Recording inside a project is the `automation` track (§2); audio output and the live loops
belong to the hosts (`owb project play`, `owb show`, the app's Go live).

**Cost note — dense geometry in morphs.** A cross-cue `morph` transition or a local
`Oscillation.morph` resamples both sides and re-fits each pair's similarity per evaluated
beat, so the cost scales with the stroke point count. In a cue with a cross-cue morph
transition plus a local variant morph, an `import-parametric` curve at `n = 2048` with a
`resample` node at `max_step = 0.002` measured 55–63 ms/frame in `frame_at`; retuning the
curve to `n = 1024` and the `resample` step to `0.02` brought it to 5.4 ms/frame. Prefer
coarser parametric density in morph-heavy cues. (Those figures are pre-#42, when the
assignment and the offset/direction search also re-ran every frame; since #42 only the
geometry is re-fitted per frame and the search runs once per topology.)

## 4. MIDI clock follower (`owb-control`, module `clock`)

`MidiMsg::{Clock, Start, Continue, Stop}` already parse (`midi.rs`). A follower turns the 24-ppqn
tick stream + timestamps into a transport estimate:

- `Start` → beat = 0, playing = true; `Stop` → playing = false (beat frozen); `Continue` → playing
  = true (beat kept); `Clock` → one tick (beat += 1/24), refine the tick period.
- tempo estimate: implemented as a 64-tick least-squares slope with a phase anchor after the
  start tick (`owb-control/src/clock.rs`; the design sketch was an EMA / 1-pole PLL); outlier
  rejection on the tick interval; clamped to 20–300 bpm; `valid` only after ≥ 24 ticks.
- `estimate(now)` returns `{ bpm, beat, playing, valid }`, extrapolating the beat from the last
  tick by `now − last_tick` at the estimated tempo (so frames between ticks get a smooth beat).
- Jitter target: ±5 ms tick jitter → tempo error < 0.5 %, beat error < 0.01 beat (< 1 frame at
  60 fps / 120 bpm).

## 5. Project workbench (screen) — UI contract

The desktop GUI's **Sequencer (SEQ)** implements this contract on the TEK-2400 plate; the
engine side provides everything in §2–§4.

- **Timeline strip**: the SEQ deck shows up to nine cue modules (width ∝ `length_beats`,
  transition glyph and label, index, length, name) with a ruler, beat scrubber, carriage and
  loop marker; click selects + seeks, `Digit1`–`Digit9` jump to a cue (paging beyond nine).
  Each module's glass tile is the cue's **first settled frame** rendered as a thumbnail
  (`project_thumbnail`, issue #22): a `cut` cue's settled beat is its start beat, a `blend` /
  `morph` cue's is the first frame past its transition window (its literal first frame is the
  outgoing cue at amount 0). Thumbnails are per-visible-page, one request at a time, deferred
  while the transport plays or a cue edit is in flight, and cached on a fingerprint of the
  frame's inputs.
- **Transport row**: `#wbRewind`, `#wbPrev`, `#wbPlay`, `#wbNext`, BPM field (`#wbBpm`,
  clamped 20–300), loop switch, quantise key, beat/BPM readouts; `Space`, `L`, `G` live.
- **Cue field**: kind `cut|blend|morph`, ease `linear|in|out|in_out`, `BEATS`, `LEN`
  (0.25–1024, 0.25 step), add / delete / reorder; each edit is one coalesced `project_save`
  batch per animation frame (validation errors roll back and show the engine message).
- **Scene panels**: signal rows (`FIT`, `WARP`, `MOTION`, `PERIOD` — cue-local scene overrides)
  and preview-only Look rows (`look.exposure/bloom/halo/persistence`) for the selected cue.
- **Trigger map**: the jack bay summarises up to six rows; the trigger sheet (`EDIT`) edits
  `On / Value / Action / Target`, adds rows, keeps rows it cannot edit as read-only
  pass-throughs verbatim and saves the map with `project_save`. The bay's `ARM` key gates its
  own fire buttons (`live_arm`): with the bay armed and a live run listening, a clickable
  `scene` row posts `live_fire { row }` and the row lands on the run's quantise; a mapped
  controller note/CC still fires its row either way.
- **Live config**: dry, clock `internal|midi`, MIDI port + refresh, OSC port, quantise
  `now|beat|bar`, output device, live readout; **Go live / Stop** (`live_start`/`live_stop`).
  The take recorder (`live_record`, issue #24) is explicit arm / disarm: while armed the run
  records one `AutoMove` per changed, trigger-written `param` id on the 96 kHz grid; disarming
  publishes the take (`live_take`) and the host can write it into the document with one
  `project_save` `automationSet` op. The take holds `param` moves only — scene switches and cue
  jumps are not recorded.
- **Audio-tap modulators**: the document's `tap_modulators` (oscillation and show level) have
  no SEQ control; they are authored in the `.osc`/`.owb` and take effect on the live runs and
  the Rack play thread ([`docs/live.md`](live.md) §tap).
- **Files**: Open/Save `.owb`, Render sheet for WAV/MP4/PNG outputs; standalone `.osc`
  open/save lives on the Rack (`osc_open`/`osc_save`). `+ OSC` snapshots the Rack's instrument
  and `IMPORT .osc` imports a file into the open project, each with a cue that plays it
  (`oscAdd` + `cueAdd`). Opening an embedded oscillation from a cue module in the Rack editor
  is not wired.
- **Stage**: `#wbStage` / `F` enters Stage from SEQ; `Esc` returns.

## 6. Scenes and the trigger table

### 6.1 Scenes and cue scene references

A **scene** is a named state in the `.owb` file:

```json
"scenes": [
  { "name": "intro", "oscillation": "logo",
    "params": { "look.exposure": 0.6, "warp.amount": 0.3 },
    "look": { "exposure": 2.4 },
    "motion": { "mode": "sway" } }
]
```

- `name` is non-empty and unique among the project's scenes.
- `oscillation` is optional and names an embedded oscillation. When absent, the scene is a
  parameter / look / motion state that only a cue's own oscillation can complete.
- `params` maps **registry ids** (`owb_params`, e.g. `look.exposure`, `warp.amount`) to
  values. Every id must exist in the registry, must not be a `verb` id (a host action), and
  its value must be finite; unknown ids, verbs and non-finite values are load errors naming
  the scene and the id. Values are clamped through `owb_params::resolve` when the scene is
  resolved (an out-of-range finite value clamps into the spec range). A `params` id that
  names a graph node slot overrides that node parameter (the engine writes it through
  `targets::write`); `motion.*` ids are motion fields, not graph parameters:
  `motion.amp` / `motion.period_beats` / `motion.phase` refine the motion's numbers,
  `motion.preset` selects the `MOTION_PRESETS` entry by its rounded index, and `motion.loop`
  is accepted as scene data but is a preview loop length (frames) with no effect on a scanned
  frame. `look.*`, `inst.*`, `mix.*`, `render.*`, `show.*` and ids whose node the
  oscillation's graph lacks touch no frame (the look is read through
  `Project::appearance_at`, §3 step 6).
- `look` and `motion` are optional `OscLook` / `OscMotion` overrides; absent = the
  oscillation's own. `Scene.motion` is the base motion of the cue that names the scene and
  `motion.*` entries in `params` refine it on top; `SceneState::motion` carries the refined
  `OscMotion` and `SceneState::motion_spec()` the full engine `MotionSpec` (including a
  preset bundle that `OscMotion` cannot spell, such as `spin_x`).
- Validation errors name the scene (`scene i ("name"): …`) and the offending id, as for
  cues and oscillations.

A cue gains an optional `scene` reference (`"scene": "intro"`). A cue may name its own
oscillation, a scene, or both:

- cue names only `oscillation`: behaves exactly as before;
- cue names only `scene`: the scene supplies the oscillation (the scene must name one);
- cue names both: the cue's oscillation is used, the scene supplies `params` / `look` /
  `motion` on top;
- a cue must resolve to an oscillation either way (unknown scene / unknown oscillation /
  neither named is a validation error).

`Project::cue_oscillation` and `SceneState::for_cue` implement this resolution;
`SceneState::for_name` / `SceneState::for_scene` resolve a scene directly (a scene named
directly must name an oscillation).

### 6.2 Trigger sources and actions

`Trigger.on` is a flat object with exactly one source key (CC may also carry `value`):

| `on` | fires when | releases when |
|---|---|---|
| `{ "note": 60 }` | note-on (velocity > 0) | note-off or velocity-0 note-on |
| `{ "cc": 21 }` | CC movement (value > 0) | CC value 0 |
| `{ "cc": 21, "value": 0.5 }` | CC crosses the threshold upwards (`v/127 ≥ value`) | falls back below |
| `{ "osc": "/owb/session/next" }` | an OSC message on that exact address | never (impulse) |
| `{ "audio": { "kind": "onset", "band": "low", "threshold": 0.6 } }` | onset at/above threshold, or level crossing it | level falls back below |

`action` is one of:

- `next`, `prev`, `hold`, `resume` — the same session playhead verbs as before;
- `goto` with `cue` (0-based index or oscillation name);
- `scene` with `scene` (a scene name; unknown scene is a validation error);
- `param` with `id` (a registry id) and optional `value` (absolute set), `range`
  (`[min, max]`, momentary sweep while the source is held) and `curve` (`linear` today).
  `id` must be a registry value parameter (not a verb); `value` must be finite; `range`
  must be finite with `min ≤ max`. The row shape picks the mode: `range` → momentary,
  `value` (without `range`) → set, neither → toggle between the spec's min and max.

Any row may carry `quantise`: `now | next_beat | next_bar`. Absent, the trigger engine
applies the table default: `next`/`prev`/`goto`/`hold`/`resume` keep the session's desk
default (unchanged); `scene` defaults to `next_bar`; `param` defaults to `now`. A row's own
`quantise` always wins. Trigger validation rejects note/CC numbers > 127, non-finite or
out-of-`0..=1` CC/audio thresholds, OSC paths not starting with `/`, unknown cue/scene/param
ids, and malformed value/range; errors name the row and the offending value.

The old rows (`{"on":{"note":60},"action":"next"}`, etc.) parse and serialise exactly as
before: no `quantise`, no `scenes`, no `scene` keys are written unless present.

### 6.3 Cue and scene edits (`owb-project`, module `cue_edit`)

`Project` carries the validated edit surface the GUI's Sequencer (and any other host) uses to
change a document without hand-building JSON. Every method works on a candidate copy of the
project, runs `Project::validate` on it and only then replaces the project: a refused edit
changes nothing and returns `Err(String)` naming the offending cue, scene or id (the same
wording a load error uses). Cue starts and totals are derived from the cue vector
(`cue_start_beats`, `total_beats`), so inserting, moving, resizing or removing a cue keeps
the timeline contiguous with no stored start beats to update.

```rust
// cues — `Cue` has no name field; a cue is labelled by its oscillation or its scene
Project::add_cue(&mut self, after: Option<usize>, cue: Cue) -> Result<usize, String>;
Project::remove_cue(&mut self, index: usize) -> Result<Cue, String>;
Project::move_cue(&mut self, from: usize, to: usize) -> Result<(), String>;
Project::set_cue_length(&mut self, index: usize, beats: f64) -> Result<(), String>;
Project::set_cue_transition(&mut self, index: usize, kind: TransitionKind, beats: f64, ease: Ease)
    -> Result<(), String>;
Project::set_cue_oscillation(&mut self, index: usize, name: &str) -> Result<(), String>;
Project::set_cue_scene(&mut self, index: usize, scene: Option<&str>) -> Result<(), String>;

// scenes
Project::unique_scene_name(&self, base: &str) -> String;
Project::ensure_scene(&mut self, name: &str, oscillation: Option<&str>) -> Result<(), String>;
Project::set_scene_params(&mut self, name: &str, params: BTreeMap<String, f64>) -> Result<(), String>;
Project::set_scene_param(&mut self, name: &str, id: &str, value: f64) -> Result<(), String>;
Project::set_scene_motion(&mut self, name: &str, motion: Option<OscMotion>) -> Result<(), String>;
Project::set_scene_look(&mut self, name: &str, look: Option<OscLook>) -> Result<(), String>;
Project::remove_scene(&mut self, name: &str) -> Result<Scene, String>;
```

- **Cues.** `add_cue` inserts `cue` after cue `after` (`None` appends at the end) and returns
  its index; an out-of-range `after` is refused naming the index. `remove_cue` refuses to
  remove the last cue (`a project needs at least one cue`) and refuses any removal that would
  leave a trigger dangling (a `goto` index past the end or a `goto` name no remaining cue
  carries — validation catches it and rolls the edit back). `move_cue(from, to)` moves the
  cue at `from` to index `to` (`from == to` is a no-op); a `goto` trigger naming a cue by
  index refers to the index, not the cue, so reordering changes which cue such a trigger
  reaches — the document's existing rule. `set_cue_length` refuses non-finite, `<= 0` and a
  length shorter than the cue's stored transition beats. `set_cue_transition` stores
  `kind`/`beats`/`ease` as given (nothing is normalised; a `cut` still stores its `beats`,
  which must stay `<= length_beats`). `set_cue_oscillation` and `set_cue_scene` refuse a name
  that does not resolve and a cue left with neither an oscillation nor a resolving scene;
  `set_cue_scene(index, None)` clears the reference.
- **Scenes.** `ensure_scene` creates a scene with the given name and optional
  `oscillation` (a bare scene when `None`) if it does not exist; an existing scene is left
  untouched (idempotent). A blank name or an oscillation the project does not embed is
  refused. `unique_scene_name(base)` returns the trimmed `base` when free (`"scene"` when
  blank) else `base-2`, `base-3`, …; together with `ensure_scene` this is how a host names a
  scene it creates without colliding, so the edit surface cannot introduce duplicate scene
  names (a hand-built duplicate is still a validation error). `set_scene_params` replaces
  the whole map; `set_scene_param` inserts or replaces one registry id; both validate the id
  (must exist, must not be a host verb) and that the value is finite, naming the scene and
  the id. `set_scene_motion` / `set_scene_look` set or clear (`None`) the overrides and
  validate the motion/look values naming the scene. `remove_scene` refuses while a cue
  references the scene or a `scene` trigger switches to it (error names the scene and the
  cue/trigger); a missing scene is an error naming the scene.
- **Round-trip.** Edits touch only the fields they name: triggers, settings, oscillations
  (including `mix` blocks), BPM, meter, clock, loop and project name survive a save/load
  round-trip byte-identically (`to_project_json` → `parse_project` → same JSON).

## 7. Scene runtime (`owb-project`, module `scene`)

`SceneState` is a `Scene` resolved into plain render data: `name`, `oscillation`, clamped
`params` (`BTreeMap`), `look`, `motion`. Resolution is deterministic and reads no clock.
`motion` is the scene's `motion` override (else the oscillation's own) with the
`motion.amp` / `motion.period_beats` / `motion.phase` entries of `params` applied, and
`SceneState::motion_spec()` is the full engine `MotionSpec` (adding a `motion.preset`
bundle selection; `motion.loop` is inert). `SceneState::apply` writes the state back into a
copy of the project — look and motion on the oscillation, `params` into graph nodes through
`owb_graph::modules::registry_id` (a parameter with no node in that graph is left alone) —
so compiling the project with `ProjectEngine` renders the scene. (The engine's own cue
scene-override path compiles a variant per (oscillation, scene) pair instead — §3 step 6 —
and routes the ids through `targets::target_for`/`targets::write`.) The copy keeps every
other oscillation unchanged (only the scene's own entry is rewritten), so a scene's
oscillation can locally morph toward another oscillation of the project.

`SceneSwitch` / `SceneRuntime` implement the scene switch as a **sample-domain crossfade**
over `N` samples (`N` is the caller's; `0` reads as a one-sample cut), using
`owb_audio::output::crossfade` per sample. The window weight walks `1/N … 1`, so the first
sample is almost entirely the outgoing side and the last is exactly the incoming sample;
samples after the window are the incoming frame byte-for-byte. Frames of different lengths
cannot be blended (error). A second switch during a window takes the window's incoming side
as its outgoing side (no snap back). `SceneRuntime` tracks a monotonic `generation` (0 for
the starting scene, +1 per switch) and the launch beat; `local_beat(timeline_beat) =
beat − start_beat` gives each scene its own local beat for motion and beat-driven
parameters. No wall clock, no device, no cache.

## 8. Trigger engine (`owb-project`, module `trigger`)

The project's `triggers` table is compiled once into a `TriggerEngine`. The first matching
row in document order wins (a source is claimed by its first row). Every accepted event —
MIDI note/CC, OSC message, audio reading — matches against the table and produces at most
one `Fire { row, action, quantise, source }`. The session queues that action on the same
playhead rail as `next`/`prev`/`goto`/`hold`/`resume`, so a trigger row and a transport
button are one code path.

- `param` actions write through `owb_params`' shared `ParamStore` at `Layer::Trigger`
  (higher layers still win; release hands back to the layer underneath). A momentary sweep
  logs only its press and release.
- `scene` actions resolve the scene name against `Project::scenes` and hand the `Scene` to
  the installed `SceneHook`; the engine records `requested_scene`.
- `ControlEvent` is the deterministic control log: one line per accepted firing and per
  momentary release, in arrival order, with no time stamp, serialisable as JSONL. Fields:
  `row`, `source`, `address`, `value`, `action`, `quantise`, `target`, `released`.
- The engine is total: unknown ids/scenes are inert, nothing panics; allocation happens
  only on the control path.

`Session::on_midi`, `on_osc` and `on_audio` feed the engine, and the session still owns
the clock, quantisation, hold/resume and the playhead offset.

## 9. Show runtime (`owb-project`, module `show`)

`ShowRuntime` wraps a `Session` (engine + trigger table) and the scene runtime.

- `ShowClock::{Internal, Midi, Host}`: internal runs the session's `LocalTransport`;
  MIDI follows the 24-ppqn `MidiClockFollower`; host is driven explicitly via
  `set_host_transport(playing, pos_beats, bpm)` (no wall clock) and advances the internal
  rail to the host position so quantisation uses host beats.
- A `scene` trigger resolves through `SceneState`, compiles the scene once, and launches
  it through `SceneRuntime` at the quantised beat; the scene's local beat starts at 0 at
  the launch (`scene_start_beat`). Scene switches use a sample-domain crossfade of
  `scene_fade_samples` (0 = cut; `with_scene_fade_samples`, `set_scene_fade_samples`
  before the first launch). A bare scene borrows the oscillation of the timeline cue at
  the launch beat. The compiled scene sub-project (`build_scene_engine`) keeps the
  project's whole oscillation table — sibling oscillations stay as they are and only the
  scene's own entry is params-applied — while playing only the scene's own single cue
  (scenes, triggers and other cues are cleared), so a scene's local morph whose target is
  another oscillation of the project resolves; a morph target naming no oscillation in the
  project still fails the compile. Tests (`show.rs`):
  `scene_launch_with_cross_oscillation_morph_target_renders`,
  `scene_engine_keeps_siblings_only_its_own_cue_and_applies_scene_state`,
  `scene_with_unknown_morph_target_still_errors`,
  `scene_without_morph_is_byte_identical_to_single_oscillation_sub_project`.
- `frame_now(now)` returns the current scene's frame at its local beat (blended through a
  running crossfade), or the timeline frame before the first scene launch; `position(now)`
  returns `PositionInfo`; `beat_now(now)` advances the clock and applies due actions.
- `current_scene`, `current_scene_state`, `is_fading`, `scene_generation`,
  `scene_start_beat`, `param_value`, `requested_scene` expose the show state.
- `fire_row(row, quantise)` fires a trigger row by hand on the caller's quantise (the jack bay's
  path) and `scene(name, quantise)` launches a scene directly (the OSC
  `/owb/session/scene/<name>` path) — both land on the same rail a MIDI/OSC event takes.
- Tap modulators belong to the session (`Project::tap_modulators` installed by `Session::new`,
  issue #25); `ShowRuntime` delegates `tap_modulators` / `set_tap_modulators` / `latch_tap`, so
  the host that drives the tap latches the document's rows once per tap frame **before**
  `frame_now` and the latched `Layer::Track` values are what the frame renders
  ([`docs/live.md`](live.md) §tap).
- `control_log()` / `control_log_jsonl()` return the trigger engine's deterministic control
  log; the same event stream and clock steps always give the same beats, frames and log
  bytes (live == replay). No wall clock, no RNG, no I/O.

## 10. `owb show` CLI (headless dry run)

```
owb show <file.owb> --dry [--clock internal|midi] [--bpm <tempo>] [--length <bars>]
         [--wav <file.wav>] [--out <file.png>] [--control <file.jsonl>]
         [--events <file>] [--tap <file.wav>] [--fs <hz>] [--res <px>]
         [--look <scope|oracle>] [--param <id>=<value>]...
```

- `--dry` is required: the command renders to files and never opens an audio device.
- `--clock internal` (default) steps the session transport by one frame period per frame
  at `--bpm` (or the project tempo); `--clock midi` synthesizes a deterministic 24 ppqn
  clock (`Start` at t = 0, a `Clock` every `60 / (bpm · 24)` s), so the follower locks
  after 24 ticks without hardware; frames before lock are silence.
- `--events <file>` replays a text note script: one `<beat> <note> [velocity]` line per
  note-on (`#` comment, velocity defaults to 100; beats non-decreasing, notes `0..=127`,
  velocity `1..=127`). The notes go through `ShowRuntime::on_midi`, so trigger rows fire
  and scene/param actions land on their quantise points.
- `--tap <file.wav>` replays a stereo WAV as the live music input: the frames are pumped through
  the session's tap one video frame per frame (before the frame renders), so the document's
  `tap_modulators` latch and the `audio` trigger rows fire from the WAV's own band flux; the
  control log gains one `source: "tap"` line per delivered tap frame.
- `--param <id>=<value>` (repeatable) overrides a registry value for the run, clamped through
  the spec and logged as a `param` line; `motion.preset=<index>` selects a preset, `motion.loop`
  is refused (exit 2) as in `render` ([`docs/live.md`](live.md) §CLI `--param id=value`).
- `--length <bars>` bounds the render in bars of `meter[0]` beats (default: enough bars to
  cover one pass of the timeline); the frame grid is `n = samples_per_frame()` at `--fs`
  Hz (default 96000).
- Outputs default beside the input as `<stem>.show.wav`, `<stem>.show.png`,
  `<stem>.show.jsonl`; `--wav` is 24-bit stereo (left = X, right = Y), `--out` is one PNG
  of the last frame (`--look scope` RGB default, `--look oracle` grayscale, `--res`
  default 1024, max 4096), `--control` is the JSONL control log (one `ControlEvent` per
  line; empty when no trigger fired).
- Exit codes: `0` success (one summary line on stdout), `2` bad command line (missing
  file, missing `--dry`, unknown flag, dangling option, bad option value, output
  overwriting the input, `--length` past the frame/memory ceiling), `1` runtime failure
  (unreadable/invalid project, malformed event script, render/write failure). Nothing
  panics on user input.

## 11. OSC `/owb/session/…` paths

`owb_control::osc::to_session` parses the live-session verbs:

| address | effect |
|---|---|
| `/owb/session/next` | `Session::next(quantise)` — the `next` action |
| `/owb/session/prev` | `Session::prev(quantise)` |
| `/owb/session/hold` | `Session::hold(quantise)` |
| `/owb/session/resume` | `Session::resume(quantise)` |
| `/owb/session/scene/<name>` | `Session::scene(name, quantise)` — the `scene` trigger action; unknown scene returns `SessionRouteError::UnknownScene { name }`, missing name `SessionRouteError::MissingSceneName` |
| `/owb/param/<group>/<name>` | `Session::set_automation_param(id, value)` — the registry route (`to_param`; slashes in the path are dots in the id, `/owb/param/xform/rz` → `xform.rz`), value clamped through the spec and applied on the next `frame_now`; the query form and malformed routes (`ParamError`) are ignored (`false`) |

`Session::on_osc` dispatches these (and the existing `/owb/session/goto`, `/transport`,
`/tempo` addresses) onto the same session methods and trigger engine as MIDI, so the MIDI
and OSC surfaces cannot drift apart; the `bool` form returns `false` for a rejected
message and `try_on_osc` returns the structured error. A project trigger row may itself
bind an OSC address (`{"on":{"osc":"/owb/session/next"}}`), in which case the row wins and
the verb (or the `/owb/param` write) is not dispatched twice. The `/owb/param/<group>/<name>`
write lands in the parameter store's `Layer::Automation` row (the CC / OSC lane), so the
next `frame_now` folds it into the engine; it is live control, never written to the
document. The legacy `/owb/scene/<name>`, `/owb/cue/<name>`, `/owb/transport` and
`/owb/param/<group>/<name>` mappings of `to_event` / `to_param` remain unchanged.
