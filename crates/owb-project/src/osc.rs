//! `.osc` — one oscillation: graph + beat-driven motion + tube look + scope profile.
//!
//! ```json
//! {
//! "format": "owb.osc/1",
//! "name": "intro",
//! "profile": "ideal-dc",
//! "graph": { "nodes": [], "edges": [] },
//! "motion": { "preset": "sway", "period_beats": 2.0, "amp": 0.10, "phase": 0.0 },
//! "look":  { "exposure": 3.6, "bloom": 0.35, "halo": 0.06,
//! "slow_frac": 0.04, "slow_tau_ms": 50.0 },
//! "camera": { "mode": "ortho", "yaw": 12.5 },
//! "cc_bindings": [ { "cc": 74, "param_id": "xform.tx" } ],
//! "tap_modulators": [ { "target": "warp.amount", "feature": "low", "amount": 1.0, "offset": 0.0 } ],
//! "notes": "optional text"
//! }
//! ```
//!
//! `graph` is the existing owb-graph document (the editor's Project tab). The scan node
//! owns `n` and its order/budget/blanking. Everything needed to recreate the animation is
//! inside the file: no external references.
//!
//! # Defaults
//!
//! The optional fields take the values of the documented example above:
//!
//! | field | default |
//! |---|---|
//! | `profile` | `"ideal-dc"` |
//! | `motion.preset` | `"off"` (a legacy `{"mode": ...}` block maps to its preset) |
//! | `motion.period_beats` | `2.0` |
//! | `motion.amp` | `0.10` |
//! | `motion.phase` | `0.0` (cycles, not radians — see [`OscMotion`]) |
//! | `motion.tracks` | absent — the `custom` preset's own [`crate::motion::MotionTrack`] list |
//! | `look.*` | the matching [`CrtLook::default`] fields |
//! | `camera` | absent (the engine appends no camera node) |
//! | `mix` | absent (the mixer is off: source `none`, law `smooth`, gains `0 dB`, xfade `0`, unmuted) |
//! | `cc_bindings` | absent (empty — no MIDI CC bindings) |
//! | `tap_modulators` | absent (empty — no audio-tap modulators; see [`crate::tap_mod`]) |
//! | `notes` | absent |
//!
//! # Mixer
//!
//! The optional `mix` block ([`OscMix`], `docs/rack-mixer.md` §6) is the oscillation's output
//! stage: channel A is the generator, channel B is a stereo WAV bed (`source = file`) or a
//! live audio input (`source = stream`, Rack-only). `gain_a` / `gain_b` are in dB
//! (`-60` = off … `+12`), `xfade` is the crossfade position `0..=1` and `law` picks the
//! crossfade curve (`linear`, `equal_power`, `smooth`). `mute` silences the output
//! everywhere. An absent `mix` key writes no `mix` key back: existing documents round-trip
//! byte-identical.
//!
//! # CC bindings
//!
//! The optional `cc_bindings` array ([`CcBinding`]) maps MIDI control-change numbers to
//! signal-class registry parameters for live control ([`crate::cc`]). Each entry is
//! `{ "cc": 0..=127, "param_id": "<registry id>" }`, the same schema as the instrument's
//! CC-learn entry. CC 20–23 are reserved for the mixer and refused, screen-class/verb ids
//! refuse and one CC maps to one parameter. An absent or empty list writes no
//! `cc_bindings` key, so existing documents round-trip byte-identical.
//!
//! # Motion
//!
//! The editor animates a transform node from the **frame index**; an oscillation animates
//! the same node from the **beat**. The modulation is the editor's (sway / spin / pulse,
//! see [`OscMotion::transform_params`]), with `phase = local_beat / period_beats + phase`
//! instead of `frame / loop_frames`, so a project's animation is beat-synchronised and
//! survives a seek.

use std::collections::BTreeMap;

use owb_dsp::mix::FaderLaw;
use owb_geom::morph::MorphMode;
use owb_graph::Graph;
use owb_sim::{CrtLook, ScopeProfile};
use serde::{Deserialize, Serialize};

use crate::cc::CcBinding;
use crate::motion::MotionSpec;
use crate::project::Ease;
use crate::tap_mod::{validate_tap_modulators, TapModulator};

/// Format tag written into every `.osc` file.
pub const OSC_FORMAT: &str = "owb.osc/1";

/// Which modulation [`OscMotion`] applies to a graph's transform node.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MotionMode {
    /// Rock the trace: rotation + a little vertical drift + a breathing Y scale.
    Sway,
    /// One full rotation per period.
    Spin,
    /// Breathe: both scales pulse together.
    Pulse,
    /// Leave the transform alone (the default).
    #[default]
    Off,
}

impl MotionMode {
    pub fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }
}

/// Beat-driven transform modulation (replaces the editor's frame-index animation).
///
/// `phase` is measured in **cycles** (periods), not radians: at local beat `b` the
/// modulation phase is `b / period_beats + phase`. One period therefore repeats exactly,
/// and a negative local beat (an outgoing cue running "before" the loop point) wraps by
/// the period instead of jumping.
///
/// `amp` is the modulation amplitude, normalised so `amp = 0.10` reproduces the editor's
/// hard-coded sway/pulse amounts: rotation `±(90° · amp)`, vertical drift
/// `±(0.18 · amp)`, breathing `±(0.4 · amp)` of the Y scale. Spin ignores `amp` — its
/// amount is always one full turn per period.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OscMotion {
    #[serde(default)]
    pub mode: MotionMode,
    #[serde(default = "default_period_beats")]
    pub period_beats: f64,
    #[serde(default = "default_amp")]
    pub amp: f64,
    #[serde(default)]
    pub phase: f64,
}

fn default_period_beats() -> f64 {
    2.0
}

fn default_amp() -> f64 {
    0.10
}

impl Default for OscMotion {
    fn default() -> Self {
        Self {
            mode: MotionMode::Off,
            period_beats: default_period_beats(),
            amp: default_amp(),
            phase: 0.0,
        }
    }
}

impl OscMotion {
    /// A motion that leaves the transform alone.
    pub fn off() -> Self {
        Self::default()
    }

    /// Check the motion's numbers; `who` prefixes every message (`oscillation "intro"`,
    /// `scene "intro"`). A `.osc` and a `.owb` scene therefore reject the same values with
    /// the same words.
    pub fn validate(&self, who: &str) -> Result<(), String> {
        if !self.period_beats.is_finite() {
            return Err(format!(
                "{who}: motion.period_beats must be finite, got {}",
                self.period_beats
            ));
        }
        if !self.mode.is_off() && self.period_beats <= 0.0 {
            return Err(format!(
                "{who}: motion.period_beats must be > 0 for mode {:?}, got {}",
                self.mode, self.period_beats
            ));
        }
        if !self.amp.is_finite() {
            return Err(format!(
                "{who}: motion.amp must be finite, got {}",
                self.amp
            ));
        }
        if !self.phase.is_finite() {
            return Err(format!(
                "{who}: motion.phase must be finite, got {}",
                self.phase
            ));
        }
        Ok(())
    }

    /// The modulation phase in **cycles**, wrapped into `[0, 1)`.
    ///
    /// A degenerate `period_beats` (non-finite or `<= 0`) falls back to one beat per
    /// period so the arithmetic stays total; [`Oscillation::validate`] rejects such a
    /// motion before a project is ever played.
    fn cycles(&self, local_beat: f64) -> f64 {
        let period = if self.period_beats.is_finite() && self.period_beats > 0.0 {
            self.period_beats
        } else {
            1.0
        };
        let beat = if local_beat.is_finite() {
            local_beat
        } else {
            0.0
        };
        (beat / period + self.phase).rem_euclid(1.0)
    }

    /// The transform parameters `[tx, ty, rot_deg, sx, sy]` after this motion at
    /// `local_beat`.
    ///
    /// `base` is the graph's resolved transform parameter list; a short list is padded with
    /// the module defaults (`0, 0, 0, 1, 1`). `Off` returns `base` unchanged, so switching
    /// animation off restores the graph exactly — the same rule the editor follows.
    pub fn transform_params(&self, base: &[f64], local_beat: f64) -> Vec<f64> {
        let mut p = base.to_vec();
        while p.len() < 5 {
            p.push(match p.len() {
                0..=2 => 0.0,
                _ => 1.0,
            });
        }
        if self.mode.is_off() {
            return p;
        }
        let theta = self.cycles(local_beat) * std::f64::consts::TAU;
        match self.mode {
            MotionMode::Off => {}
            MotionMode::Sway => {
                p[2] += 90.0 * self.amp * theta.sin();
                p[1] += 0.18 * self.amp * (2.0 * theta).sin();
                p[4] *= 1.0 + 0.4 * self.amp * (theta + 0.7).sin();
            }
            MotionMode::Spin => {
                // `cycles` is already wrapped, so the rotation repeats every period.
                p[2] += 360.0 * self.cycles(local_beat);
            }
            MotionMode::Pulse => {
                // The editor's `0.86 + 0.14·(0.5 + 0.5·cos θ)` = `1 − 0.14·(0.5 − 0.5·cos θ)`.
                let s = 1.0 - 1.4 * self.amp * (0.5 - 0.5 * theta.cos());
                p[3] *= s;
                p[4] *= s;
            }
        }
        p
    }
}

/// The tube of an oscillation: the subset of [`CrtLook`] a `.osc` document carries.
///
/// Absent fields take the matching [`CrtLook::default`] value (exposure 3.6, bloom 0.35,
/// halo 0.06, slow fraction 0.04, slow tail 50 ms).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OscLook {
    #[serde(default = "default_exposure")]
    pub exposure: f64,
    #[serde(default = "default_bloom")]
    pub bloom: f64,
    #[serde(default = "default_halo")]
    pub halo: f64,
    #[serde(default = "default_slow_frac")]
    pub slow_frac: f64,
    #[serde(default = "default_slow_tau_ms")]
    pub slow_tau_ms: f64,
}

fn default_exposure() -> f64 {
    CrtLook::default().exposure
}

fn default_bloom() -> f64 {
    CrtLook::default().bloom
}

fn default_halo() -> f64 {
    CrtLook::default().halo
}

fn default_slow_frac() -> f64 {
    CrtLook::default().slow_frac
}

fn default_slow_tau_ms() -> f64 {
    CrtLook::default().slow_tau_ms
}

impl Default for OscLook {
    fn default() -> Self {
        Self {
            exposure: default_exposure(),
            bloom: default_bloom(),
            halo: default_halo(),
            slow_frac: default_slow_frac(),
            slow_tau_ms: default_slow_tau_ms(),
        }
    }
}

