//! MIDI in → scan-loop rate and gate.
//!
//! Pure logic with no host dependency: [`MidiState`] turns MIDI note on/off, velocity, pitch
//! bend and CCs into the instrument's scan-loop rate (`docs/live-design.md` §5.1), gate (§5.2)
//! and deflection gain. [`rate_hz`] is the note→rate formula:
//!
//! ```text
//! rate_hz = 440 * 2^((note - 69) / 12) * 2^(bend_semitones / 12)   clamped to 20..=2000 Hz
//! bend_semitones = (value_01 - 0.5) * 2 * bend_range_semitones
//! ```
//!
//! Decisions applied here (`docs/live-design.md` §12):
//!
//! - **D1** — free rate by default: [`MidiState::sync_to_display`] starts `false`; the field is
//! carried in [`MidiOut`] so the voice engine can read it later.
//! - **D2** — the gate closes on note-off of the sounding note (or `Choke`, or CC64 released
//! with no key held), which silences the voice; holding a note freezes the figure on that
//! pitch.
//! - **D3** — mono legato first: a second note-on while held retargets the rate without
//! dropping the gate. Polyphony (N additive voices) is a later follow-up.
//!
//! CC mapping:
//!
//! - **CC 1 (mod wheel)** — a bend-ish upward pitch trim, linear from 0 at rest to
//! [`MOD_TRIM_SEMITONES`] (+2 semitones) at full wheel, added to the pitch-bend offset.
//! - **CC 64 (sustain)** — hold: `>= 0.5` keeps the gate open after note-off until the pedal
//! is released (when no key is held).
//! - **CC 120 / CC 123** — all sound off / all notes off: gate and key state cleared.
//!
//! The velocity → deflection gain curve is **linear**:
//! `clamp(velocity, 0, 1) * velocity_sensitivity * keytrack`, clamped into `0..=1`, then
//! scaled by `deflection_scale` (`inst.deflection`, `0..=2`) and clamped into `0..=2`.

/// Lowest scan-loop rate, Hz (a note below the clamp lands here).
pub const RATE_MIN_HZ: f64 = 20.0;
/// Highest scan-loop rate, Hz (a note above the clamp lands here).
pub const RATE_MAX_HZ: f64 = 2000.0;

/// Note used before any note-on: A4 (MIDI 69, 440 Hz at centre bend).
pub const DEFAULT_NOTE: u8 = 69;
/// Default pitch bend range: ±2 semitones at full swing.
pub const DEFAULT_BEND_RANGE_SEMITONES: f64 = 2.0;
/// CC1 (mod wheel) pitch trim at full wheel, in semitones (linear from 0 at rest).
pub const MOD_TRIM_SEMITONES: f64 = 2.0;

/// CC number for the mod wheel (bend-ish pitch trim).
const MOD_WHEEL_CC: u8 = 1;
/// CC number for the sustain pedal (hold).
const SUSTAIN_CC: u8 = 64;
/// CC number for all sound off.
const ALL_SOUND_OFF_CC: u8 = 120;
/// CC number for all notes off.
const ALL_NOTES_OFF_CC: u8 = 123;
/// CC64 at or above this value is pedal-down.
const SUSTAIN_THRESHOLD: f32 = 0.5;
/// Glide snaps to the target once within this relative tolerance (keeps the state exact,
/// deterministic and monotone at the end of a glide).
const GLIDE_SNAP_REL: f64 = 1e-9;
/// Upper bound of the `inst.deflection` scale (`owb_params::table` registry max).
pub const MAX_DEFLECTION_SCALE: f64 = 2.0;

/// The note→scan-rate formula, clamped into [`RATE_MIN_HZ`]`..=`[`RATE_MAX_HZ`].
///
/// `rate_hz(note, bend_semitones) = 440 * 2^((note - 69) / 12) * 2^(bend_semitones / 12)`.
/// A non-finite bend offset is treated as 0 (no bend) so the result is always finite.
pub fn rate_hz(note: u8, bend_semitones: f64) -> f64 {
    let bend = if bend_semitones.is_finite() {
        bend_semitones
    } else {
        0.0
    };
    let hz = 440.0 * 2f64.powf((note as f64 - 69.0) / 12.0) * 2f64.powf(bend / 12.0);
    hz.clamp(RATE_MIN_HZ, RATE_MAX_HZ)
}

