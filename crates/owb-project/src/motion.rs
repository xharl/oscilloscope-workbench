//! Beat-driven motion over the 3D transform stack: presets and generic param tracks
//! (`docs/live-design.md` §4.2.1, task s2b-08).
//!
//! A [`MotionSpec`] is a named [`MotionPreset`] expanded into a bundle of [`MotionTrack`]s
//! (or, for [`MotionPreset::Custom`], the spec's own `tracks`). A track reads one of the
//! existing modulators in `owb_control::modulate` at the position
//! `local_beat / period_beats + phase` (unitless cycles here; the modulators never interpret
//! the unit) and maps its value to the target parameter:
//!
//! - `Add`: `value = base + amount * source`
//! - `Set`: `value = offset + amount * source` (the base parameter is replaced)
//!
//! Nothing in this module reads a clock or an RNG; every value is a pure `f64` function of
//! `local_beat`. Frame quantisation is the engine's job (s2b-09).
//!
//! # Preset table
//!
//! `preset_tracks(preset, amp, period_beats, phase)` returns one row per managed `xform.*`
//! id, all `TrackMode::Add` with `offset: 0.0` and the spec's `period_beats` / `phase`
//! unless noted. Oscillating presets use a sine LFO (`offset 0, depth 1, phase 0`); the
//! one-turn ramps (spin/tumble/roll/flip) use a saw ramp LFO configured as
//! `shape = Saw, depth = 0.5, offset = 0.5`, which returns the wrapped phase fraction
//! `frac(local_beat / period_beats + phase)` in `[0, 1)`.
//!
//! | preset | tracks (target: amount, notes) |
//! |---|---|
//! | `off` | none |
//! | `sway` | `xform.rz`: `90.0 * amp`; `xform.ty`: `0.18 * amp`; `xform.sy`: `0.4 * amp` (sine) |
//! | `spin_x` | `xform.rx`: `360.0` (ramp, amp ignored) |
//! | `spin_y` | `xform.ry`: `360.0` (ramp) |
//! | `spin_z` | `xform.rz`: `360.0` (ramp; legacy `spin`) |
//! | `tumble` | `xform.rx`: `360.0`; `xform.rz`: `360.0`, phase `+ 0.25` (ramps) |
//! | `orbit` | `xform.tx`: `0.35`; `xform.ty`: `0.35`, phase `+ 0.25` (sines) |
//! | `bob` | `xform.ty`: `0.18` (sine) |
//! | `pulse` | `xform.sx`: `0.4 * amp`; `xform.sy`: `0.4 * amp` (sines) |
//! | `roll` | `xform.rz`: `360.0`, period fixed at `4.0` beats (ramp) |
//! | `flip_x` | `xform.sx`: `-2.0` in `Set` mode (ramp) |
//! | `flip_y` | `xform.sy`: `-2.0` in `Set` mode (ramp) |
//! | `wobble` | `xform.rz`: `90.0 * amp`, period `/ 2`; `xform.rx`: `45.0 * amp`, period `/ 3` (sines) |
//! | `custom` | the spec's own `tracks` (empty in `preset_tracks`; `MotionSpec` supplies them) |
//!
//! # `flip_*` formula
//!
//! The flip rows are `Set` tracks on `xform.sx` / `xform.sy` with `amount = -2.0`,
//! `offset = 0.0`, and the ramp source `f = frac(local_beat / period_beats + phase) ∈ [0,1)`.
//! The evaluated value (and the parameter value, since `Set` replaces the base) is
//! `value = offset + amount * source = -2.0 * f`: `0` at phase 0 (edge-on), `-1` at half a
//! period (the exact sign flip of the identity base scale), approaching `-2` as the period
//! wraps. The formula is deterministic and ignores `amp`.
//!
//! # Legacy equivalence
//!
//! `transform_params` keeps `OscMotion::transform_params` bit-for-bit identical for the
//! legacy presets: canonical `sway` / `spin_z` / `pulse` (and a spec constructed from
//! `legacy_mode`, or a legacy `{"mode": ...}` document) are evaluated with the legacy
//! [`OscMotion`] formulas (multiplicative breathing scale, double-frequency vertical
//! drift and the cosine breathe of `pulse`), and `off` returns the base unchanged. Other
//! presets evaluate their tracks through the `xform.*` → parameter-index table in
//! [`crate::targets`].
//!
//! # Serialisation
//!
//! `MotionSpec` serialises `preset` (canonical), `period_beats`, `amp`, `phase`, `tracks`
//! and — only when it is `false` — `loop`; `legacy_mode` is never written back (legacy
//! `mode` documents map to the canonical preset on read). A `TrackSource` serialises as
//! `{"kind": ...}`: `lfo` and `envelope` with their own fields, `keyframes` with the
//! sorted `points` list read back through `Keyframes::points` (`t`, `value`, `ease`), so a
//! keyframe track round-trips to the curve it renders.

use owb_control::modulate::{Ease, Envelope, Keyframe, Keyframes, Lfo, LfoShape};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::osc::{MotionMode, OscMotion};

/// The preset selector for a [`MotionSpec`] (`motion.preset` in the registry).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionPreset {
    /// Leave the transform alone (the default).
    #[default]
    Off,
    /// Legacy sway: rotation + vertical drift + breathing Y.
    Sway,
    /// One full turn per period about X.
    SpinX,
    /// One full turn per period about Y.
    SpinY,
    /// One full turn per period about Z (legacy `spin`).
    SpinZ,
    /// Two-axis tumble: X and Z full turns, Z phase-offset by a quarter period.
    Tumble,
    /// Circle in the XY plane.
    Orbit,
    /// Vertical bob.
    Bob,
    /// Legacy pulse: both scales breathe together.
    Pulse,
    /// Slow roll about Z, one turn every four beats.
    Roll,
    /// Mirror flip about the Y axis through `xform.sx`.
    FlipX,
    /// Mirror flip about the X axis through `xform.sy`.
    FlipY,
    /// Small three-axis wobble (Z, X at 1:2 periods).
    Wobble,
    /// User-supplied tracks from [`MotionSpec::tracks`].
    Custom,
}