impl OscLook {
    /// The complete tube look: this document's fields over [`CrtLook::default`].
    pub fn to_crt_look(&self) -> CrtLook {
        CrtLook {
            exposure: self.exposure,
            bloom: self.bloom,
            halo: self.halo,
            slow_frac: self.slow_frac,
            slow_tau_ms: self.slow_tau_ms,
            ..CrtLook::default()
        }
    }

    /// The look fields of an editor [`CrtLook`] (the inverse of [`OscLook::to_crt_look`]).
    pub fn from_crt_look(look: &CrtLook) -> Self {
        Self {
            exposure: look.exposure,
            bloom: look.bloom,
            halo: look.halo,
            slow_frac: look.slow_frac,
            slow_tau_ms: look.slow_tau_ms,
        }
    }

    /// Check the tube's numbers; `who` prefixes every message (`oscillation "intro"`,
    /// `scene "intro"`).
    pub fn validate(&self, who: &str) -> Result<(), String> {
        for (field, value) in [
            ("exposure", self.exposure),
            ("bloom", self.bloom),
            ("halo", self.halo),
            ("slow_frac", self.slow_frac),
            ("slow_tau_ms", self.slow_tau_ms),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(format!(
                    "{who}: look.{field} must be finite and >= 0, got {value}"
                ));
            }
        }
        Ok(())
    }
}

/// Projection mode of an [`OscCamera`], matching the `project` node's `mode` param
/// (0 = ortho, 1 = persp) and the registry's `cam.mode` stepped values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OscCameraMode {
    /// Orthographic projection (the default; the identity view).
    #[default]
    Ortho,
    /// Perspective projection, with the vertical field of view in [`OscCamera::fov`].
    Persp,
}

impl OscCameraMode {
    /// The numeric value the `project` node's `mode` param takes (0 ortho, 1 persp).
    pub fn param_value(self) -> f64 {
        match self {
            Self::Ortho => 0.0,
            Self::Persp => 1.0,
        }
    }
}

/// An oscillation's default camera (`docs/live-design.md` §4.2), mirroring the registry's
/// `cam.*` row and the `project` node's parameters.
///
/// Every field has the same name, range and default as the matching `project` module
/// parameter, so a parity test can assert [`OscCamera`] against
/// `owb_graph::Registry::builtin().describe("project")`:
///
/// | field | range | default | registry id |
/// |---|---|---|---|
/// | `mode` | `ortho` \| `persp` | `ortho` | `cam.mode` |
/// | `ortho_h` | 0.01…8 | 1.0 | `cam.ortho_h` |
/// | `fov` | 5…150 | 50.0 | `cam.fov` |
/// | `yaw` | −360…360 | 0 | `cam.yaw` |
/// | `pitch` | −89…89 | 0 | `cam.pitch` |
/// | `dist` | 0.01…100 | 5.0 | `cam.dist` |
/// | `target_x`, `target_y`, `target_z` | −100…100 | 0 | — (node-only) |
///
/// [`OscCamera::is_identity`] describes the same view as `owb_geom::project::Camera`'s
/// `ortho_default()` (`ortho`, `ortho_h = 1`, `yaw = pitch = 0`, `dist = 5`, target 0), so
/// an oscillation carrying an identity camera renders byte-identically to one carrying no
/// camera at all.
///
/// # Precedence in the engine
///
/// The engine applies this camera only when the oscillation's graph has **no `project`
/// node** of its own and the camera is not the identity. A graph that already contains a
/// `project` node keeps its own camera and ignores this one; an absent or identity camera
/// appends nothing.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OscCamera {
    /// Projection mode (registry `cam.mode`), default orthographic.
    #[serde(default)]
    pub mode: OscCameraMode,
    /// Orthographic view half-height (`cam.ortho_h`); 1 is the identity view.
    #[serde(default = "default_ortho_h")]
    pub ortho_h: f64,
    /// Vertical field of view in degrees (`cam.fov`), used in perspective mode only.
    #[serde(default = "default_fov")]
    pub fov: f64,
    /// Orbit yaw in degrees (`cam.yaw`).
    #[serde(default)]
    pub yaw: f64,
    /// Orbit pitch in degrees (`cam.pitch`).
    #[serde(default)]
    pub pitch: f64,
    /// Orbit radius (`cam.dist`); 5 with zero yaw/pitch is the identity eye `[0, 0, 5]`.
    #[serde(default = "default_dist")]
    pub dist: f64,
    /// Orbit centre x, in fit-space units (project node `target_x`).
    #[serde(default)]
    pub target_x: f64,
    /// Orbit centre y.
    #[serde(default)]
    pub target_y: f64,
    /// Orbit centre z.
    #[serde(default)]
    pub target_z: f64,
}

fn default_ortho_h() -> f64 {
    1.0
}

fn default_fov() -> f64 {
    50.0
}

fn default_dist() -> f64 {
    5.0
}

impl Default for OscCamera {
    fn default() -> Self {
        Self {
            mode: OscCameraMode::Ortho,
            ortho_h: default_ortho_h(),
            fov: default_fov(),
            yaw: 0.0,
            pitch: 0.0,
            dist: default_dist(),
            target_x: 0.0,
            target_y: 0.0,
            target_z: 0.0,
        }
    }
}

impl OscCamera {
    /// The inclusive range of `ortho_h`, matching the `project` module's `ParamSpec`.
    pub const ORTHO_H_RANGE: (f64, f64) = (0.01, 8.0);
    /// The inclusive range of `fov`.
    pub const FOV_RANGE: (f64, f64) = (5.0, 150.0);
    /// The inclusive range of `yaw`.
    pub const YAW_RANGE: (f64, f64) = (-360.0, 360.0);
    /// The inclusive range of `pitch`.
    pub const PITCH_RANGE: (f64, f64) = (-89.0, 89.0);
    /// The inclusive range of `dist`.
    pub const DIST_RANGE: (f64, f64) = (0.01, 100.0);
    /// The inclusive range of each `target_*` component.
    pub const TARGET_RANGE: (f64, f64) = (-100.0, 100.0);

    /// Whether this camera describes the identity view: `ortho`, `ortho_h = 1`,
    /// `yaw = pitch = 0`, `dist = 5`, target at the origin.
    ///
    /// This is the same view as `owb_geom::project::Camera`'s `ortho_default()`: a flat
    /// drawing comes through bit-identical. `fov` is a perspective-only knob and is not
    /// read in orthographic mode, so changing it does not leave the identity view.
    pub fn is_identity(&self) -> bool {
        self.mode == OscCameraMode::Ortho
            && self.ortho_h == 1.0
            && self.yaw == 0.0
            && self.pitch == 0.0
            && self.dist == 5.0
            && self.target_x == 0.0
            && self.target_y == 0.0
            && self.target_z == 0.0
    }

    /// The 16 `project` node parameters (same slot order as `PROJECT_PARAMS`): the six
    /// `cam.*` values in slots 0–5, the target in 6–8, `use_raw = 0` in slot 9, and the
    /// raw-vector defaults in 10–15 (ignored while `use_raw = 0`).
    pub fn project_params(&self) -> Vec<f64> {
        vec![
            self.mode.param_value(),
            self.ortho_h,
            self.fov,
            self.yaw,
            self.pitch,
            self.dist,
            self.target_x,
            self.target_y,
            self.target_z,
            0.0,
            0.0,
            0.0,
            5.0,
            0.0,
            1.0,
            0.0,
        ]
    }

    /// Check every range against the `project` module's `ParamSpec`s; `who` prefixes each
    /// message (`oscillation "intro"`, `scene "intro"`).
    pub fn validate(&self, who: &str) -> Result<(), String> {
        for (field, value, (min, max)) in [
            ("ortho_h", self.ortho_h, Self::ORTHO_H_RANGE),
            ("fov", self.fov, Self::FOV_RANGE),
            ("yaw", self.yaw, Self::YAW_RANGE),
            ("pitch", self.pitch, Self::PITCH_RANGE),
            ("dist", self.dist, Self::DIST_RANGE),
            ("target_x", self.target_x, Self::TARGET_RANGE),
            ("target_y", self.target_y, Self::TARGET_RANGE),
            ("target_z", self.target_z, Self::TARGET_RANGE),
        ] {
            if !value.is_finite() || value < min || value > max {
                return Err(format!(
                    "{who}: camera.{field} must be finite and within {min}..={max}, got {value}"
                ));
            }
        }
        Ok(())
    }
}

fn default_profile() -> String {
    "ideal-dc".to_string()
}

/// Which correspondence solver an oscillation-local morph uses (`owb_geom::morph::MorphMode`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OscMorphMode {
    /// Same stroke topology: stroke `i` of A to stroke `i` of B.
    Pair,
    /// Minimum-cost stroke assignment (the default, issue #42).
    #[default]
    Auto,
    /// Concatenate each side into one stroke first.
    Single,
}

impl OscMorphMode {
    /// The geometry solver mode this document selector names.
    pub fn morph_mode(self) -> MorphMode {
        match self {
            Self::Pair => MorphMode::Pair,
            Self::Auto => MorphMode::Auto,
            Self::Single => MorphMode::Single,
        }
    }
}

/// What shape B of an oscillation-local morph is (`docs/live-design.md` §4.3).
///
/// Both forms are additive and self-describing through the `"kind"` tag:
///
/// ```json
/// "target": { "kind": "variant", "fit": {...}, "xform": {...}, "warp": {...}, "cam": {...} }
/// "target": { "kind": "oscillation", "name": "groove" }
/// ```
///
/// A `variant` re-runs the oscillation's own graph with the grouped registry-id
/// overrides (each group maps `fit.*`, `xform.*`, `warp.*` or `cam.*` ids to numbers; all
/// four groups may be absent or empty, which makes B equal A — a no-op morph). The `cam`
/// group is a second camera, not a graph write: the engine interpolates the project node's
/// camera toward it by `morph.t`. An `oscillation` names another embedded oscillation of
/// the project whose pre-scan geometry is B; the name must exist and must not be the
/// oscillation itself (checked by `Project::validate`, because a standalone `.osc` has no
/// sibling table to resolve against).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum OscMorphTarget {
    /// Shape B is the same source through a second fit/xform/warp/cam parameter set.
    Variant {
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        fit: BTreeMap<String, f64>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        xform: BTreeMap<String, f64>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        warp: BTreeMap<String, f64>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        cam: BTreeMap<String, f64>,
    },
    /// Shape B is another oscillation's pre-scan geometry.
    Oscillation { name: String },
}

