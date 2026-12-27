//! MIDI CC → mixer gain.
//!
//! Four controller numbers drive the four gains directly, so a DAW can ride the mix from
//! the track (in addition to host-parameter automation):
//!
//! | CC | gain |
//! |----|------|
//! | 20 | `mix.shape_x` — shape X |
//! | 21 | `mix.shape_y` — shape Y |
//! | 22 | `mix.music_l` — music left → X |
//! | 23 | `mix.music_r` — music right → Y |
//!
//! A 7-bit value maps linearly onto `0 ..= CC_GAIN_MAX` (2.0): `0` silences the channel,
//! `64` is about unity, `127` is +6 dB. Once a controller has been seen its value
//! overrides the host parameter for that channel (the parameter stays the value until
//! then); the audio side's 5 ms per-sample ramp turns each 1/127 step into a glide, so a
//! coarse CC sweep does not click.

use owb_dsp::mix::MixGains;

/// CC for the shape X gain (`mix.shape_x`).
pub const CC_SHAPE_X: u8 = 20;
/// CC for the shape Y gain (`mix.shape_y`).
pub const CC_SHAPE_Y: u8 = 21;
/// CC for the music left gain (`mix.music_l`, left → X).
pub const CC_MUSIC_L: u8 = 22;
/// CC for the music right gain (`mix.music_r`, right → Y).
pub const CC_MUSIC_R: u8 = 23;

/// Gain a full CC value (127) asks for; CC 0 is silence.
pub const CC_GAIN_MAX: f32 = 2.0;

/// Index into `[shape_x, shape_y, music_l, music_r]` for a controller, if it is one of
/// the four mixer CCs.
pub fn cc_index(controller: u8) -> Option<usize> {
    match controller {
        CC_SHAPE_X => Some(0),
        CC_SHAPE_Y => Some(1),
        CC_MUSIC_L => Some(2),
        CC_MUSIC_R => Some(3),
        _ => None,
    }
}

/// Convert a host CC value (nominal `0.0..=1.0`; clamped, NaN → 0) to the 0..=127 integer.
pub fn unit_to_u7(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 127.0).round() as u8
}

/// The gain a 7-bit CC value asks for: `0 ..= CC_GAIN_MAX` linear (`value / 127 · 2`).
pub fn cc_gain(value: u8) -> f32 {
    f32::from(value.min(127)) / 127.0 * CC_GAIN_MAX
}

/// Fold one controller message into the per-channel override table. `true` when the
/// controller is one of the four mixer CCs (other CCs are left alone).
pub fn apply_cc(overrides: &mut [Option<f32>; 4], controller: u8, value: u8) -> bool {
    match cc_index(controller) {
        Some(index) => {
            overrides[index] = Some(cc_gain(value));
            true
        }
        None => false,
    }
}

/// The four gains with the CC overrides applied over the host-parameter values: a channel
/// with a CC keeps its CC gain, the others follow the parameters.
pub fn gains_with_overrides(params: MixGains, overrides: &[Option<f32>; 4]) -> MixGains {
    MixGains::new(
        [
            overrides[0].unwrap_or(params.shape[0]),
            overrides[1].unwrap_or(params.shape[1]),
        ],
        [
            overrides[2].unwrap_or(params.music[0]),
            overrides[3].unwrap_or(params.music[1]),
        ],
    )
}