/// How a track combines its source with the parameter base.
impl MotionPreset {
    /// The preset's registry label (`MOTION_PRESETS` spelling): `off`, `sway`, `spin_x`,
    /// `spin_y`, `spin_z`, `tumble`, `orbit`, `bob`, `pulse`, `roll`, `flip_x`, `flip_y`,
    /// `wobble`, `custom`.
    ///
    /// This is the document spelling: `motion.preset` in a `.osc` / `.owb` motion block
    /// uses the label, and the Rack's discrete selector resolves the same names.
    pub const fn label(self) -> &'static str {
        match self {
            MotionPreset::Off => "off",
            MotionPreset::Sway => "sway",
            MotionPreset::SpinX => "spin_x",
            MotionPreset::SpinY => "spin_y",
            MotionPreset::SpinZ => "spin_z",
            MotionPreset::Tumble => "tumble",
            MotionPreset::Orbit => "orbit",
            MotionPreset::Bob => "bob",
            MotionPreset::Pulse => "pulse",
            MotionPreset::Roll => "roll",
            MotionPreset::FlipX => "flip_x",
            MotionPreset::FlipY => "flip_y",
            MotionPreset::Wobble => "wobble",
            MotionPreset::Custom => "custom",
        }
    }

    /// Every preset label in registry order (`MOTION_PRESETS`, index 0 = `off`).
    pub fn labels() -> &'static [&'static str] {
        &owb_params::table::MOTION_PRESETS
    }

    /// Resolve a preset label (`spin_x`, `custom`, …) or the legacy four-mode spelling
    /// (`spin` → `spin_z`). An unknown label is `None`.
    pub fn parse(name: &str) -> Option<Self> {
        let label = name.trim().to_ascii_lowercase();
        let label = if label == "spin" {
            "spin_z"
        } else {
            label.as_str()
        };
        let found = Self::labels().iter().find(|known| **known == label)?;
        Some(crate::rack::preset_for(found))
    }

    /// The preset for a `motion.preset` registry value: the rounded index into
    /// `MOTION_PRESETS`, clamped; a non-finite value is `off`.
    pub fn from_registry_index(value: f64) -> Self {
        let labels = Self::labels();
        let last = labels.len() - 1;
        let index = if value.is_finite() {
            value.round().clamp(0.0, last as f64) as usize
        } else {
            0
        };
        crate::rack::preset_for(labels[index])
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackMode {
    /// `value = base + amount * source`.
    #[default]
    Add,
    /// `value = offset + amount * source` (replaces the base).
    Set,
}

/// A legacy `OscMotion.mode` written as `{"mode": ...}`. Kept so a legacy document parses
/// and so `validate` can reject a document that also carries a conflicting `preset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LegacyMode {
    Sway,
    Spin,
    Pulse,
    Off,
}

impl LegacyMode {
    /// The canonical preset this legacy mode maps to.
    pub fn preset(self) -> MotionPreset {
        match self {
            LegacyMode::Sway => MotionPreset::Sway,
            LegacyMode::Spin => MotionPreset::SpinZ,
            LegacyMode::Pulse => MotionPreset::Pulse,
            LegacyMode::Off => MotionPreset::Off,
        }
    }

    fn motion_mode(self) -> MotionMode {
        match self {
            LegacyMode::Sway => MotionMode::Sway,
            LegacyMode::Spin => MotionMode::Spin,
            LegacyMode::Pulse => MotionMode::Pulse,
            LegacyMode::Off => MotionMode::Off,
        }
    }
}

/// One modulation source: reuse the existing `owb_control::modulate` types.
#[derive(Debug, Clone, PartialEq)]
pub enum TrackSource {
    Lfo(Lfo),
    Keyframes(Keyframes),
    Envelope(Envelope),
}

/// One parameter track: a source evaluated at `local_beat / period_beats + phase`, scaled
/// by `amount` and `offset` onto `target` (an `xform.*` registry id this wave).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MotionTrack {
    pub target: String,
    pub source: TrackSource,
    pub amount: f64,
    pub offset: f64,
    pub period_beats: f64,
    pub phase: f64,
    pub mode: TrackMode,
}

impl<'de> Deserialize<'de> for MotionTrack {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct MotionTrackWire {
            target: String,
            source: TrackSource,
            #[serde(default)]
            amount: f64,
            #[serde(default)]
            offset: f64,
            #[serde(default = "default_period_beats")]
            period_beats: f64,
            #[serde(default)]
            phase: f64,
            #[serde(default)]
            mode: TrackMode,
        }
        let wire = MotionTrackWire::deserialize(deserializer)?;
        Ok(MotionTrack {
            target: wire.target,
            source: wire.source,
            amount: wire.amount,
            offset: wire.offset,
            period_beats: wire.period_beats,
            phase: wire.phase,
            mode: wire.mode,
        })
    }
}

/// Beat-driven motion: a preset (or custom tracks) over the 3D transform stack.
#[derive(Debug, Clone, PartialEq)]
pub struct MotionSpec {
    pub preset: MotionPreset,
    pub period_beats: f64,
    pub amp: f64,
    pub phase: f64,
    pub loop_: bool,
    pub tracks: Vec<MotionTrack>,
    pub legacy_mode: Option<LegacyMode>,
}

impl From<OscMotion> for MotionSpec {
    fn from(motion: OscMotion) -> Self {
        Self::from_legacy(motion)
    }
}

fn default_period_beats() -> f64 {
    2.0
}

fn default_amp() -> f64 {
    0.10
}

impl Default for MotionSpec {
    fn default() -> Self {
        Self {
            preset: MotionPreset::Off,
            period_beats: default_period_beats(),
            amp: default_amp(),
            phase: 0.0,
            loop_: true,
            tracks: Vec::new(),
            legacy_mode: None,
        }
    }
}

impl Serialize for MotionSpec {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        // `loop` is omitted when it is the default (true): a document that never set it
        // keeps the canonical five-key shape.
        let fields = if self.loop_ { 5 } else { 6 };
        let mut state = serializer.serialize_struct("MotionSpec", fields)?;
        state.serialize_field("preset", &self.preset)?;
        state.serialize_field("period_beats", &self.period_beats)?;
        state.serialize_field("amp", &self.amp)?;
        state.serialize_field("phase", &self.phase)?;
        if !self.loop_ {
            state.serialize_field("loop", &self.loop_)?;
        }
        state.serialize_field("tracks", &self.tracks)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for MotionSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct MotionSpecWire {
            #[serde(default)]
            preset: Option<MotionPreset>,
            #[serde(default)]
            period_beats: Option<f64>,
            #[serde(default)]
            amp: Option<f64>,
            #[serde(default)]
            phase: Option<f64>,
            #[serde(default, rename = "loop")]
            loop_: Option<bool>,
            #[serde(default)]
            tracks: Option<Vec<MotionTrack>>,
            #[serde(default, rename = "mode")]
            legacy_mode: Option<LegacyMode>,
        }
        let wire = MotionSpecWire::deserialize(deserializer)?;
        let (preset, legacy_mode) = match (wire.preset, wire.legacy_mode) {
            (Some(preset), Some(mode)) => (preset, Some(mode)),
            (None, Some(mode)) => (mode.preset(), None),
            (Some(preset), None) => (preset, None),
            (None, None) => (MotionPreset::Off, None),
        };
        let period_beats = match wire.period_beats {
            Some(value) => value,
            None => default_period_beats(),
        };
        let amp = match wire.amp {
            Some(value) => value,
            None => default_amp(),
        };
        let phase = match wire.phase {
            Some(value) => value,
            None => 0.0,
        };
        let loop_ = match wire.loop_ {
            Some(value) => value,
            None => true,
        };
        let tracks = match wire.tracks {
            Some(tracks) => tracks,
            None => Vec::new(),
        };
        Ok(MotionSpec {
            preset,
            period_beats,
            amp,
            phase,
            loop_,
            tracks,
            legacy_mode,
        })
    }
}