impl Default for OscMorphTarget {
    fn default() -> Self {
        Self::Variant {
            fit: BTreeMap::new(),
            xform: BTreeMap::new(),
            warp: BTreeMap::new(),
            cam: BTreeMap::new(),
        }
    }
}

/// The `morph.sweep` track: drives `morph.t` over the oscillation's own span.
///
/// When present, the static `morph.t` is ignored and
/// `t_eff = lerp(from, to, ease(clamp(local_beat / span_beats, 0, 1)))`.
/// `span_beats` is the length of the cue playing the oscillation (when several cues play
/// it, the playing cue's length wins; see `ProjectEngine`). `from` and `to` are finite
/// values in `0..=1`; absent fields default to `from = 0`, `to = 1`, `ease = linear`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OscMorphSweep {
    #[serde(default)]
    pub from: f64,
    #[serde(default = "default_sweep_to")]
    pub to: f64,
    #[serde(default)]
    pub ease: Ease,
}

fn default_sweep_to() -> f64 {
    1.0
}

impl Default for OscMorphSweep {
    fn default() -> Self {
        Self {
            from: 0.0,
            to: 1.0,
            ease: Ease::Linear,
        }
    }
}

impl OscMorphSweep {
    /// Check `from` and `to`; `who` prefixes each message (`oscillation "intro"`).
    pub fn validate(&self, who: &str) -> Result<(), String> {
        for (field, value) in [("from", self.from), ("to", self.to)] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(format!(
                    "{who}: morph.sweep.{field} must be finite and within 0..=1, got {value}"
                ));
            }
        }
        Ok(())
    }

    /// The swept `t` at `local_beat` over a span of `span_beats` beats:
    /// `lerp(from, to, ease(clamp(local_beat / span_beats, 0, 1)))`.
    ///
    /// A degenerate span (non-finite or `<= 0`) treats the fraction as `0`, so the
    /// arithmetic stays total; `Project::validate` rejects such cue lengths first.
    pub fn t_at(&self, local_beat: f64, span_beats: f64) -> f64 {
        let fraction = if local_beat.is_finite() && span_beats.is_finite() && span_beats > 0.0 {
            (local_beat / span_beats).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let eased = self.ease.apply(fraction);
        let t = self.from + (self.to - self.from) * eased;
        if t.is_finite() {
            t.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// An oscillation's local morph (`docs/live-design.md` §4.3): morph between its own
/// pre-camera geometry A and `target`'s B, in place, driven by `t`, a `sweep`, or a
/// runtime override.
///
/// The composition order is `fit -> transform -> warp -> morph (local) -> camera -> scan`.
/// `t` is finite and clamped to `0..=1` at use. Precedence at `local_beat` is
/// [`t_override`](OscMorph::t_override) (runtime only, clamped) **>** `sweep` (evaluated at
/// `local_beat / span`) **>** static `t`. The sweep *is* the built-in track for `morph.t`;
/// an explicit `morph.t` write (CLI `--param`, and later the Rack/track layer) is the top
/// precedence override.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OscMorph {
    /// Shape B.
    #[serde(default)]
    pub target: OscMorphTarget,
    /// The correspondence solver mode, default [`OscMorphMode::Auto`].
    #[serde(default)]
    pub mode: OscMorphMode,
    /// Static morph amount, default `0`.
    #[serde(default)]
    pub t: f64,
    /// Optional sweep driving `t` over the oscillation's span; overrides `t` when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sweep: Option<OscMorphSweep>,
    /// Runtime-only override of the effective morph amount, clamped to `0..=1`.
    ///
    /// Not a document field: `#[serde(skip)]` never writes it and deserialisation leaves
    /// it `None`, so a `.osc` round-trips with no `t_override` key. Set by
    /// [`OscMorph::set_t_override`] (CLI `--param morph.t`, and later the Rack/track
    /// layer); it has the highest precedence in [`OscMorph::t_at`].
    #[serde(skip)]
    pub t_override: Option<f64>,
}

impl Default for OscMorph {
    fn default() -> Self {
        Self {
            target: OscMorphTarget::default(),
            mode: OscMorphMode::Auto,
            t: 0.0,
            sweep: None,
            t_override: None,
        }
    }
}

/// Clamp a raw `morph.t` to its registry spec: finite values in `0..=1`, non-finite -> 0.
///
/// Matches the `morph.t` row of `owb_params::table` (min 0, max 1, default 0) through
/// the registry's own resolver, so the runtime override and the CLI `--param morph.t`
/// path clamp exactly like a graph write.
pub fn clamp_morph_t(value: f64) -> f64 {
    let registry = owb_params::table::registry();
    match registry.get("morph.t") {
        Some(spec) => owb_params::resolve(spec, value),
        None => 0.0,
    }
}

/// Check one variant group: only `group.*` registry ids mapped to finite numbers.
fn validate_variant_group(
    who: &str,
    group: &str,
    values: &BTreeMap<String, f64>,
) -> Result<(), String> {
    let registry = owb_params::table::registry();
    let prefix = format!("{group}.");
    for (id, value) in values {
        if !id.starts_with(&prefix) {
            return Err(format!(
                "{who}: morph target {group:?} group has foreign id {id:?} \
                 (expected a {group}.* id)"
            ));
        }
        if registry.get(id).is_none() {
            return Err(format!(
                "{who}: morph target {group:?} group has unknown registry id {id:?}"
            ));
        }
        if !value.is_finite() {
            return Err(format!(
                "{who}: morph target {group:?} id {id:?} must be finite, got {value}"
            ));
        }
    }
    Ok(())
}

impl OscMorph {
    /// Check everything one document can check without a project table; `who` prefixes
    /// each message (`oscillation "intro"`).
    ///
    /// Variant groups must hold only their own `fit.*`/`xform.*`/`warp.*`/`cam.*` ids,
    /// each known to the parameter registry and finite. `t` must be finite, `sweep.from`
    /// and `sweep.to` finite in `0..=1`, and an `oscillation` target must name something
    /// (whether the name exists, and is not self, is checked by `Project::validate`).
    pub fn validate(&self, who: &str) -> Result<(), String> {
        if !self.t.is_finite() {
            return Err(format!("{who}: morph.t must be finite, got {}", self.t));
        }
        if let Some(sweep) = &self.sweep {
            sweep.validate(who)?;
        }
        match &self.target {
            OscMorphTarget::Variant {
                fit,
                xform,
                warp,
                cam,
            } => {
                validate_variant_group(who, "fit", fit)?;
                validate_variant_group(who, "xform", xform)?;
                validate_variant_group(who, "warp", warp)?;
                validate_variant_group(who, "cam", cam)?;
            }
            OscMorphTarget::Oscillation { name } => {
                if name.trim().is_empty() {
                    return Err(format!("{who}: morph.target.name must not be empty"));
                }
            }
        }
        Ok(())
    }

    /// Set the runtime-only override of the effective morph amount, clamped to `0..=1`.
    ///
    /// The value is clamped through the `morph.t` registry spec (non-finite -> 0). It is
    /// never serialised and takes precedence over both `sweep` and static `t` in
    /// [`OscMorph::t_at`].
    pub fn set_t_override(&mut self, value: f64) {
        self.t_override = Some(clamp_morph_t(value));
    }

    /// The runtime-only morph override, if one has been set.
    pub fn t_override(&self) -> Option<f64> {
        self.t_override
    }

    /// The effective morph amount at `local_beat`.
    ///
    /// Precedence: the runtime [`t_override`](OscMorph::t_override) (clamped to `0..=1`)
    /// when set; otherwise the `sweep` over the oscillation's own span when a sweep is
    /// present (`t_eff = lerp(from, to, ease(fraction))` with
    /// `fraction = clamp(local_beat / span_beats, 0, 1)`); otherwise the static `t`
    /// clamped to `0..=1`. The sweep is the built-in track for `morph.t`; an explicit
    /// `morph.t` write is the top precedence override.
    pub fn t_at(&self, local_beat: f64, span_beats: f64) -> f64 {
        if let Some(value) = self.t_override {
            return clamp_morph_t(value);
        }
        match &self.sweep {
            Some(sweep) => sweep.t_at(local_beat, span_beats),
            None => {
                if self.t.is_finite() {
                    self.t.clamp(0.0, 1.0)
                } else {
                    0.0
                }
            }
        }
    }
}

/// Where channel B of an oscillation's mixer comes from (`docs/rack-mixer.md` §6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MixSource {
    /// No channel B: the mixer is a straight wire from the generator (the default).
    #[default]
    None,
    /// A stereo WAV bed; `path` is relative to the document when inside it, else absolute.
    File,
    /// A live audio input stream: Rack-only, so offline consumers render channel A only.
    Stream,
}

impl MixSource {
    /// The name the document JSON uses (`none`, `file`, `stream`).
    pub const fn name(self) -> &'static str {
        match self {
            MixSource::None => "none",
            MixSource::File => "file",
            MixSource::Stream => "stream",
        }
    }
}

/// The crossfade law of an oscillation's mixer (`docs/rack-mixer.md` §1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MixLaw {
    /// `a = 1 − x`, `b = x` — constant gain.
    Linear,
    /// `a = cos(x·π/2)`, `b = sin(x·π/2)` — constant power.
    EqualPower,
    /// `s = x²(3 − 2x)`, `a = 1 − s`, `b = s` — smoothstep (the default).
    #[default]
    Smooth,
}

impl MixLaw {
    /// The crossfade law the shared mixer arithmetic uses ([`owb_dsp::mix::FaderLaw`]).
    pub fn fader_law(self) -> FaderLaw {
        match self {
            MixLaw::Linear => FaderLaw::Linear,
            MixLaw::EqualPower => FaderLaw::EqualPower,
            MixLaw::Smooth => FaderLaw::Smooth,
        }
    }
}

/// An oscillation's mixer block: channel B source, the gains in dB, the crossfade law and
/// the monitor mute (`docs/rack-mixer.md` §6).
///
/// The fields serialise flat in the `mix` object of a `.osc` / `.owb` oscillation; `path`
/// and `device` are omitted when unset. The defaults are the mixer off: source `none`, law
/// `smooth`, gains `0 dB`, xfade `0`, `mute = false`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OscMix {
    /// Channel B source; absent = `none`.
    #[serde(default)]
    pub source: MixSource,
    /// `source = file`: the stereo WAV bed path (document-relative inside the document).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `source = stream`: host-local cpal device id; absent = the default input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// The crossfade law; absent = `smooth`.
    #[serde(default)]
    pub law: MixLaw,
    /// Channel A gain in dB: −60 (off) … +12, `0` = unity.
    #[serde(default)]
    pub gain_a: f64,
    /// Channel B gain in dB: −60 (off) … +12, `0` = unity.
    #[serde(default)]
    pub gain_b: f64,
    /// Crossfade position `0..=1`: `0` = A only, `1` = B only.
    #[serde(default)]
    pub xfade: f64,
    /// Monitor mute; `true` makes the mixer output silence everywhere.
    #[serde(default)]
    pub mute: bool,
}