/// Normalised pitch bend (`0..=1`, `0.5` = centre) → semitones.
///
/// `(value_01 - 0.5) * 2 * range_semitones`; values are clamped into `0..=1` and a non-finite
/// value is treated as centre (`0.5`). A negative range is treated as zero.
pub fn bend_semitones(value_01: f32, range_semitones: f64) -> f64 {
    let value = if value_01.is_finite() {
        value_01.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let range = if range_semitones.is_finite() {
        range_semitones.max(0.0)
    } else {
        DEFAULT_BEND_RANGE_SEMITONES
    };
    (value as f64 - 0.5) * 2.0 * range
}

/// The result of advancing or querying [`MidiState`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MidiOut {
    /// Note held (D2: hold freezes, note-off → silence).
    pub gate: bool,
    /// Current (glide-followed) rate, Hz.
    pub rate_hz: f64,
    /// The note's rate before glide smoothing, Hz.
    pub target_rate_hz: f64,
    /// Velocity → deflection gain scale, `0..=1` before `inst.deflection`, `0..=2` after.
    pub deflection_gain: f64,
    /// D1: free-rate default (`false`) with a switch.
    pub sync_to_display: bool,
}

/// MIDI state for one mono legato voice: last note, gate, velocity, bend, CC cache and glide.
///
/// Construct with [`MidiState::new`], feed it events with [`note_on`](MidiState::note_on),
/// [`note_off`](MidiState::note_off), [`choke`](MidiState::choke),
/// [`pitch_bend`](MidiState::pitch_bend) and [`cc`](MidiState::cc), then call
/// [`advance`](MidiState::advance) once per audio block.
#[derive(Debug, Clone)]
pub struct MidiState {
    /// The sounding note (mono: the most recent note-on; 69 before any note).
    last_note: u8,
    /// Gate: `true` while the note is sounding (key held or sustain pedal down).
    gate: bool,
    /// `true` while a key is physically held (needed to resolve sustain release).
    key_down: bool,
    /// Last note-on velocity, clamped into `0..=1`.
    velocity: f32,
    /// Raw pitch bend value, `0..=1`, `0.5` = centre.
    bend_01: f32,
    /// Last value of every MIDI CC, indexed by CC number (starts at 0).
    cc_values: [f32; 128],
    /// Current glide-followed rate, Hz.
    rate_hz: f64,
    /// Target rate of the current note (note + bend + mod trim), Hz.
    target_rate_hz: f64,

    /// Pitch bend range in semitones at full swing. Default `2.0` (±2 semitones).
    pub bend_range_semitones: f64,
    /// Velocity → deflection gain multiplier (linear curve, clamped to `0..=1`). Default `1.0`.
    pub velocity_sensitivity: f64,
    /// `inst.keytrack` velocity → gain keytrack scale, clamped to `0..=1`. Default `1.0`
    /// (leaves the linear velocity curve unchanged); `0.0` removes the velocity dependence.
    pub keytrack: f64,
    /// `inst.deflection` scale applied to the velocity → deflection gain, clamped to
    /// `0..=[MAX_DEFLECTION_SCALE]`. Default `1.0`.
    pub deflection_scale: f64,
    /// Glide time constant in milliseconds; `0` (or negative) jumps immediately. Default `0.0`.
    pub glide_ms: f64,
    /// Mono legato: a second note-on while held retargets the rate without dropping the gate
    /// (and glides if `glide_ms > 0`). When `false`, a note-on jumps the rate immediately.
    /// Default `true`; polyphony is documented as a later follow-up (D3).
    pub legato: bool,
    /// D1: `false` = free rate (default), `true` = frame-locked "sync to display". Carried
    /// through [`MidiState::out`] for the voice engine to read later.
    pub sync_to_display: bool,
}

impl Default for MidiState {
    fn default() -> Self {
        Self::new()
    }
}