impl MotionSpec {
    /// Build a spec from a legacy [`OscMotion`] document field.
    ///
    /// `Sway` → `Sway`, `Spin` → `SpinZ`, `Pulse` → `Pulse`, `Off` → `Off`, copying
    /// `period_beats`, `amp` and `phase`. The spec carries no custom tracks and keeps
    /// `loop` at its default (`true`); the legacy formulas stay bit-identical through
    /// [`transform_params`].
    pub fn from_legacy(motion: OscMotion) -> Self {
        let preset = match motion.mode {
            MotionMode::Sway => MotionPreset::Sway,
            MotionMode::Spin => MotionPreset::SpinZ,
            MotionMode::Pulse => MotionPreset::Pulse,
            MotionMode::Off => MotionPreset::Off,
        };
        Self {
            preset,
            period_beats: motion.period_beats,
            amp: motion.amp,
            phase: motion.phase,
            loop_: true,
            tracks: Vec::new(),
            legacy_mode: None,
        }
    }

    /// Whether this spec leaves every parameter alone (preset `Off` or a `Custom` spec
    /// with no tracks).
    pub fn is_off(&self) -> bool {
        self.resolved_tracks().is_empty()
    }

    /// The preset actually evaluated: a spec built from `legacy_mode` with the default
    /// `preset = Off` uses the legacy mode's mapped preset; `Custom` uses `self.tracks`.
    fn effective_preset(&self) -> MotionPreset {
        if self.preset == MotionPreset::Off {
            if let Some(legacy) = self.legacy_mode {
                return legacy.preset();
            }
        }
        self.preset
    }

    /// The tracks this spec evaluates (the spec's own for `Custom`, the preset bundle
    /// otherwise).
    fn resolved_tracks(&self) -> Vec<MotionTrack> {
        let preset = self.effective_preset();
        if preset == MotionPreset::Custom {
            self.tracks.clone()
        } else {
            preset_tracks(preset, self.amp, self.period_beats, self.phase)
        }
    }