impl Default for OscMix {
    fn default() -> Self {
        Self {
            source: MixSource::None,
            path: None,
            device: None,
            law: MixLaw::Smooth,
            gain_a: 0.0,
            gain_b: 0.0,
            xfade: 0.0,
            mute: false,
        }
    }
}

impl OscMix {
    /// Check the mixer's numbers and source (`docs/rack-mixer.md` §6); `who` prefixes every
    /// message (`oscillation "intro"`).
    pub fn validate(&self, who: &str) -> Result<(), String> {
        for (field, value) in [("gain_a", self.gain_a), ("gain_b", self.gain_b)] {
            if !value.is_finite() || !(-60.0..=12.0).contains(&value) {
                return Err(format!(
                    "{who}: mix.{field} must be finite and within -60..=12 dB, got {value}"
                ));
            }
        }
        if !self.xfade.is_finite() || !(0.0..=1.0).contains(&self.xfade) {
            return Err(format!(
                "{who}: mix.xfade must be finite and within 0..=1, got {}",
                self.xfade
            ));
        }
        if self.source == MixSource::File
            && self
                .path
                .as_deref()
                .map_or(true, |path| path.trim().is_empty())
        {
            return Err(format!(
                "{who}: mix.source \"file\" needs a non-empty mix.path"
            ));
        }
        Ok(())
    }

    /// Whether this block changes the output at all: a set source, a gain other than unity,
    /// a fader away from `A only`, a non-default law or a mute.
    ///
    /// A default block is the identity; consumers may skip the mix arithmetic for it.
    pub fn is_identity(&self) -> bool {
        self.source == MixSource::None && self.gain_a == 0.0 && self.xfade == 0.0 && !self.mute
    }
}

/// One self-contained animation: graph, motion, tube, camera and scope profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Oscillation {
    /// Unique inside a project; cues reference it by this name.
    pub name: String,
    /// A [`ScopeProfile`] preset name (`ideal-dc`, `ac-soundcard-15.9hz`, …).
    #[serde(default = "default_profile")]
    pub profile: String,
    /// The graph document (source → … → scan).
    pub graph: Graph,
    /// Beat-driven motion (`docs/live-design.md` §4.2.1): the preset selector, its
    /// numbers and — for `preset = custom` — the oscillation's own modulation tracks.
    ///
    /// A legacy document's `{"mode": ...}` block is read as the matching preset
    /// ([`crate::motion::MotionSpec`]); a `custom` block carries `tracks` inline, so a
    /// track edited in the Rack sheet survives a save and re-opens as the same curve.
    #[serde(default)]
    pub motion: MotionSpec,
    #[serde(default)]
    pub look: OscLook,
    /// The oscillation's mixer (`docs/rack-mixer.md` §6). Absent leaves the output stage
    /// untouched: no channel B, 0 dB gains, xfade 0, law smooth, unmuted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mix: Option<OscMix>,
    /// Live MIDI CC bindings ([`CcBinding`], `docs/project.md` §1). Absent = no bindings:
    /// the key is not written, so existing documents round-trip byte-identical.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cc_bindings: Vec<CcBinding>,
    /// Audio-tap modulators (`docs/live.md` §tap, [`crate::tap_mod`]): registry parameters
    /// driven by the live music tap, one `{ target, feature, amount, offset }` row each.
    /// This is the Rack's (`.osc`) modulator list — the Rack play thread latches it from
    /// its channel-B music input (pre-mix). An absent or empty list writes no key, so
    /// existing `.osc` documents round-trip byte-identical.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tap_modulators: Vec<TapModulator>,
    /// The oscillation-level default camera ([`OscCamera`]).
    ///
    /// Absent (or the identity camera) leaves the graph untouched. A graph that already has
    /// its own `project` node keeps that camera — this default is applied only when the
    /// graph has no `project` node, by appending one before the scan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<OscCamera>,
    /// Oscillation-local morph (`docs/live-design.md` §4.3). Absent leaves the frame
    /// untouched; present morphs the oscillation's own pre-camera geometry toward its
    /// target before the camera and scan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub morph: Option<OscMorph>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

impl Oscillation {
    /// A defaulted oscillation around `graph` (`ideal-dc`, motion off, default tube).
    pub fn new(name: impl Into<String>, graph: Graph) -> Self {
        Self {
            name: name.into(),
            profile: default_profile(),
            graph,
            motion: MotionSpec::default(),
            look: OscLook::default(),
            mix: None,
            cc_bindings: Vec::new(),
            tap_modulators: Vec::new(),
            camera: None,
            morph: None,
            notes: None,
        }
    }

    /// Check everything a single document can check without a module registry.
    ///
    /// Errors name the oscillation: `oscillation "intro": …`. Graph validity (compile,
    /// a scan sink, a pre-scan geometry node) is checked by [`crate::ProjectEngine`], which
    /// owns a registry.
    pub fn validate(&self) -> Result<(), String> {
        let who = if self.name.is_empty() {
            "oscillation (unnamed)".to_string()
        } else {
            format!("oscillation {:?}", self.name)
        };
        if self.name.trim().is_empty() {
            return Err(format!("{who}: name must not be empty"));
        }
        if ScopeProfile::by_name(&self.profile).is_none() {
            let known: Vec<String> = ScopeProfile::presets()
                .into_iter()
                .map(|p| p.name)
                .collect();
            return Err(format!(
                "{who}: unknown profile {:?}; known profiles: {}",
                self.profile,
                known.join(", ")
            ));
        }
        self.motion.validate(&who)?;
        self.look.validate(&who)?;
        if let Some(mix) = &self.mix {
            mix.validate(&who)?;
        }
        if let Some(camera) = &self.camera {
            camera.validate(&who)?;
        }
        if let Some(morph) = &self.morph {
            morph.validate(&who)?;
        }
        crate::cc::validate_cc_bindings(&self.cc_bindings, &who)?;
        validate_tap_modulators(&owb_params::table::registry(), &self.tap_modulators)
            .map_err(|err| format!("{who}: {err}"))?;
        Ok(())
    }
}

/// The on-disk wrapper: `format` plus a flattened [`Oscillation`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OscFile {
    pub format: String,
    #[serde(flatten)]
    pub oscillation: Oscillation,
}

/// Parse a `.osc` document.
///
/// A missing required field is a serde error naming it; an unknown `format` is an error
/// naming both the found and the expected tag; malformed JSON is an error, never a panic.
/// Optional fields take the defaults documented on [`Oscillation`], and the result passes
/// [`Oscillation::validate`].
pub fn parse_osc(src: &str) -> Result<Oscillation, String> {
    let file: OscFile =
        serde_json::from_str(src).map_err(|err| format!("osc: cannot parse JSON: {err}"))?;
    if file.format != OSC_FORMAT {
        return Err(format!(
            "osc: format {:?} is not {OSC_FORMAT:?}",
            file.format
        ));
    }
    file.oscillation.validate()?;
    Ok(file.oscillation)
}