impl MidiState {
    /// Fresh state: no note held (gate closed), A4/440 Hz target, centre bend, no CC values,
    /// no glide, mono legato, free rate.
    pub fn new() -> Self {
        let target = rate_hz(DEFAULT_NOTE, 0.0);
        Self {
            last_note: DEFAULT_NOTE,
            gate: false,
            key_down: false,
            velocity: 0.0,
            bend_01: 0.5,
            cc_values: [0.0; 128],
            rate_hz: target,
            target_rate_hz: target,
            bend_range_semitones: DEFAULT_BEND_RANGE_SEMITONES,
            velocity_sensitivity: 1.0,
            keytrack: 1.0,
            deflection_scale: 1.0,
            glide_ms: 0.0,
            legato: true,
            sync_to_display: false,
        }
    }

    /// Set the glide time in milliseconds (`inst.glide`); negative or non-finite values
    /// become `0` (glide off, jump immediately).
    pub fn set_glide_ms(&mut self, glide_ms: f64) {
        self.glide_ms = if glide_ms.is_finite() {
            glide_ms.max(0.0)
        } else {
            0.0
        };
    }

    /// Set the keytrack scale (`inst.keytrack`), clamped to `0..=1`; a non-finite value
    /// falls back to `1.0` (unity).
    pub fn set_keytrack(&mut self, keytrack: f64) {
        self.keytrack = if keytrack.is_finite() {
            keytrack.clamp(0.0, 1.0)
        } else {
            1.0
        };
    }

    /// Set the deflection scale (`inst.deflection`), clamped to `0..=[MAX_DEFLECTION_SCALE]`;
    /// a non-finite value falls back to `1.0` (unity).
    pub fn set_deflection_scale(&mut self, deflection_scale: f64) {
        self.deflection_scale = if deflection_scale.is_finite() {
            deflection_scale.clamp(0.0, MAX_DEFLECTION_SCALE)
        } else {
            1.0
        };
    }

    /// Set D1: `false` = free rate, `true` = frame-locked "sync to display" (`inst.pitch_mode`).
    pub fn set_sync_to_display(&mut self, sync_to_display: bool) {
        self.sync_to_display = sync_to_display;
    }