    /// Check the motion's numbers and tracks; `who` prefixes every message, mirroring
    /// [`OscMotion::validate`] (`{who}: motion....`).
    pub fn validate(&self, who: &str) -> Result<(), String> {
        if let Some(legacy) = self.legacy_mode {
            if self.preset != MotionPreset::Off && self.preset != MotionPreset::Custom {
                return Err(format!(
                    "{who}: motion.preset {:?} conflicts with legacy motion.mode {:?}; \
                     use `preset` or `mode` alone",
                    self.preset, legacy
                ));
            }
        }
        if !self.period_beats.is_finite() {
            return Err(format!(
                "{who}: motion.period_beats must be finite, got {}",
                self.period_beats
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
        let tracks = self.resolved_tracks();
        if !tracks.is_empty() && self.period_beats <= 0.0 {
            return Err(format!(
                "{who}: motion.period_beats must be > 0 for preset {:?}, got {}",
                self.effective_preset(),
                self.period_beats
            ));
        }
        for track in &tracks {
            validate_track(who, track)?;
        }
        Ok(())
    }
}

fn validate_track(who: &str, track: &MotionTrack) -> Result<(), String> {
    if !track.target.starts_with("xform.") {
        return Err(format!(
            "{who}: motion.track target {:?} is not a transform parameter \
             (only xform.* targets are evaluated this wave)",
            track.target
        ));
    }
    if xform_index(&track.target).is_none() {
        return Err(format!(
            "{who}: motion.track target {:?} is not a known xform.* id",
            track.target
        ));
    }
    if !track.amount.is_finite() {
        return Err(format!(
            "{who}: motion.track {:?} amount must be finite, got {}",
            track.target, track.amount
        ));
    }
    if !track.offset.is_finite() {
        return Err(format!(
            "{who}: motion.track {:?} offset must be finite, got {}",
            track.target, track.offset
        ));
    }
    if !track.phase.is_finite() {
        return Err(format!(
            "{who}: motion.track {:?} phase must be finite, got {}",
            track.target, track.phase
        ));
    }
    if !track.period_beats.is_finite() {
        return Err(format!(
            "{who}: motion.track {:?} period_beats must be finite, got {}",
            track.target, track.period_beats
        ));
    }
    if track.period_beats <= 0.0 {
        return Err(format!(
            "{who}: motion.track {:?} period_beats must be > 0, got {}",
            track.target, track.period_beats
        ));
    }
    match &track.source {
        TrackSource::Lfo(lfo) => {
            for (field, value) in [
                ("rate_hz", lfo.rate_hz),
                ("depth", lfo.depth),
                ("offset", lfo.offset),
                ("phase", lfo.phase),
            ] {
                if !value.is_finite() {
                    return Err(format!(
                        "{who}: motion.track {:?} lfo.{field} must be finite, got {value}",
                        track.target
                    ));
                }
            }
        }
        TrackSource::Keyframes(_) => {}
        TrackSource::Envelope(envelope) => {
            for (field, value) in [
                ("attack_s", envelope.attack_s),
                ("decay_s", envelope.decay_s),
                ("amount", envelope.amount),
            ] {
                if !value.is_finite() {
                    return Err(format!(
                        "{who}: motion.track {:?} envelope.{field} must be finite, got {value}",
                        track.target
                    ));
                }
            }
            if let Some(t0) = envelope.t0 {
                if !t0.is_finite() {
                    return Err(format!(
                        "{who}: motion.track {:?} envelope.t0 must be finite, got {t0}",
                        track.target
                    ));
                }
            }
        }
    }
    Ok(())
}

fn sine_lfo() -> Lfo {
    Lfo {
        shape: LfoShape::Sine,
        rate_hz: 1.0,
        depth: 1.0,
        offset: 0.0,
        phase: 0.0,
    }
}

/// A saw LFO scaled into `[0, 1)`: `offset 0.5 + depth 0.5 * saw = frac(t)`.
fn ramp_lfo() -> Lfo {
    Lfo {
        shape: LfoShape::Saw,
        rate_hz: 1.0,
        depth: 0.5,
        offset: 0.5,
        phase: 0.0,
    }
}

fn track(
    target: &str,
    source: Lfo,
    amount: f64,
    period_beats: f64,
    phase: f64,
    mode: TrackMode,
) -> MotionTrack {
    MotionTrack {
        target: target.to_string(),
        source: TrackSource::Lfo(source),
        amount,
        offset: 0.0,
        period_beats,
        phase,
        mode,
    }
}

/// Expand a preset into its modulation tracks. `Custom` returns an empty list here — its
/// tracks live on [`MotionSpec::tracks`].
pub fn preset_tracks(
    preset: MotionPreset,
    amp: f64,
    period_beats: f64,
    phase: f64,
) -> Vec<MotionTrack> {
    let sine = sine_lfo();
    let ramp = ramp_lfo();
    match preset {
        MotionPreset::Off => Vec::new(),
        MotionPreset::Sway => vec![
            track(
                "xform.rz",
                sine,
                90.0 * amp,
                period_beats,
                phase,
                TrackMode::Add,
            ),
            track(
                "xform.ty",
                sine,
                0.18 * amp,
                period_beats,
                phase,
                TrackMode::Add,
            ),
            track(
                "xform.sy",
                sine,
                0.4 * amp,
                period_beats,
                phase,
                TrackMode::Add,
            ),
        ],
        MotionPreset::SpinX => vec![track(
            "xform.rx",
            ramp,
            360.0,
            period_beats,
            phase,
            TrackMode::Add,
        )],
        MotionPreset::SpinY => vec![track(
            "xform.ry",
            ramp,
            360.0,
            period_beats,
            phase,
            TrackMode::Add,
        )],
        MotionPreset::SpinZ => vec![track(
            "xform.rz",
            ramp,
            360.0,
            period_beats,
            phase,
            TrackMode::Add,
        )],
        MotionPreset::Tumble => vec![
            track("xform.rx", ramp, 360.0, period_beats, phase, TrackMode::Add),
            track(
                "xform.rz",
                ramp,
                360.0,
                period_beats,
                phase + 0.25,
                TrackMode::Add,
            ),
        ],
        MotionPreset::Orbit => vec![
            track("xform.tx", sine, 0.35, period_beats, phase, TrackMode::Add),
            track(
                "xform.ty",
                sine,
                0.35,
                period_beats,
                phase + 0.25,
                TrackMode::Add,
            ),
        ],
        MotionPreset::Bob => vec![track(
            "xform.ty",
            sine,
            0.18,
            period_beats,
            phase,
            TrackMode::Add,
        )],
        MotionPreset::Pulse => vec![
            track(
                "xform.sx",
                sine,
                0.4 * amp,
                period_beats,
                phase,
                TrackMode::Add,
            ),
            track(
                "xform.sy",
                sine,
                0.4 * amp,
                period_beats,
                phase,
                TrackMode::Add,
            ),
        ],
        MotionPreset::Roll => vec![track("xform.rz", ramp, 360.0, 4.0, phase, TrackMode::Add)],
        MotionPreset::FlipX => vec![track(
            "xform.sx",
            ramp,
            -2.0,
            period_beats,
            phase,
            TrackMode::Set,
        )],
        MotionPreset::FlipY => vec![track(
            "xform.sy",
            ramp,
            -2.0,
            period_beats,
            phase,
            TrackMode::Set,
        )],
        MotionPreset::Wobble => vec![
            track(
                "xform.rz",
                sine,
                90.0 * amp,
                period_beats / 2.0,
                phase,
                TrackMode::Add,
            ),
            track(
                "xform.rx",
                sine,
                45.0 * amp,
                period_beats / 3.0,
                phase,
                TrackMode::Add,
            ),
        ],
        MotionPreset::Custom => Vec::new(),
    }
}

/// Evaluate every track at `local_beat`, in track order. Each tuple is
/// `(target, value, mode)` where `value = offset + amount * source(position)` and
/// `position = local_beat / period_beats + phase`.
///
/// Degenerate numbers stay total: a non-finite/non-positive track period falls back to 1,
/// a non-finite beat to 0, and a non-finite phase to 0. Validation rejects those before a
/// project plays.
pub fn eval_tracks(tracks: &[MotionTrack], local_beat: f64) -> Vec<(String, f64, TrackMode)> {
    tracks
        .iter()
        .map(|track| {
            let period = if track.period_beats.is_finite() && track.period_beats > 0.0 {
                track.period_beats
            } else {
                1.0
            };
            let beat = if local_beat.is_finite() {
                local_beat
            } else {
                0.0
            };
            let phase = if track.phase.is_finite() {
                track.phase
            } else {
                0.0
            };
            let position = beat / period + phase;
            let source = match &track.source {
                TrackSource::Lfo(lfo) => lfo.at(position),
                TrackSource::Keyframes(keyframes) => keyframes.at(position),
                TrackSource::Envelope(envelope) => envelope.at(position),
            };
            let value = track.offset + track.amount * source;
            (track.target.clone(), value, track.mode)
        })
        .collect()
}

/// The transform module parameter index for a registry `xform.*` id, resolved through the
/// `targets` table (`crate::targets::target_for`) on a synthetic transform node — never a
/// hard-coded index or a re-typed alias list.
pub fn xform_index(id: &str) -> Option<usize> {
    use owb_graph::{Graph, Node};
    let mut graph = Graph::new();
    graph.add_node(Node::new("xform", "transform"));
    match crate::targets::target_for(&graph, id) {
        Some(crate::targets::ParamTarget::Node { index, .. }) => Some(index),
        _ => None,
    }
}

fn legacy_motion(mode: MotionMode, spec: &MotionSpec) -> OscMotion {
    OscMotion {
        mode,
        period_beats: spec.period_beats,
        amp: spec.amp,
        phase: spec.phase,
    }
}

/// The 12-parameter transform vector after `spec` at `local_beat`.
///
/// `base` is padded/truncated to the 12 slots of the transform module (defaults
/// `0, 0, 0, 1, 1, 0, 0, 0, 1, 0, 0, 0`), then each track's value is applied at the slot
/// resolved from `targets`: `Add` adds it to the base value, `Set` replaces it.
///
/// Legacy equivalence: `Off` returns `base` unchanged; `Sway`, `SpinZ` and `Pulse` (and a
/// spec carrying `legacy_mode`) delegate to [`OscMotion::transform_params`] so they match
/// the legacy formulas bit-for-bit. `Custom` applies `spec.tracks`.
pub fn transform_params(spec: &MotionSpec, base: &[f64], local_beat: f64) -> Vec<f64> {
    if let Some(legacy) = spec.legacy_mode {
        if spec.preset == MotionPreset::Off {
            let motion = OscMotion {
                mode: legacy.motion_mode(),
                period_beats: spec.period_beats,
                amp: spec.amp,
                phase: spec.phase,
            };
            return motion.transform_params(base, local_beat);
        }
    }
    match spec.preset {
        MotionPreset::Off => return base.to_vec(),
        MotionPreset::Sway => {
            return legacy_motion(MotionMode::Sway, spec).transform_params(base, local_beat);
        }
        MotionPreset::SpinZ => {
            return legacy_motion(MotionMode::Spin, spec).transform_params(base, local_beat);
        }
        MotionPreset::Pulse => {
            return legacy_motion(MotionMode::Pulse, spec).transform_params(base, local_beat);
        }
        _ => {}
    }

    const DEFAULTS: [f64; 12] = [0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0];
    let mut params = DEFAULTS;
    let copy = base.len().min(params.len());
    params[..copy].copy_from_slice(&base[..copy]);

    let tracks = spec.resolved_tracks();
    for (target, value, mode) in eval_tracks(&tracks, local_beat) {
        let Some(index) = xform_index(&target) else {
            continue;
        };
        if index >= params.len() {
            continue;
        }
        match mode {
            TrackMode::Add => params[index] += value,
            TrackMode::Set => params[index] = value,
        }
    }
    params.to_vec()
}

/// Registry ids of the transform module's parameters, in the module descriptor's slot
/// order (`tx, ty, rot_deg, sx, sy, tz, rx, ry, sz, sh_xy, sh_xz, sh_yz`). The slot of each
/// id is always resolved through [`xform_index`] (`crate::targets::target_for`), never used
/// as a raw index.
const XFORM_REGISTRY_IDS: [&str; 12] = [
    "xform.tx",
    "xform.ty",
    "xform.rz",
    "xform.sx",
    "xform.sy",
    "xform.tz",
    "xform.rx",
    "xform.ry",
    "xform.sz",
    "xform.sh_xy",
    "xform.sh_xz",
    "xform.sh_yz",
];

/// The per-target writes `spec` produces at `local_beat`, as `(registry_id, value, mode)`.
///
/// Every transform slot gets its final absolute value from [`transform_params`] with
/// [`TrackMode::Set`]: legacy `sway` / `spin_z` / `pulse` therefore carry the legacy
/// formula's bit-identical values, and `Off` emits the base values so a frame with motion
/// off restores a transform a previous moving frame changed. Any track whose target is not
/// a transform parameter is passed through with its evaluated `(value, mode)` so the engine
/// can resolve it through `crate::targets::target_for` (and skip `motion.*` ids) instead of
/// dropping it here.
pub fn parameter_writes(
    spec: &MotionSpec,
    base: &[f64],
    local_beat: f64,
) -> Vec<(String, f64, TrackMode)> {
    let final_params = transform_params(spec, base, local_beat);
    let mut writes: Vec<(String, f64, TrackMode)> = Vec::with_capacity(XFORM_REGISTRY_IDS.len());
    for id in XFORM_REGISTRY_IDS {
        let Some(index) = xform_index(id) else {
            continue;
        };
        let Some(&value) = final_params.get(index) else {
            continue;
        };
        writes.push((id.to_string(), value, TrackMode::Set));
    }
    let legacy = (spec.preset == MotionPreset::Off && spec.legacy_mode.is_some())
        || matches!(
            spec.preset,
            MotionPreset::Sway | MotionPreset::SpinZ | MotionPreset::Pulse
        );
    if !legacy {
        for (target, value, mode) in eval_tracks(&spec.resolved_tracks(), local_beat) {
            if xform_index(&target).is_none() {
                writes.push((target, value, mode));
            }
        }
    }
    writes
}

// ------------------------------------------------------------------ serde helpers

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum LfoShapeWire {
    #[default]
    Sine,
    Triangle,
    Square,
    Saw,
}

impl From<LfoShape> for LfoShapeWire {
    fn from(shape: LfoShape) -> Self {
        match shape {
            LfoShape::Sine => LfoShapeWire::Sine,
            LfoShape::Triangle => LfoShapeWire::Triangle,
            LfoShape::Square => LfoShapeWire::Square,
            LfoShape::Saw => LfoShapeWire::Saw,
        }
    }
}

impl From<LfoShapeWire> for LfoShape {
    fn from(shape: LfoShapeWire) -> Self {
        match shape {
            LfoShapeWire::Sine => LfoShape::Sine,
            LfoShapeWire::Triangle => LfoShape::Triangle,
            LfoShapeWire::Square => LfoShape::Square,
            LfoShapeWire::Saw => LfoShape::Saw,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum EaseWire {
    #[default]
    Linear,
    Smooth,
    Hold,
}

impl From<Ease> for EaseWire {
    fn from(ease: Ease) -> Self {
        match ease {
            Ease::Linear => EaseWire::Linear,
            Ease::Smooth => EaseWire::Smooth,
            Ease::Hold => EaseWire::Hold,
        }
    }
}

impl From<EaseWire> for Ease {
    fn from(ease: EaseWire) -> Self {
        match ease {
            EaseWire::Linear => Ease::Linear,
            EaseWire::Smooth => Ease::Smooth,
            EaseWire::Hold => Ease::Hold,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct KeyframeWire {
    t: f64,
    value: f64,
    #[serde(default)]
    ease: EaseWire,
}

#[derive(Debug, Serialize)]
struct LfoWireOut {
    kind: &'static str,
    shape: LfoShapeWire,
    rate_hz: f64,
    depth: f64,
    offset: f64,
    phase: f64,
}

#[derive(Debug, Serialize)]
struct KeyframesWireOut {
    kind: &'static str,
    points: Vec<KeyframeWire>,
}

#[derive(Debug, Serialize)]
struct EnvelopeWireOut {
    kind: &'static str,
    attack_s: f64,
    decay_s: f64,
    amount: f64,
    t0: Option<f64>,
}

fn default_lfo_shape_wire() -> LfoShapeWire {
    LfoShapeWire::Sine
}

fn default_rate_hz() -> f64 {
    1.0
}

fn default_depth() -> f64 {
    1.0
}

fn default_envelope_amount() -> f64 {
    1.0
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum TrackSourceWire {
    Lfo {
        #[serde(default = "default_lfo_shape_wire")]
        shape: LfoShapeWire,
        #[serde(default = "default_rate_hz")]
        rate_hz: f64,
        #[serde(default = "default_depth")]
        depth: f64,
        #[serde(default)]
        offset: f64,
        #[serde(default)]
        phase: f64,
    },
    Keyframes {
        #[serde(default)]
        points: Vec<KeyframeWire>,
    },
    Envelope {
        #[serde(default)]
        attack_s: f64,
        #[serde(default)]
        decay_s: f64,
        #[serde(default = "default_envelope_amount")]
        amount: f64,
        #[serde(default)]
        t0: Option<f64>,
    },
}

impl Serialize for TrackSource {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            TrackSource::Lfo(lfo) => LfoWireOut {
                kind: "lfo",
                shape: lfo.shape.into(),
                rate_hz: lfo.rate_hz,
                depth: lfo.depth,
                offset: lfo.offset,
                phase: lfo.phase,
            }
            .serialize(serializer),
            TrackSource::Keyframes(keyframes) => KeyframesWireOut {
                kind: "keyframes",
                points: keyframes
                    .points()
                    .iter()
                    .map(|point| KeyframeWire {
                        t: point.t,
                        value: point.value,
                        ease: point.ease.into(),
                    })
                    .collect(),
            }
            .serialize(serializer),
            TrackSource::Envelope(envelope) => EnvelopeWireOut {
                kind: "envelope",
                attack_s: envelope.attack_s,
                decay_s: envelope.decay_s,
                amount: envelope.amount,
                t0: envelope.t0,
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for TrackSource {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = TrackSourceWire::deserialize(deserializer)?;
        match wire {
            TrackSourceWire::Lfo {
                shape,
                rate_hz,
                depth,
                offset,
                phase,
            } => Ok(TrackSource::Lfo(Lfo {
                shape: shape.into(),
                rate_hz,
                depth,
                offset,
                phase,
            })),
            TrackSourceWire::Keyframes { points } => {
                let points = points
                    .into_iter()
                    .map(|point| Keyframe {
                        t: point.t,
                        value: point.value,
                        ease: point.ease.into(),
                    })
                    .collect();
                Ok(TrackSource::Keyframes(Keyframes::new(points)))
            }
            TrackSourceWire::Envelope {
                attack_s,
                decay_s,
                amount,
                t0,
            } => Ok(TrackSource::Envelope(Envelope {
                attack_s,
                decay_s,
                amount,
                t0,
            })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f64 = 1e-12;

    fn base_identity() -> Vec<f64> {
        vec![0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]
    }

    #[test]
    fn motion_preset_table_matches_legacy_transform_params() {
        let base = base_identity();
        let cases = [
            (
                MotionMode::Sway,
                MotionPreset::Sway,
                LegacyMode::Sway,
                "sway",
            ),
            (
                MotionMode::Spin,
                MotionPreset::SpinZ,
                LegacyMode::Spin,
                "spin",
            ),
            (
                MotionMode::Pulse,
                MotionPreset::Pulse,
                LegacyMode::Pulse,
                "pulse",
            ),
            (MotionMode::Off, MotionPreset::Off, LegacyMode::Off, "off"),
        ];
        for (mode, preset, legacy_mode, name) in cases {
            let legacy = OscMotion {
                mode,
                period_beats: 2.0,
                amp: 0.1,
                phase: 0.0,
            };
            let canonical = MotionSpec {
                preset,
                period_beats: 2.0,
                amp: 0.1,
                phase: 0.0,
                ..Default::default()
            };
            let built_from_legacy = MotionSpec {
                preset: MotionPreset::Off,
                period_beats: 2.0,
                amp: 0.1,
                phase: 0.0,
                legacy_mode: Some(legacy_mode),
                ..Default::default()
            };
            for beat in [0.0, 0.5, 1.0, 1.7] {
                let expected = legacy.transform_params(&base, beat);
                for (label, spec) in [
                    ("canonical", &canonical),
                    ("legacy_mode", &built_from_legacy),
                ] {
                    let got = transform_params(spec, &base, beat);
                    assert_eq!(
                        got.len(),
                        expected.len(),
                        "{name}/{label}: parameter count at beat {beat}"
                    );
                    for (i, (a, b)) in got.iter().zip(&expected).enumerate() {
                        assert_eq!(
                            a.to_bits(),
                            b.to_bits(),
                            "{name}/{label} beat {beat} slot {i}: {a} vs {b}"
                        );
                    }
                }
            }
        }

        // Off returns the base unchanged, whatever the beat.
        let off = MotionSpec::default();
        assert_eq!(transform_params(&off, &base, 0.0), base);
        assert_eq!(transform_params(&off, &base, 123.456), base);
    }

    #[test]
    fn motion_spin_x_is_edge_on_at_half_period() {
        // spin_x rotates a full turn about X per period; at beat = period/2 the rotation is
        // 180 degrees — the flat frame is edge-on (its projection collapses to a line).
        let spec = MotionSpec {
            preset: MotionPreset::SpinX,
            period_beats: 2.0,
            amp: 0.1,
            phase: 0.0,
            ..Default::default()
        };
        let tracks = preset_tracks(MotionPreset::SpinX, spec.amp, spec.period_beats, spec.phase);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].target, "xform.rx");
        assert_eq!(tracks[0].amount, 360.0);
        assert_eq!(tracks[0].mode, TrackMode::Add);

        let at_zero = eval_tracks(&tracks, 0.0);
        assert_eq!(at_zero.len(), 1);
        assert!(
            at_zero[0].1.abs() <= EPS,
            "spin_x at 0 is 0, got {}",
            at_zero[0].1
        );

        let at_half = eval_tracks(&tracks, spec.period_beats / 2.0);
        assert_eq!(at_half.len(), 1);
        assert!(
            (at_half[0].1 - 180.0).abs() <= EPS,
            "spin_x at half period must be 180 degrees, got {}",
            at_half[0].1
        );

        let base = base_identity();
        let rx = xform_index("xform.rx").expect("xform.rx resolves through the targets table");
        let zero = transform_params(&spec, &base, 0.0);
        let half = transform_params(&spec, &base, spec.period_beats / 2.0);
        assert!(zero[rx].abs() <= EPS, "rx at 0: {}", zero[rx]);
        assert!(
            (half[rx] - 180.0).abs() <= EPS,
            "rx at half period: {}",
            half[rx]
        );
        assert_eq!(rx, 6, "transform module slot for rx");
    }

    #[test]
    fn motion_spec_from_legacy_maps_the_four_modes() {
        let cases = [
            (MotionMode::Sway, MotionPreset::Sway, "sway"),
            (MotionMode::Spin, MotionPreset::SpinZ, "spin"),
            (MotionMode::Pulse, MotionPreset::Pulse, "pulse"),
            (MotionMode::Off, MotionPreset::Off, "off"),
        ];
        for (mode, preset, name) in cases {
            let legacy = OscMotion {
                mode,
                period_beats: 3.5,
                amp: 0.4,
                phase: 0.25,
            };
            let spec = MotionSpec::from_legacy(legacy);
            assert_eq!(spec.preset, preset, "{name}: preset");
            assert_eq!(spec.period_beats, 3.5, "{name}: period_beats");
            assert_eq!(spec.amp, 0.4, "{name}: amp");
            assert_eq!(spec.phase, 0.25, "{name}: phase");
            assert!(spec.tracks.is_empty(), "{name}: no custom tracks");
            assert!(spec.loop_, "{name}: loop defaults to true");
            assert!(spec.legacy_mode.is_none(), "{name}: canonical preset only");
        }
        assert!(MotionSpec::from_legacy(OscMotion::off()).is_off());
        assert!(!MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 2.0,
            amp: 0.1,
            phase: 0.0,
        })
        .is_off());
    }

    #[test]
    fn motion_custom_tracks_evaluate_in_order_and_validate() {
        let first = MotionTrack {
            target: "xform.rx".into(),
            source: TrackSource::Lfo(sine_lfo()),
            amount: 10.0,
            offset: 0.0,
            period_beats: 4.0,
            phase: 0.0,
            mode: TrackMode::Add,
        };
        let keyframes = Keyframes::new(vec![
            Keyframe {
                t: 0.0,
                value: 0.0,
                ease: Ease::Linear,
            },
            Keyframe {
                t: 2.0,
                value: 1.0,
                ease: Ease::Linear,
            },
        ]);
        let second = MotionTrack {
            target: "xform.ty".into(),
            source: TrackSource::Keyframes(keyframes),
            amount: 2.0,
            offset: 0.5,
            period_beats: 2.0,
            phase: 0.0,
            mode: TrackMode::Add,
        };
        let spec = MotionSpec {
            preset: MotionPreset::Custom,
            period_beats: 2.0,
            amp: 0.1,
            phase: 0.0,
            loop_: true,
            tracks: vec![first, second],
            legacy_mode: None,
        };

        // LFO at 3 / 4 = 0.75 cycles: sin(3*pi/2) = -1 -> -10.
        // Keyframes at 3 / 2 = 1.5: 0 at 0, 1 at 2 -> 0.75 -> 0.5 + 2*0.75 = 2.0.
        let out = eval_tracks(&spec.tracks, 3.0);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0, "xform.rx");
        assert_eq!(out[0].2, TrackMode::Add);
        assert!(
            (out[0].1 - (-10.0)).abs() <= 1e-9,
            "first track: {}",
            out[0].1
        );
        assert_eq!(out[1].0, "xform.ty");
        assert_eq!(out[1].2, TrackMode::Add);
        assert!((out[1].1 - 2.0).abs() <= EPS, "second track: {}", out[1].1);

        assert!(spec.validate("oscillation \"custom\"").is_ok());

        let base = base_identity();
        let params = transform_params(&spec, &base, 3.0);
        let rx = xform_index("xform.rx").expect("xform.rx resolves");
        let ty = xform_index("xform.ty").expect("xform.ty resolves");
        assert!((params[rx] - (-10.0)).abs() <= 1e-9);
        assert!((params[ty] - 2.0).abs() <= EPS);

        // Unknown xform.* id.
        let mut bad = spec.clone();
        bad.tracks[0].target = "xform.bogus".into();
        let err = bad.validate("who").expect_err("unknown id must fail");
        assert!(err.starts_with("who: motion."), "{err}");
        assert!(err.contains("xform.bogus"), "{err}");

        // Non-finite numbers (track amount, and an LFO field).
        let mut bad = spec.clone();
        bad.tracks[0].amount = f64::NAN;
        let err = bad
            .validate("who")
            .expect_err("non-finite amount must fail");
        assert!(err.starts_with("who: motion."), "{err}");
        assert!(err.contains("amount"), "{err}");

        let mut bad = spec.clone();
        bad.tracks[0].source = TrackSource::Lfo(Lfo {
            rate_hz: f64::INFINITY,
            ..sine_lfo()
        });
        let err = bad.validate("who").expect_err("non-finite lfo must fail");
        assert!(err.starts_with("who: motion."), "{err}");
        assert!(err.contains("rate_hz"), "{err}");

        // Track period <= 0.
        let mut bad = spec.clone();
        bad.tracks[0].period_beats = 0.0;
        let err = bad
            .validate("who")
            .expect_err("zero track period must fail");
        assert!(err.starts_with("who: motion."), "{err}");
        assert!(err.contains("period_beats"), "{err}");

        // Spec period <= 0 when any track exists.
        let mut bad = spec.clone();
        bad.period_beats = 0.0;
        let err = bad
            .validate("who")
            .expect_err("zero preset period must fail");
        assert!(err.starts_with("who: motion."), "{err}");
        assert!(err.contains("period_beats"), "{err}");

        // Non-xform target in custom is rejected and names the id.
        let mut bad = spec.clone();
        bad.tracks[0].target = "warp.amount".into();
        let err = bad.validate("who").expect_err("non-xform target must fail");
        assert!(err.starts_with("who: motion."), "{err}");
        assert!(err.contains("warp.amount"), "{err}");

        // Empty custom tracks is valid (= no motion).
        let empty = MotionSpec {
            preset: MotionPreset::Custom,
            tracks: Vec::new(),
            ..Default::default()
        };
        assert!(empty.validate("who").is_ok());
        assert!(transform_params(&empty, &base, 5.0) == base);
    }

    #[test]
    fn motion_preset_serde_round_trips_and_reads_legacy_documents() {
        let preset_spec = MotionSpec {
            preset: MotionPreset::Wobble,
            period_beats: 3.0,
            amp: 0.2,
            phase: 0.25,
            loop_: false,
            tracks: Vec::new(),
            legacy_mode: None,
        };
        let json = serde_json::to_string(&preset_spec).expect("preset spec serialises");
        assert!(json.contains("\"preset\":\"wobble\""), "{json}");
        assert!(json.contains("\"loop\":false"), "{json}");
        assert!(
            !json.contains("\"mode\""),
            "legacy mode must not be written: {json}"
        );
        let back: MotionSpec = serde_json::from_str(&json).expect("preset spec parses");
        assert_eq!(back, preset_spec);

        let custom_spec = MotionSpec {
            preset: MotionPreset::Custom,
            period_beats: 2.0,
            amp: 0.1,
            phase: 0.0,
            loop_: true,
            tracks: vec![
                MotionTrack {
                    target: "xform.rx".into(),
                    source: TrackSource::Lfo(sine_lfo()),
                    amount: 12.0,
                    offset: 0.5,
                    period_beats: 2.0,
                    phase: 0.1,
                    mode: TrackMode::Add,
                },
                MotionTrack {
                    target: "xform.ty".into(),
                    source: TrackSource::Envelope(Envelope::new(0.1, 0.2, 1.0)),
                    amount: 0.3,
                    offset: 0.0,
                    period_beats: 4.0,
                    phase: 0.0,
                    mode: TrackMode::Set,
                },
            ],
            legacy_mode: None,
        };
        let json = serde_json::to_string(&custom_spec).expect("custom spec serialises");
        let back: MotionSpec = serde_json::from_str(&json).expect("custom spec parses");
        assert_eq!(back, custom_spec);

        // Legacy `mode` documents map to the canonical preset.
        let sway: MotionSpec = serde_json::from_str(r#"{"mode":"sway"}"#).expect("sway parses");
        assert_eq!(sway.preset, MotionPreset::Sway);
        assert!(sway.legacy_mode.is_none());
        let spin: MotionSpec = serde_json::from_str(r#"{"mode":"spin"}"#).expect("spin parses");
        assert_eq!(spin.preset, MotionPreset::SpinZ);
        assert!(spin.legacy_mode.is_none());
        assert!(spin.validate("who").is_ok());
        assert_eq!(
            spin.period_beats, 2.0,
            "legacy documents still take the documented defaults"
        );
        let pulse: MotionSpec = serde_json::from_str(r#"{"mode":"pulse"}"#).expect("pulse parses");
        assert_eq!(pulse.preset, MotionPreset::Pulse);
        let off: MotionSpec = serde_json::from_str(r#"{"mode":"off"}"#).expect("off parses");
        assert_eq!(off.preset, MotionPreset::Off);

        // Serialising a legacy-read document writes `preset` and never `mode`.
        let json = serde_json::to_string(&spin).expect("spin serialises");
        assert!(json.contains("\"preset\":\"spin_z\""), "{json}");
        assert!(!json.contains("\"mode\""), "{json}");

        // Both fields present with a non-Off/Custom preset is a conflict.
        let conflict: MotionSpec = serde_json::from_str(r#"{"preset":"sway","mode":"spin"}"#)
            .expect("the conflicting document deserialises");
        let err = conflict
            .validate("oscillation \"x\"")
            .expect_err("conflict must fail");
        assert!(err.contains("conflict"), "{err}");
        assert!(err.contains("motion."), "{err}");
        assert!(err.contains("mode"), "{err}");

        // Empty document takes the defaults (preset Off, loop true).
        let empty: MotionSpec = serde_json::from_str("{}").expect("empty object parses");
        assert_eq!(empty, MotionSpec::default());
    }

    #[test]
    fn motion_preset_period_and_phase_scale_with_the_spec() {
        let default = MotionSpec::default();
        assert_eq!(default.preset, MotionPreset::Off);
        assert_eq!(default.period_beats, 2.0);
        assert_eq!(default.amp, 0.10);
        assert_eq!(default.phase, 0.0);
        assert!(default.loop_);
        assert!(default.tracks.is_empty());
        assert!(default.legacy_mode.is_none());
        assert!(default.validate("who").is_ok());

        // Bob: the track carries the spec's period and phase.
        let tracks_a = preset_tracks(MotionPreset::Bob, 0.1, 2.0, 0.0);
        let tracks_b = preset_tracks(MotionPreset::Bob, 0.1, 4.0, 0.0);
        let tracks_c = preset_tracks(MotionPreset::Bob, 0.1, 2.0, 0.25);
        assert_eq!(tracks_a[0].period_beats, 2.0);
        assert_eq!(tracks_b[0].period_beats, 4.0);
        assert_eq!(tracks_c[0].phase, 0.25);
        let a = eval_tracks(&tracks_a, 0.5);
        let b = eval_tracks(&tracks_b, 0.5);
        let c = eval_tracks(&tracks_c, 0.0);
        let expected_a = 0.18 * (std::f64::consts::TAU * 0.25).sin();
        let expected_b = 0.18 * (std::f64::consts::TAU * (0.5 / 4.0)).sin();
        assert!((a[0].1 - expected_a).abs() <= EPS, "a: {}", a[0].1);
        assert!((b[0].1 - expected_b).abs() <= EPS, "b: {}", b[0].1);
        assert_ne!(a[0].1, b[0].1, "a different period moves the value");
        assert!(
            (c[0].1 - expected_a).abs() <= EPS,
            "phase 0.25 moves the quarter-cycle peak to beat 0: {}",
            c[0].1
        );

        // Sway: amp scales the rotation, phase shifts it and period stretches it.
        let sway_lo = MotionSpec {
            preset: MotionPreset::Sway,
            amp: 0.1,
            period_beats: 2.0,
            phase: 0.0,
            ..Default::default()
        };
        let sway_hi = MotionSpec {
            amp: 0.2,
            ..sway_lo.clone()
        };
        let base = base_identity();
        let rz = xform_index("xform.rz").expect("xform.rz resolves");
        let lo = transform_params(&sway_lo, &base, 0.5);
        let hi = transform_params(&sway_hi, &base, 0.5);
        let expected_lo = 90.0 * 0.1 * (std::f64::consts::TAU * 0.25).sin();
        assert!((lo[rz] - expected_lo).abs() <= EPS, "lo: {}", lo[rz]);
        assert!((hi[rz] - 2.0 * expected_lo).abs() <= EPS, "hi: {}", hi[rz]);

        let sway_phase = MotionSpec {
            phase: 0.25,
            ..sway_lo.clone()
        };
        let at_zero = transform_params(&sway_phase, &base, 0.0);
        assert!(
            (at_zero[rz] - expected_lo).abs() <= EPS,
            "phase shift: {}",
            at_zero[rz]
        );

        let sway_long = MotionSpec {
            period_beats: 4.0,
            ..sway_lo.clone()
        };
        let stretched = transform_params(&sway_long, &base, 0.5);
        let expected_long = 90.0 * 0.1 * (std::f64::consts::TAU * (0.5 / 4.0)).sin();
        assert!(
            (stretched[rz] - expected_long).abs() <= EPS,
            "long: {}",
            stretched[rz]
        );
        assert_ne!(lo[rz], stretched[rz]);

        // Wobble: two oscillators at period/2 and period/3.
        let wobble = preset_tracks(MotionPreset::Wobble, 0.1, 6.0, 0.0);
        assert_eq!(wobble.len(), 2);
        assert_eq!(wobble[0].target, "xform.rz");
        assert_eq!(wobble[0].period_beats, 3.0);
        assert_eq!(wobble[1].target, "xform.rx");
        assert_eq!(wobble[1].period_beats, 2.0);

        // Roll: one period is four beats regardless of the spec period.
        let roll = preset_tracks(MotionPreset::Roll, 0.1, 2.0, 0.0);
        assert_eq!(roll[0].period_beats, 4.0);
    }
}