/// Serialise an oscillation as a `.osc` document (indented, validated first).
pub fn to_osc_json(osc: &Oscillation) -> Result<String, String> {
    osc.validate()?;
    let file = OscFile {
        format: OSC_FORMAT.to_string(),
        oscillation: osc.clone(),
    };
    serde_json::to_string_pretty(&file).map_err(|err| format!("osc: cannot serialise: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motion::{MotionPreset, MotionTrack, TrackMode, TrackSource};
    use owb_control::modulate::{Ease as ModEase, Keyframe, Keyframes, Lfo, LfoShape};
    use owb_graph::Node;

    fn graph() -> Graph {
        let mut g = Graph::new();
        let text = g.add_node(Node::new("text", "text").with_text("A"));
        let fit = g.add_node(Node::new("fit", "fit"));
        let scan = g.add_node(Node::new("scan", "scan"));
        g.connect((text, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));
        g
    }

    fn full() -> Oscillation {
        let mut osc = Oscillation::new("intro", graph());
        osc.profile = "tek-2205-like".into();
        osc.motion = MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 3.0,
            amp: 0.2,
            phase: 0.25,
        });
        osc.look = OscLook {
            exposure: 2.0,
            bloom: 0.1,
            halo: 0.02,
            slow_frac: 0.01,
            slow_tau_ms: 10.0,
        };
        osc.camera = Some(OscCamera {
            mode: OscCameraMode::Persp,
            ortho_h: 2.0,
            fov: 90.0,
            yaw: 30.0,
            pitch: -15.0,
            dist: 7.0,
            target_x: 0.5,
            target_y: -0.25,
            target_z: 0.1,
        });
        osc.notes = Some("optional text".into());
        osc
    }

    #[test]
    fn osc_round_trips_through_json() {
        let osc = full();
        let json = to_osc_json(&osc).expect("the oscillation serialises");
        assert!(json.contains("\"format\": \"owb.osc/1\""));
        let back = parse_osc(&json).expect("to_osc_json's own output parses");
        assert_eq!(back, osc);
        // Serialising again is stable, so a file does not drift on every save.
        assert_eq!(to_osc_json(&back).unwrap(), json);
    }

    /// Issue #26: a `custom` motion block edited in the Rack sheet (a keyframe track and an
    /// LFO track) survives a `.osc` save and re-open, and the re-read tracks evaluate to the
    /// same curve.
    #[test]
    fn osc_custom_motion_tracks_round_trip_through_a_save() {
        let mut osc = Oscillation::new("custom", graph());
        osc.motion = MotionSpec {
            preset: MotionPreset::Custom,
            period_beats: 6.0,
            amp: 0.10,
            phase: 0.0,
            loop_: true,
            tracks: vec![
                MotionTrack {
                    target: "xform.rz".to_string(),
                    source: TrackSource::Keyframes(Keyframes::new(vec![
                        Keyframe {
                            t: 0.0,
                            value: 0.0,
                            ease: ModEase::Linear,
                        },
                        Keyframe {
                            t: 0.25,
                            value: 1.0,
                            ease: ModEase::Smooth,
                        },
                        Keyframe {
                            t: 0.5,
                            value: 0.35,
                            ease: ModEase::Smooth,
                        },
                        Keyframe {
                            t: 0.75,
                            value: -0.55,
                            ease: ModEase::Linear,
                        },
                        Keyframe {
                            t: 1.0,
                            value: 0.0,
                            ease: ModEase::Linear,
                        },
                    ])),
                    amount: 40.0,
                    offset: 0.0,
                    period_beats: 6.0,
                    phase: 0.0,
                    mode: TrackMode::Add,
                },
                MotionTrack {
                    target: "xform.ty".to_string(),
                    source: TrackSource::Keyframes(Keyframes::new(vec![
                        Keyframe {
                            t: 0.0,
                            value: 0.0,
                            ease: ModEase::Linear,
                        },
                        Keyframe {
                            t: 0.5,
                            value: 1.0,
                            ease: ModEase::Hold,
                        },
                        Keyframe {
                            t: 1.0,
                            value: 0.0,
                            ease: ModEase::Linear,
                        },
                    ])),
                    amount: 0.18,
                    offset: 0.0,
                    period_beats: 6.0,
                    phase: 0.0,
                    mode: TrackMode::Add,
                },
                MotionTrack {
                    target: "xform.sx".to_string(),
                    source: TrackSource::Lfo(Lfo {
                        shape: LfoShape::Saw,
                        rate_hz: 1.0,
                        depth: 1.0,
                        offset: 0.0,
                        phase: 0.0,
                    }),
                    amount: 0.4,
                    offset: 0.0,
                    period_beats: 12.0,
                    phase: 0.25,
                    mode: TrackMode::Set,
                },
            ],
            legacy_mode: None,
        };

        let json = to_osc_json(&osc).expect("the custom motion serialises");
        assert!(json.contains("\"preset\": \"custom\""), "{json}");
        assert!(json.contains("\"kind\": \"keyframes\""), "{json}");
        assert!(json.contains("\"ease\": \"smooth\""), "{json}");
        assert!(json.contains("\"ease\": \"hold\""), "{json}");
        // The default loop flag is omitted: a document carries no noise key.
        assert!(!json.contains("\"loop\""), "{json}");

        let back = parse_osc(&json).expect("its own output parses");
        assert_eq!(back, osc, "every field including the key points survives");
        assert_eq!(
            to_osc_json(&back).unwrap(),
            json,
            "a save is stable: parse -> serialise is byte-identical"
        );

        // The reopened tracks evaluate exactly the curve the edited ones drew.
        for beat in [0.0, 0.75, 1.5, 2.0, 3.0, 3.5, 4.5, 5.999, 6.0, 7.25] {
            assert_eq!(
                crate::motion::eval_tracks(&back.motion.tracks, beat),
                crate::motion::eval_tracks(&osc.motion.tracks, beat),
                "beat {beat}: the reopened track must evaluate the same value"
            );
        }
        // ... and the keyframe track really moves the transform (not an empty list).
        let moved = crate::motion::eval_tracks(&back.motion.tracks, 1.5);
        assert!(
            (moved[0].1 - 40.0).abs() < 1e-9,
            "the peak key holds 1.0 x 40 deg at beat 1.5: {moved:?}"
        );
    }

    #[test]
    fn osc_tap_modulators_round_trip_and_validate() {
        use crate::tap_mod::{TapFeature, TapModulator};

        let mut osc = full();
        osc.tap_modulators = vec![TapModulator {
            target: "warp.amount".into(),
            feature: TapFeature::High,
            amount: 1.0,
            offset: 0.0,
        }];
        let json = to_osc_json(&osc).expect("the oscillation serialises");
        assert!(json.contains("\"tap_modulators\""), "{json}");
        let back = parse_osc(&json).expect("the document parses back");
        assert_eq!(back, osc, "the modulator list survives save/load");
        assert_eq!(to_osc_json(&back).unwrap(), json);

        // An empty list writes no key: existing `.osc` files round-trip byte-identically.
        let json = to_osc_json(&Oscillation::new("bare", graph())).unwrap();
        assert!(!json.contains("tap_modulators"), "{json}");

        // An unknown target is refused with the oscillation named.
        let mut bad = Oscillation::new("bad", graph());
        bad.tap_modulators = vec![TapModulator {
            target: "nope.id".into(),
            feature: TapFeature::Low,
            amount: 1.0,
            offset: 0.0,
        }];
        let err = bad.validate().expect_err("an unknown target is refused");
        assert!(err.contains("unknown parameter id \"nope.id\""), "{err}");
        assert!(err.starts_with("oscillation \"bad\""), "{err}");
    }

    #[test]
    fn osc_missing_optional_fields_take_the_documented_defaults() {
        let json = r#"{
            "format": "owb.osc/1",
            "name": "bare",
            "graph": {
                "nodes": [
                    {"id": "t", "kind": "text", "params": [], "text": "A"},
                    {"id": "s", "kind": "scan", "params": []}
                ],
                "edges": [{"from": [0, 0], "to": [1, 0]}]
            }
        }"#;
        let osc = parse_osc(json).expect("the minimal document parses");
        assert_eq!(osc.name, "bare");
        assert_eq!(osc.profile, "ideal-dc");
        assert_eq!(osc.motion, MotionSpec::default());
        assert_eq!(osc.motion.preset, MotionPreset::Off);
        assert_eq!(osc.motion.period_beats, 2.0);
        assert_eq!(osc.motion.amp, 0.10);
        assert_eq!(osc.motion.phase, 0.0);
        assert_eq!(osc.look, OscLook::default());
        let crt = CrtLook::default();
        assert_eq!(osc.look.exposure, crt.exposure);
        assert_eq!(osc.look.bloom, crt.bloom);
        assert_eq!(osc.look.halo, crt.halo);
        assert_eq!(osc.look.slow_frac, crt.slow_frac);
        assert_eq!(osc.look.slow_tau_ms, crt.slow_tau_ms);
        assert!(osc.notes.is_none());
        // A defaulted look maps back to the default tube.
        assert_eq!(osc.look.to_crt_look(), CrtLook::default());
    }

    #[test]
    fn osc_rejects_an_unknown_format_and_names_the_field() {
        let good = to_osc_json(&Oscillation::new("x", graph())).unwrap();
        let wrong = good.replace("\"owb.osc/1\"", "\"owb.osc/2\"");
        let err = parse_osc(&wrong).expect_err("an unknown format must fail");
        assert!(
            err.contains("owb.osc/2"),
            "message names the found tag: {err}"
        );
        assert!(
            err.contains("owb.osc/1"),
            "message names the expected tag: {err}"
        );

        let no_name = good.replace("\"name\": \"x\",", "");
        let err = parse_osc(&no_name).expect_err("a missing name must fail");
        assert!(err.contains("name"), "message names the field: {err}");

        let no_graph = good.replace("\"graph\":", "\"not_graph\":");
        let err = parse_osc(&no_graph).expect_err("a missing graph must fail");
        assert!(err.contains("graph"), "message names the field: {err}");

        let no_format = good.replace("\"format\": \"owb.osc/1\",", "");
        let err = parse_osc(&no_format).expect_err("a missing format must fail");
        assert!(err.contains("format"), "message names the field: {err}");
    }

    #[test]
    fn osc_malformed_json_is_an_error_not_a_panic() {
        for src in [
            "",
            "{",
            "[]",
            "null",
            r#"{"format": 7, "name": "x"}"#,
            r#"{"format": "owb.osc/1", "name": "x", "graph": {"nodes": 3}}"#,
        ] {
            let err = parse_osc(src).expect_err("malformed JSON must be an error");
            assert!(!err.is_empty());
        }

        // An unknown motion preset is a clean serde error naming the variant.
        let good = to_osc_json(&Oscillation::new("x", graph())).unwrap();
        let bad_preset = good.replace("\"preset\": \"off\"", "\"preset\": \"sideways\"");
        let err = parse_osc(&bad_preset).expect_err("an unknown motion preset must fail");
        assert!(err.contains("sideways"), "{err}");
    }

    #[test]
    fn osc_validation_errors_name_the_offending_field() {
        let mut osc = Oscillation::new("bad", graph());
        osc.name = "  ".into();
        assert!(osc.validate().unwrap_err().contains("name"));

        let mut osc = Oscillation::new("bad", graph());
        osc.profile = "no-such-scope".into();
        let err = osc.validate().unwrap_err();
        assert!(err.contains("no-such-scope"), "{err}");
        assert!(
            err.contains("ideal-dc"),
            "message lists known profiles: {err}"
        );

        let mut osc = Oscillation::new("bad", graph());
        osc.motion.preset = MotionPreset::Sway;
        osc.motion.period_beats = 0.0;
        let err = osc.validate().unwrap_err();
        assert!(err.contains("period_beats"), "{err}");
        assert!(err.contains("bad"), "message names the oscillation: {err}");

        let mut osc = Oscillation::new("bad", graph());
        osc.look.exposure = f64::NAN;
        let err = osc.validate().unwrap_err();
        assert!(err.contains("exposure"), "{err}");

        // Motion off tolerates a zero period: the field is unused.
        let mut osc = Oscillation::new("ok", graph());
        osc.motion.period_beats = 0.0;
        assert!(osc.validate().is_ok());

        // to_osc_json validates first, so a bad look cannot be written as a null.
        let mut osc = Oscillation::new("bad", graph());
        osc.look.halo = f64::INFINITY;
        assert!(to_osc_json(&osc).is_err());
    }

    #[test]
    fn osc_motion_params_differ_inside_a_period_and_repeat_after_one() {
        let motion = OscMotion {
            mode: MotionMode::Sway,
            period_beats: 2.0,
            amp: 0.10,
            phase: 0.0,
        };
        let base = [0.0, 0.0, 0.0, 1.0, 1.0];
        let a = motion.transform_params(&base, 0.25);
        let b = motion.transform_params(&base, 0.75);
        assert_ne!(a, b, "two local beats in one period must differ");
        // The editor's sway at amp 0.10: ±9° rotation, ±0.018 vertical, ±4 % Y scale.
        let expected_rotation = 90.0 * 0.10 * (std::f64::consts::FRAC_PI_4).sin();
        assert!(
            (a[2] - expected_rotation).abs() < 1e-12,
            "rotation {} vs {expected_rotation}",
            a[2]
        );
        assert!(a[4] > 1.0 && a[4] <= 1.04 + 1e-12);

        let again = motion.transform_params(&base, 2.25);
        for (x, y) in a.iter().zip(&again) {
            assert!((x - y).abs() < 1e-9, "{x} vs {y} after one period");
        }

        // Off returns the base unchanged, whatever the beat.
        let off = OscMotion::off();
        assert_eq!(off.transform_params(&base, 0.0), base.to_vec());
        assert_eq!(off.transform_params(&base, 123.456), base.to_vec());

        // Spin makes one full turn per period and repeats.
        let spin = OscMotion {
            mode: MotionMode::Spin,
            period_beats: 4.0,
            amp: 0.1,
            phase: 0.0,
        };
        assert_eq!(spin.transform_params(&base, 0.0)[2], 0.0);
        assert!((spin.transform_params(&base, 1.0)[2] - 90.0).abs() < 1e-9);
        assert!(
            (spin.transform_params(&base, 4.0)[2]).abs() < 1e-9,
            "spin must wrap at the period"
        );

        // Pulse keeps the two scales equal and bounded by the amplitude.
        let pulse = OscMotion {
            mode: MotionMode::Pulse,
            period_beats: 2.0,
            amp: 0.10,
            phase: 0.0,
        };
        let p = pulse.transform_params(&base, 1.0);
        assert_eq!(p[3], p[4]);
        assert!((p[3] - 0.86).abs() < 1e-9, "pulse trough {}", p[3]);
        let q = pulse.transform_params(&base, 0.0);
        assert!((q[3] - 1.0).abs() < 1e-9, "pulse peak {}", q[3]);
    }

    const MINIMAL_OSC: &str = r#"{
        "format": "owb.osc/1",
        "name": "cam",
        "graph": {
            "nodes": [
                {"id": "t", "kind": "text", "params": [], "text": "A"},
                {"id": "s", "kind": "scan", "params": []}
            ],
            "edges": [{"from": [0, 0], "to": [1, 0]}]
        }
    }"#;

    #[test]
    fn osc_camera_serde_round_trip_and_defaults() {
        // Absent key -> None; the key is omitted again on the way out.
        let osc = parse_osc(MINIMAL_OSC).expect("the camera-less document parses");
        assert!(osc.camera.is_none());
        let json = to_osc_json(&Oscillation::new("no-cam", graph())).unwrap();
        assert!(
            !json.contains("\"camera\""),
            "an absent camera must not serialise: {json}"
        );

        // `{}` -> the identity defaults.
        let empty_object = MINIMAL_OSC.replace(
            "\"name\": \"cam\",",
            "\"name\": \"cam\",\n        \"camera\": {},",
        );
        let osc = parse_osc(&empty_object).expect("an empty camera object parses");
        let camera = osc.camera.expect("camera is present");
        assert_eq!(camera, OscCamera::default());
        assert_eq!(camera.mode, OscCameraMode::Ortho);
        assert_eq!(camera.ortho_h, 1.0);
        assert_eq!(camera.fov, 50.0);
        assert_eq!(camera.yaw, 0.0);
        assert_eq!(camera.pitch, 0.0);
        assert_eq!(camera.dist, 5.0);
        assert_eq!(
            (camera.target_x, camera.target_y, camera.target_z),
            (0.0, 0.0, 0.0)
        );
        assert!(camera.is_identity());

        // A full struct round-trips exactly.
        let mut osc = Oscillation::new("full-cam", graph());
        let camera = OscCamera {
            mode: OscCameraMode::Persp,
            ortho_h: 2.0,
            fov: 90.0,
            yaw: 30.0,
            pitch: -15.0,
            dist: 7.0,
            target_x: 0.5,
            target_y: -0.25,
            target_z: 0.1,
        };
        osc.camera = Some(camera);
        let json = to_osc_json(&osc).expect("the full camera serialises");
        let back = parse_osc(&json).expect("its own output parses");
        assert_eq!(back, osc);
        assert_eq!(back.camera, Some(camera));
        assert!(!camera.is_identity());

        // Unknown fields inside the camera are rejected, as is an unknown mode.
        let bad_key = MINIMAL_OSC.replace(
            "\"name\": \"cam\",",
            "\"name\": \"cam\",\n        \"camera\": {\"yaw\": 10.0, \"bogus\": 1},",
        );
        let err = parse_osc(&bad_key).expect_err("an unknown camera field must fail");
        assert!(err.contains("bogus"), "message names the field: {err}");

        let bad_mode = MINIMAL_OSC.replace(
            "\"name\": \"cam\",",
            "\"name\": \"cam\",\n        \"camera\": {\"mode\": \"isometric\"},",
        );
        let err = parse_osc(&bad_mode).expect_err("an unknown camera mode must fail");
        assert!(
            err.contains("isometric"),
            "message names the variant: {err}"
        );
    }

    #[test]
    fn osc_camera_validation_rejects_out_of_range() {
        fn error_for(edit: impl FnOnce(&mut OscCamera)) -> String {
            let mut osc = Oscillation::new("intro", graph());
            let mut camera = OscCamera::default();
            edit(&mut camera);
            osc.camera = Some(camera);
            osc.validate().expect_err("out-of-range camera must fail")
        }
        let cases: [(&str, Box<dyn FnOnce(&mut OscCamera)>); 5] = [
            ("pitch", Box::new(|c| c.pitch = 90.0)),
            ("dist", Box::new(|c| c.dist = 0.0)),
            ("fov", Box::new(|c| c.fov = 200.0)),
            ("ortho_h", Box::new(|c| c.ortho_h = 0.0)),
            ("yaw", Box::new(|c| c.yaw = 361.0)),
        ];
        for (field, edit) in cases {
            let err = error_for(edit);
            assert!(
                err.contains("oscillation \"intro\""),
                "message names the oscillation: {err}"
            );
            assert!(
                err.contains(&format!("camera.{field}")),
                "message names the field {field}: {err}"
            );
        }
        // Non-finite values are rejected too, and the inclusive endpoints are accepted.
        let err = error_for(|c| c.target_z = f64::NAN);
        assert!(err.contains("camera.target_z"), "{err}");
        let mut osc = Oscillation::new("intro", graph());
        osc.camera = Some(OscCamera {
            ortho_h: 8.0,
            fov: 150.0,
            yaw: -360.0,
            pitch: 89.0,
            dist: 100.0,
            target_x: -100.0,
            target_y: 100.0,
            target_z: 100.0,
            ..OscCamera::default()
        });
        assert!(osc.validate().is_ok(), "range endpoints are valid");
        assert!(OscCamera::default().validate("intro").is_ok());
    }

    #[test]
    fn osc_camera_ranges_match_the_project_module() {
        let registry = owb_graph::Registry::builtin();
        let desc = registry
            .describe("project")
            .expect("the project module is registered");
        let specs = desc.params;
        assert_eq!(specs.len(), 16, "the project module has 16 params");
        let names: Vec<&str> = specs.iter().map(|p| p.name).collect();
        assert_eq!(
            names,
            [
                "mode", "ortho_h", "fov", "yaw", "pitch", "dist", "target_x", "target_y",
                "target_z", "use_raw", "eye_x", "eye_y", "eye_z", "up_x", "up_y", "up_z"
            ]
        );
        let range = |i: usize| (specs[i].min, specs[i].max);
        assert_eq!(range(1), OscCamera::ORTHO_H_RANGE, "ortho_h");
        assert_eq!(range(2), OscCamera::FOV_RANGE, "fov");
        assert_eq!(range(3), OscCamera::YAW_RANGE, "yaw");
        assert_eq!(range(4), OscCamera::PITCH_RANGE, "pitch");
        assert_eq!(range(5), OscCamera::DIST_RANGE, "dist");
        assert_eq!(range(6), OscCamera::TARGET_RANGE, "target_x");
        assert_eq!(range(7), OscCamera::TARGET_RANGE, "target_y");
        assert_eq!(range(8), OscCamera::TARGET_RANGE, "target_z");

        let camera = OscCamera::default();
        assert_eq!(specs[0].default, camera.mode.param_value(), "mode default");
        assert_eq!(specs[1].default, camera.ortho_h, "ortho_h default");
        assert_eq!(specs[2].default, camera.fov, "fov default");
        assert_eq!(specs[3].default, camera.yaw, "yaw default");
        assert_eq!(specs[4].default, camera.pitch, "pitch default");
        assert_eq!(specs[5].default, camera.dist, "dist default");
        assert_eq!(specs[6].default, camera.target_x, "target_x default");
        assert_eq!(specs[7].default, camera.target_y, "target_y default");
        assert_eq!(specs[8].default, camera.target_z, "target_z default");

        // The engine's injected params fill every slot exactly, with `use_raw = 0` and the
        // raw-vector defaults in 10-15 (so a defaulted camera is the module's defaults).
        let params = camera.project_params();
        assert_eq!(params.len(), specs.len());
        for (i, (got, spec)) in params.iter().zip(&specs).enumerate() {
            assert_eq!(*got, spec.default, "project_params slot {i}");
        }
        assert_eq!(params[9], 0.0, "use_raw is off");
        let posed = OscCamera {
            mode: OscCameraMode::Persp,
            target_y: 0.25,
            ..OscCamera::default()
        }
        .project_params();
        assert_eq!(posed[0], 1.0, "persp is mode 1");
        assert_eq!(posed[7], 0.25, "target lands in slot 7");
        assert_eq!(posed[9], 0.0, "a posed orbit camera still sets use_raw = 0");
    }

    /// Insert `morph` into MINIMAL_OSC and parse it.
    fn with_morph(morph: serde_json::Value) -> Result<Oscillation, String> {
        let mut doc: serde_json::Value =
            serde_json::from_str(MINIMAL_OSC).expect("MINIMAL_OSC is valid JSON");
        doc.as_object_mut()
            .expect("the document is an object")
            .insert("morph".into(), morph);
        let text = serde_json::to_string(&doc).expect("serialises");
        parse_osc(&text)
    }

    #[test]
    fn morph_round_rips_and_defaults() {
        // Absent: None, and the key is omitted again on the way out.
        let osc = parse_osc(MINIMAL_OSC).expect("the morph-less document parses");
        assert!(osc.morph.is_none());
        let json = to_osc_json(&Oscillation::new("no-morph", graph())).unwrap();
        assert!(
            !json.contains("\"morph\""),
            "an absent morph must not serialise: {json}"
        );

        // Empty block / target-less block defaults: target variant with empty groups,
        // mode auto, t 0, no sweep.
        for morph in [
            serde_json::json!({}),
            serde_json::json!({ "target": { "kind": "variant" } }),
        ] {
            let osc = with_morph(morph).expect("the defaulted morph parses");
            let morph = osc.morph.expect("morph is present");
            assert_eq!(morph.mode, OscMorphMode::Auto);
            assert_eq!(morph.t, 0.0);
            assert!(morph.sweep.is_none());
            assert_eq!(morph.target, OscMorphTarget::default());
            match &morph.target {
                OscMorphTarget::Variant {
                    fit,
                    xform,
                    warp,
                    cam,
                } => {
                    assert!(
                        fit.is_empty() && xform.is_empty() && warp.is_empty() && cam.is_empty()
                    );
                }
                other => panic!("expected a variant target, got {other:?}"),
            }
        }

        // A full variant + sweep round-trips exactly through JSON.
        let mut fit = BTreeMap::new();
        fit.insert("fit.margin".to_string(), 0.12);
        let mut xform = BTreeMap::new();
        xform.insert("xform.tx".to_string(), 0.25);
        xform.insert("xform.rz".to_string(), 15.0);
        let mut warp = BTreeMap::new();
        warp.insert("warp.amount".to_string(), 0.4);
        let mut cam = BTreeMap::new();
        cam.insert("cam.yaw".to_string(), 35.0);
        let mut osc = Oscillation::new("full-morph", graph());
        osc.morph = Some(OscMorph {
            target: OscMorphTarget::Variant {
                fit,
                xform,
                warp,
                cam,
            },
            mode: OscMorphMode::Pair,
            t: 0.37,
            sweep: Some(OscMorphSweep {
                from: 0.1,
                to: 0.9,
                ease: Ease::InOut,
            }),
            t_override: None,
        });
        let json = to_osc_json(&osc).expect("the full morph serialises");
        assert!(json.contains("\"morph\""), "{json}");
        assert!(json.contains("\"sweep\""), "{json}");
        let back = parse_osc(&json).expect("its own output parses");
        assert_eq!(back, osc);
        assert_eq!(to_osc_json(&back).unwrap(), json);

        // An oscillation target round-trips too, and is valid on its own in a `.osc`
        // (there is no sibling table to check until project validation).
        let mut osc = Oscillation::new("osc-target", graph());
        osc.morph = Some(OscMorph {
            target: OscMorphTarget::Oscillation {
                name: "groove".into(),
            },
            mode: OscMorphMode::Single,
            t: 1.0,
            sweep: None,
            t_override: None,
        });
        let json = to_osc_json(&osc).expect("the oscillation target serialises");
        let back = parse_osc(&json).expect("its own output parses");
        assert_eq!(back, osc);
        assert_eq!(
            back.morph.as_ref().map(|m| &m.target),
            Some(&OscMorphTarget::Oscillation {
                name: "groove".into()
            })
        );

        // Defaults when `mode` is lowered: `"mode": "pair"` parses to Pair.
        let pair = with_morph(serde_json::json!({
            "target": { "kind": "variant" },
            "mode": "pair"
        }))
        .expect("pair mode parses");
        assert_eq!(pair.morph.unwrap().mode, OscMorphMode::Pair);
        assert_eq!(OscMorphMode::default(), OscMorphMode::Auto);

        // Unknown kind (including the optional-later `shape`) is rejected.
        let err = with_morph(serde_json::json!({ "target": { "kind": "shape", "strokes": [] } }))
            .expect_err("shape kind must fail");
        assert!(err.contains("shape"), "message names the kind: {err}");
        let err = with_morph(serde_json::json!({ "target": { "kind": "bogus" } }))
            .expect_err("an unknown kind must fail");
        assert!(err.contains("bogus"), "message names the kind: {err}");
    }

    #[test]
    fn morph_validation_rejects_bad_documents() {
        // Foreign prefix in a group: error names the oscillation and the id.
        let err = with_morph(serde_json::json!({
            "target": { "kind": "variant", "fit": { "xform.tx": 0.2 } }
        }))
        .expect_err("a foreign prefix must fail");
        assert!(err.contains("oscillation \"cam\""), "{err}");
        assert!(err.contains("xform.tx"), "message names the id: {err}");
        assert!(err.contains("fit"), "message names the group: {err}");

        // Unknown registry id.
        let err = with_morph(serde_json::json!({
            "target": { "kind": "variant", "warp": { "warp.bogus": 0.2 } }
        }))
        .expect_err("an unknown registry id must fail");
        assert!(err.contains("oscillation \"cam\""), "{err}");
        assert!(err.contains("warp.bogus"), "message names the id: {err}");

        // Non-finite values in a group and in `t`.
        let mut osc = with_morph(serde_json::json!({
            "target": { "kind": "variant", "xform": { "xform.tx": 0.2 } },
            "t": 0.0
        }))
        .expect("the baseline morph parses");
        if let OscMorphTarget::Variant { xform, .. } = &mut osc.morph.as_mut().unwrap().target {
            xform.insert("xform.tx".into(), f64::NAN);
        }
        let err = osc
            .validate()
            .expect_err("a non-finite group value must fail");
        assert!(err.contains("xform.tx"), "{err}");

        let mut osc = with_morph(serde_json::json!({
            "target": { "kind": "variant" },
            "t": 0.5
        }))
        .expect("the baseline morph parses");
        osc.morph.as_mut().unwrap().t = f64::NAN;
        let err = osc.validate().expect_err("a non-finite t must fail");
        assert!(err.contains("morph.t"), "{err}");
        assert!(err.contains("cam"), "message names the oscillation: {err}");

        // sweep.from > 1.
        let err = with_morph(serde_json::json!({
            "target": { "kind": "variant" },
            "sweep": { "from": 1.5, "to": 1.0 }
        }))
        .expect_err("sweep.from > 1 must fail");
        assert!(err.contains("sweep.from"), "{err}");

        // `shape` kind.
        let err = with_morph(serde_json::json!({
            "target": { "kind": "shape", "strokes": [] }
        }))
        .expect_err("the shape kind must fail");
        assert!(err.contains("shape"), "{err}");

        // Self-target and missing oscillation target at project level.
        let mut self_osc = Oscillation::new("a", graph());
        self_osc.morph = Some(OscMorph {
            target: OscMorphTarget::Oscillation { name: "a".into() },
            ..OscMorph::default()
        });
        let mut p = crate::project::Project::new("self");
        p.oscillations = vec![self_osc];
        let err = p.validate().expect_err("a self-target must fail");
        assert!(err.contains("itself"), "{err}");
        assert!(
            err.contains("\"a\""),
            "message names the oscillation: {err}"
        );

        let mut missing = Oscillation::new("a", graph());
        missing.morph = Some(OscMorph {
            target: OscMorphTarget::Oscillation {
                name: "groove".into(),
            },
            ..OscMorph::default()
        });
        let mut p = crate::project::Project::new("missing");
        p.oscillations = vec![missing];
        let err = p
            .validate()
            .expect_err("a missing oscillation target must fail");
        assert!(err.contains("groove"), "message names the target: {err}");
        assert!(err.contains("unknown oscillation"), "{err}");
    }

    #[test]
    fn morph_t_override_beats_sweep_and_static_t() {
        let mut morph = OscMorph {
            t: 0.25,
            sweep: Some(OscMorphSweep {
                from: 0.0,
                to: 1.0,
                ease: Ease::Linear,
            }),
            ..OscMorph::default()
        };
        let beats = [0.0, 1.0, 2.0, 4.0, 9.0];
        // Without an override, the sweep is the built-in track for morph.t.
        for &beat in &beats {
            let expected = (beat / 4.0_f64).clamp(0.0, 1.0);
            let got = morph.t_at(beat, 4.0);
            assert!(
                (got - expected).abs() < 1e-12,
                "sweep at beat {beat}: {got} vs {expected}"
            );
        }

        // The runtime override wins at every beat regardless of sweep or static t.
        morph.set_t_override(0.8);
        assert_eq!(morph.t_override(), Some(0.8));
        for &beat in &beats {
            assert_eq!(morph.t_at(beat, 4.0), 0.8, "override at beat {beat}");
        }

        // Clearing the override restores the sweep.
        morph.t_override = None;
        assert_eq!(morph.t_override(), None);
        assert_eq!(morph.t_at(1.0, 4.0), 0.25);
        assert_eq!(morph.t_at(4.0, 4.0), 1.0);

        // set_t_override clamps to the registry's 0..=1, like morph.t.
        morph.set_t_override(5.0);
        assert_eq!(morph.t_override(), Some(1.0));
        assert_eq!(morph.t_at(0.0, 4.0), 1.0);
        morph.set_t_override(-1.0);
        assert_eq!(morph.t_override(), Some(0.0));
        assert_eq!(morph.t_at(4.0, 4.0), 0.0);

        // Static t is used when there is no sweep and no override.
        let mut stat = OscMorph {
            t: 0.25,
            ..OscMorph::default()
        };
        assert_eq!(stat.t_at(7.5, 4.0), 0.25);
        stat.set_t_override(0.9);
        assert_eq!(stat.t_at(7.5, 4.0), 0.9);
    }

    #[test]
    fn morph_t_override_is_not_serialised() {
        let mut osc = Oscillation::new("override", graph());
        osc.morph = Some(OscMorph {
            t: 0.25,
            ..OscMorph::default()
        });
        let plain = to_osc_json(&osc).expect("the morph serialises");
        assert!(!plain.contains("t_override"), "{plain}");

        // A runtime override changes no serialised byte and does not survive a parse.
        osc.morph.as_mut().unwrap().set_t_override(0.8);
        let overridden = to_osc_json(&osc).expect("the overridden morph serialises");
        assert_eq!(overridden, plain);
        assert!(!overridden.contains("t_override"), "{overridden}");
        let back = parse_osc(&overridden).expect("its own output parses");
        let morph = back.morph.expect("morph is present");
        assert_eq!(morph.t_override(), None);
        assert_eq!(morph.t, 0.25);

        // A document never sets the runtime override.
        let err = with_morph(serde_json::json!({ "t_override": 0.8 }))
            .expect_err("a document must not set the runtime override");
        assert!(err.contains("t_override"), "{err}");
    }

    /// Insert `mix` into MINIMAL_OSC and parse it.
    fn with_mix(mix: serde_json::Value) -> Result<Oscillation, String> {
        let mut doc: serde_json::Value =
            serde_json::from_str(MINIMAL_OSC).expect("MINIMAL_OSC is valid JSON");
        doc.as_object_mut()
            .expect("the document is an object")
            .insert("mix".into(), mix);
        let text = serde_json::to_string(&doc).expect("serialises");
        parse_osc(&text)
    }

    #[test]
    fn osc_without_mix_writes_no_mix_key_and_old_documents_round_trip_byte_identically() {
        // The legacy fixture is an old document: it has no `mix` key and must keep none.
        let old = include_str!("../../../examples/legacy-opener.osc");
        let osc = parse_osc(old).expect("the legacy document parses");
        assert!(osc.mix.is_none(), "the old document carries no mixer");
        let json = to_osc_json(&osc).expect("the parsed document serialises");
        assert!(
            !json.contains("\"mix\""),
            "an absent mix must not serialise a key: {json}"
        );
        let back = parse_osc(&json).expect("its own output parses");
        assert_eq!(back, osc);
        assert_eq!(
            to_osc_json(&back).unwrap(),
            json,
            "serialising an old document is byte-identical run to run"
        );

        // A defaulted oscillation writes no mix key either.
        let plain = to_osc_json(&Oscillation::new("no-mix", graph())).unwrap();
        assert!(!plain.contains("\"mix\""), "{plain}");
        assert_eq!(
            to_osc_json(&parse_osc(&plain).unwrap()).unwrap(),
            plain,
            "parse -> serialise is byte-identical"
        );

        // A minimal document with no mix round-trips and keeps its bytes on re-serialise.
        let minimal = to_osc_json(&parse_osc(MINIMAL_OSC).unwrap()).unwrap();
        assert!(!minimal.contains("\"mix\""), "{minimal}");
        assert_eq!(to_osc_json(&parse_osc(&minimal).unwrap()).unwrap(), minimal);
    }

    #[test]
    fn osc_mix_round_trips_all_fields_for_file_and_stream() {
        // File source: all fields except `device`, which stays absent.
        let mut osc = Oscillation::new("file-mix", graph());
        osc.mix = Some(OscMix {
            source: MixSource::File,
            path: Some("bed.wav".into()),
            device: None,
            law: MixLaw::Smooth,
            gain_a: 0.0,
            gain_b: -1.9,
            xfade: 0.25,
            mute: false,
        });
        let json = to_osc_json(&osc).expect("the file mix serialises");
        assert!(json.contains("\"mix\""), "{json}");
        assert!(json.contains("\"source\": \"file\""), "{json}");
        assert!(json.contains("\"path\": \"bed.wav\""), "{json}");
        assert!(
            !json.contains("\"device\""),
            "absent device stays out: {json}"
        );
        assert!(json.contains("\"law\": \"smooth\""), "{json}");
        assert!(json.contains("\"gain_a\": 0.0"), "{json}");
        assert!(json.contains("\"gain_b\": -1.9"), "{json}");
        assert!(json.contains("\"xfade\": 0.25"), "{json}");
        assert!(json.contains("\"mute\": false"), "{json}");
        let back = parse_osc(&json).expect("its own output parses");
        assert_eq!(back, osc);
        assert_eq!(back.mix, osc.mix);
        assert_eq!(to_osc_json(&back).unwrap(), json);

        // Stream source: device present, path absent, all gains/mute at other values.
        let mut osc = Oscillation::new("stream-mix", graph());
        osc.mix = Some(OscMix {
            source: MixSource::Stream,
            path: None,
            device: Some("alsa:hw:1,0".into()),
            law: MixLaw::EqualPower,
            gain_a: -60.0,
            gain_b: 12.0,
            xfade: 1.0,
            mute: true,
        });
        let json = to_osc_json(&osc).expect("the stream mix serialises");
        assert!(json.contains("\"source\": \"stream\""), "{json}");
        assert!(json.contains("\"device\": \"alsa:hw:1,0\""), "{json}");
        assert!(!json.contains("\"path\""), "absent path stays out: {json}");
        assert!(json.contains("\"law\": \"equal_power\""), "{json}");
        assert!(json.contains("\"gain_a\": -60.0"), "{json}");
        assert!(json.contains("\"gain_b\": 12.0"), "{json}");
        assert!(json.contains("\"xfade\": 1.0"), "{json}");
        assert!(json.contains("\"mute\": true"), "{json}");
        let back = parse_osc(&json).expect("its own output parses");
        assert_eq!(back, osc);
        assert_eq!(to_osc_json(&back).unwrap(), json);

        // Linear law round-trips under its own JSON spelling.
        let mut osc = Oscillation::new("linear-mix", graph());
        osc.mix = Some(OscMix {
            law: MixLaw::Linear,
            ..OscMix::default()
        });
        let json = to_osc_json(&osc).unwrap();
        assert!(json.contains("\"law\": \"linear\""), "{json}");
        assert_eq!(parse_osc(&json).unwrap(), osc);
    }

    #[test]
    fn osc_mix_missing_fields_take_the_defaults() {
        // `{}` is the mixer off with every default.
        let osc = with_mix(serde_json::json!({})).expect("an empty mix block parses");
        let mix = osc.mix.expect("mix is present");
        assert_eq!(mix, OscMix::default());
        assert_eq!(mix.source, MixSource::None);
        assert_eq!(mix.path, None);
        assert_eq!(mix.device, None);
        assert_eq!(mix.law, MixLaw::Smooth);
        assert_eq!(mix.gain_a, 0.0);
        assert_eq!(mix.gain_b, 0.0);
        assert_eq!(mix.xfade, 0.0);
        assert!(!mix.mute);
        assert!(mix.is_identity());

        // A file block without `law` / `mute` / gains takes the defaults (smooth, unmuted).
        let osc = with_mix(serde_json::json!({ "source": "file", "path": "bed.wav" }))
            .expect("a minimal file mix parses");
        let mix = osc.mix.unwrap();
        assert_eq!(mix.source, MixSource::File);
        assert_eq!(mix.path.as_deref(), Some("bed.wav"));
        assert_eq!(mix.law, MixLaw::Smooth);
        assert_eq!(mix.gain_a, 0.0);
        assert_eq!(mix.gain_b, 0.0);
        assert_eq!(mix.xfade, 0.0);
        assert!(!mix.mute);

        // A stream block needs no device (absent = default input).
        let osc = with_mix(serde_json::json!({ "source": "stream" }))
            .expect("a device-less stream mix parses");
        let mix = osc.mix.unwrap();
        assert_eq!(mix.source, MixSource::Stream);
        assert_eq!(mix.device, None);
        assert_eq!(MixSource::default(), MixSource::None);
        assert_eq!(MixLaw::default(), MixLaw::Smooth);
    }

    #[test]
    fn osc_mix_validation_rejects_out_of_range_and_bad_sources() {
        fn error_for(edit: impl FnOnce(&mut OscMix)) -> String {
            let mut osc = Oscillation::new("intro", graph());
            let mut mix = OscMix {
                source: MixSource::File,
                path: Some("bed.wav".into()),
                ..OscMix::default()
            };
            edit(&mut mix);
            osc.mix = Some(mix);
            osc.validate()
                .expect_err("the bad mix must fail validation")
        }
        let cases: [(&str, Box<dyn FnOnce(&mut OscMix)>); 7] = [
            ("mix.gain_a", Box::new(|m| m.gain_a = 12.5)),
            ("mix.gain_a", Box::new(|m| m.gain_a = -60.5)),
            ("mix.gain_b", Box::new(|m| m.gain_b = f64::NAN)),
            ("mix.gain_b", Box::new(|m| m.gain_b = f64::INFINITY)),
            ("mix.xfade", Box::new(|m| m.xfade = 1.5)),
            ("mix.xfade", Box::new(|m| m.xfade = -0.1)),
            ("mix.xfade", Box::new(|m| m.xfade = f64::NAN)),
        ];
        for (field, edit) in cases {
            let err = error_for(edit);
            assert!(
                err.contains("oscillation \"intro\""),
                "message names the oscillation: {err}"
            );
            assert!(
                err.contains(field),
                "message names the field {field}: {err}"
            );
        }

        // source = file requires a non-empty path.
        let err = error_for(|m| m.path = None);
        assert!(err.contains("oscillation \"intro\""), "{err}");
        assert!(err.contains("mix.path"), "{err}");
        let err = error_for(|m| m.path = Some("   ".into()));
        assert!(err.contains("mix.path"), "{err}");

        // Validation runs inside parse_osc / to_osc_json, so a bad document never loads.
        let bad_gain = with_mix(serde_json::json!({ "gain_a": 30.0 }))
            .expect_err("gain_a 30 must fail validation at parse");
        assert!(bad_gain.contains("gain_a"), "{bad_gain}");
        assert!(bad_gain.contains("oscillation \"cam\""), "{bad_gain}");
        let bad_xfade = with_mix(serde_json::json!({ "xfade": 1.5 }))
            .expect_err("xfade 1.5 must fail validation at parse");
        assert!(bad_xfade.contains("xfade"), "{bad_xfade}");
        let bad_path = with_mix(serde_json::json!({ "source": "file" }))
            .expect_err("file with no path must fail validation at parse");
        assert!(bad_path.contains("mix.path"), "{bad_path}");

        let mut osc = Oscillation::new("bad", graph());
        osc.mix = Some(OscMix {
            gain_a: 99.0,
            ..OscMix::default()
        });
        assert!(to_osc_json(&osc).is_err(), "to_osc_json validates first");

        // Bad enum spellings are clean serde errors naming the variant.
        let err =
            with_mix(serde_json::json!({ "law": "cubic" })).expect_err("an unknown law must fail");
        assert!(err.contains("cubic"), "{err}");
        let err = with_mix(serde_json::json!({ "source": "mic" }))
            .expect_err("an unknown source must fail");
        assert!(err.contains("mic"), "{err}");

        // The inclusive range endpoints and every source/law combination are valid.
        for (source, path, device) in [
            (MixSource::None, None, None),
            (MixSource::File, Some("bed.wav".to_string()), None),
            (MixSource::Stream, None, None),
            (MixSource::Stream, None, Some("alsa:hw:1,0".to_string())),
        ] {
            for law in [MixLaw::Linear, MixLaw::EqualPower, MixLaw::Smooth] {
                let mut osc = Oscillation::new("ok", graph());
                osc.mix = Some(OscMix {
                    source,
                    path: path.clone(),
                    device: device.clone(),
                    law,
                    gain_a: -60.0 + if law == MixLaw::Linear { 0.0 } else { 72.0 },
                    gain_b: 12.0,
                    xfade: 1.0,
                    mute: true,
                });
                assert!(osc.validate().is_ok(), "{law:?} {source:?} is valid");
            }
        }
        assert_eq!(MixSource::File.name(), "file");
        assert_eq!(MixSource::Stream.name(), "stream");
        assert_eq!(MixSource::None.name(), "none");
    }
}