    /// Note on: sets the sounding note, velocity and gate.
    ///
    /// A note-on with zero (or non-finite) velocity is treated as a note-off of that note,
    /// following the MIDI convention. While already held (D3, mono legato) this only retargets
    /// the rate (and updates velocity); the gate stays open.
    pub fn note_on(&mut self, note: u8, velocity: f32) {
        let vel = if velocity.is_finite() {
            velocity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if vel <= 0.0 {
            self.note_off(note);
            return;
        }

        self.last_note = note;
        self.velocity = vel;
        self.key_down = true;
        self.gate = true;

        let target = rate_hz(note, self.current_bend_semitones());
        self.target_rate_hz = target;
        if !self.legato || self.glide_ms <= 0.0 || !self.glide_ms.is_finite() {
            self.rate_hz = target;
        }
    }

    /// Note off: closes the gate only when `note` is the sounding note and the sustain pedal
    /// is not down (D2). Note-offs for other notes are ignored (mono voice).
    pub fn note_off(&mut self, note: u8) {
        if note != self.last_note {
            return;
        }
        self.key_down = false;
        if self.cc_values[SUSTAIN_CC as usize] < SUSTAIN_THRESHOLD {
            self.gate = false;
        }
    }

    /// Choke: immediately stops the sounding note, bypassing sustain.
    pub fn choke(&mut self, note: u8) {
        if note != self.last_note {
            return;
        }
        self.key_down = false;
        self.gate = false;
    }

    /// Pitch bend (`0..=1`, `0.5` = centre). Retargets the rate; a non-finite value is treated
    /// as centre.
    pub fn pitch_bend(&mut self, value_01: f32) {
        self.bend_01 = if value_01.is_finite() {
            value_01.clamp(0.0, 1.0)
        } else {
            0.5
        };
        self.update_target();
    }

    /// Control change (`value_01` in `0..=1`).
    ///
    /// CC 1 is the mod-wheel pitch trim, CC 64 the sustain pedal (`>= 0.5` = down), CC 120 /
    /// CC 123 clear the gate (all sound / all notes off). Every value is cached by CC number;
    /// CC numbers `>= 128` and non-finite values are ignored / treated as 0.
    pub fn cc(&mut self, cc: u8, value_01: f32) {
        if cc >= 128 {
            return;
        }
        let value = if value_01.is_finite() {
            value_01.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.cc_values[cc as usize] = value;

        match cc {
            MOD_WHEEL_CC => self.update_target(),
            SUSTAIN_CC => {
                if value < SUSTAIN_THRESHOLD && !self.key_down {
                    self.gate = false;
                }
            }
            ALL_SOUND_OFF_CC | ALL_NOTES_OFF_CC => {
                self.key_down = false;
                self.gate = false;
            }
            _ => {}
        }
    }

    /// Advance by `samples` samples at `sample_rate`, applying the glide and returning the
    /// current state.
    ///
    /// Glide is a per-block one-pole exponential in f64: with time constant
    /// `tau = glide_ms / 1000` seconds, `rate = target + (rate - target) * exp(-dt / tau)`
    /// where `dt = samples / sample_rate`. `glide_ms <= 0` jumps to the target immediately;
    /// the rate snaps to the target once within `1e-9` relative, so after enough samples it is
    /// exactly the target. Monotone toward the target. Invalid `sample_rate` leaves the rate
    /// unchanged rather than producing NaN.
    pub fn advance(&mut self, samples: u32, sample_rate: f32) -> MidiOut {
        if samples > 0 {
            let glide_ms = self.glide_ms;
            if glide_ms <= 0.0 || !glide_ms.is_finite() {
                self.rate_hz = self.target_rate_hz;
            } else {
                let sr = sample_rate as f64;
                if sr.is_finite() && sr > 0.0 {
                    let dt = samples as f64 / sr;
                    let tau = glide_ms / 1000.0;
                    let coeff = (-dt / tau).exp();
                    let next = self.target_rate_hz - (self.target_rate_hz - self.rate_hz) * coeff;
                    self.rate_hz = if next.is_finite() {
                        next
                    } else {
                        self.target_rate_hz
                    };
                    let tolerance = GLIDE_SNAP_REL * self.target_rate_hz.abs().max(1.0);
                    if (self.target_rate_hz - self.rate_hz).abs() <= tolerance {
                        self.rate_hz = self.target_rate_hz;
                    }
                }
            }

            if !self.rate_hz.is_finite() {
                self.rate_hz = self.target_rate_hz;
            }
            self.rate_hz = self.rate_hz.clamp(RATE_MIN_HZ, RATE_MAX_HZ);
        }
        self.out()
    }

    /// Current state without advancing (gate, glide-followed rate, target, gain, switch).
    pub fn out(&self) -> MidiOut {
        MidiOut {
            gate: self.gate,
            rate_hz: self.rate_hz,
            target_rate_hz: self.target_rate_hz,
            deflection_gain: self.deflection_gain(),
            sync_to_display: self.sync_to_display,
        }
    }

    /// Pitch offset in semitones from the bend wheel plus the CC1 mod-wheel trim.
    fn current_bend_semitones(&self) -> f64 {
        let mod_trim = self.cc_values[MOD_WHEEL_CC as usize] as f64 * MOD_TRIM_SEMITONES;
        bend_semitones(self.bend_01, self.bend_range_semitones) + mod_trim
    }

    /// Recompute the target rate and, when glide is off, jump the current rate to it.
    fn update_target(&mut self) {
        let target = rate_hz(self.last_note, self.current_bend_semitones());
        self.target_rate_hz = target;
        if self.glide_ms <= 0.0 || !self.glide_ms.is_finite() {
            self.rate_hz = target;
        }
    }

    /// Linear velocity curve: `clamp(velocity, 0, 1) * velocity_sensitivity * keytrack`,
    /// clamped to `0..=1`, then multiplied by `deflection_scale` and clamped to
    /// `0..=[MAX_DEFLECTION_SCALE]`.
    fn deflection_gain(&self) -> f64 {
        let sensitivity = if self.velocity_sensitivity.is_finite() {
            self.velocity_sensitivity.max(0.0)
        } else {
            1.0
        };
        let keytrack = if self.keytrack.is_finite() {
            self.keytrack.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let deflection = if self.deflection_scale.is_finite() {
            self.deflection_scale.clamp(0.0, MAX_DEFLECTION_SCALE)
        } else {
            1.0
        };
        let base = self.velocity as f64 * sensitivity * keytrack;
        let base = if base.is_finite() {
            base.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let gain = base * deflection;
        if gain.is_finite() {
            gain.clamp(0.0, MAX_DEFLECTION_SCALE)
        } else {
            0.0
        }
    }
}
