//! MIDI 1.0 stream parsing + ControlMap.
//!
//! The device-independent half of the external control plane (architecture §16):
//!
//! * [`parse_bytes`] turns a raw MIDI 1.0 byte stream into [`MidiMsg`]s.
//! * [`ControlMap`] maps bound messages onto [`EventKind`]s.
//!
//! Parsing rules:
//!
//! * Channel-voice messages (`0x80..=0xEF`) are decoded with **running status**:
//! after a status byte, data bytes keep forming messages of that same status
//! until the next status byte. A status byte that arrives while a message is
//! still incomplete discards the partial data (a malformed tail is ignored).
//! * `0x8n` Note Off, `0x9n` Note On and `0xBn` Control Change are decoded into
//! their dedicated variants. The other well-formed channel-voice messages
//! (poly/channel pressure `0xA0`/`0xD0`, program change `0xC0`, pitch bend
//! `0xE0`) are reported as [`MidiMsg::Other`] carrying the status byte, so a
//! caller can still see that they occurred.
//! * System realtime bytes (`0xF8..=0xFF`) may appear anywhere, even between
//! the data bytes of another message; they never cancel running status and
//! never disturb partially accumulated data. Clock/Start/Continue/Stop are
//! decoded; the remaining realtime bytes (active sensing, reset, reserved)
//! become `Other`.
//! * SysEx (`0xF0..=0xF7`, payload skipped) and system-common messages
//! (`0xF1..=0xF6`, data skipped) are not reported. A SysEx ends at `0xF7`
//! or implicitly at any other non-realtime status byte. Both cancel running
//! status, as does any other non-realtime status byte.
//! * Stray data bytes (no status in effect) are dropped.
//!
//! No byte sequence can panic the parser, and the output depends only on the
//! input bytes.

use crate::event::EventKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiMsg {
    NoteOn {
        channel: u8,
        note: u8,
        velocity: u8,
    },
    NoteOff {
        channel: u8,
        note: u8,
        velocity: u8,
    },
    ControlChange {
        channel: u8,
        cc: u8,
        value: u8,
    },
    Clock,
    Start,
    Continue,
    Stop,
    /// A well-formed message this parser does not model, carrying its status byte.
    Other(u8),
}

/// Number of data bytes that complete a channel-voice message with `status`.
fn voice_data_len(status: u8) -> usize {
    match status & 0xF0 {
        // Program change and channel pressure take a single data byte.
        0xC0 | 0xD0 => 1,
        // Note on/off, poly pressure, control change, pitch bend take two.
        _ => 2,
    }
}

/// Decode one complete channel-voice message. `data` always holds two bytes;
/// only the first is meaningful for a one-data-byte message.
fn decode_voice(status: u8, data: [u8; 2]) -> MidiMsg {
    let channel = status & 0x0F;
    match status & 0xF0 {
        0x80 => MidiMsg::NoteOff {
            channel,
            note: data[0],
            velocity: data[1],
        },
        0x90 => MidiMsg::NoteOn {
            channel,
            note: data[0],
            velocity: data[1],
        },
        0xB0 => MidiMsg::ControlChange {
            channel,
            cc: data[0],
            value: data[1],
        },
        _ => MidiMsg::Other(status),
    }
}

/// Parse a MIDI 1.0 byte stream: channel-voice messages with running status, the
/// realtime bytes (Clock/Start/Continue/Stop), SysEx and system-common skipped.
pub fn parse_bytes(bytes: &[u8]) -> Vec<MidiMsg> {
    let mut out = Vec::new();
    // Last channel-voice status byte, while running status is in effect.
    let mut running: Option<u8> = None;
    // Data bytes accumulated for the message being assembled.
    let mut data = [0u8; 2];
    let mut data_len = 0usize;
    // Inside a SysEx dump: its payload bytes must not be read as data bytes.
    let mut in_sysex = false;

    for &b in bytes {
        // System realtime (0xF8..=0xFF): allowed anywhere, including between
        // the data bytes of another message. Handled first and `continue`d so it
        // can never cancel running status or reset `data_len`.
        if b >= 0xF8 {
            out.push(match b {
                0xF8 => MidiMsg::Clock,
                0xFA => MidiMsg::Start,
                0xFB => MidiMsg::Continue,
                0xFC => MidiMsg::Stop,
                other => MidiMsg::Other(other),
            });
            continue;
        }

        // Any non-realtime status byte ends a SysEx, cancels running status and
        // abandons a partially assembled message.
        if b >= 0x80 {
            in_sysex = b == 0xF0;
            running = None;
            data_len = 0;
            if b <= 0xEF {
                running = Some(b);
            }
            // 0xF0..=0xF7 (SysEx and system common) are skipped outright; if
            // one of them had data bytes, they are dropped below because no
            // running status is in effect.
            continue;
        }

        // Data byte.
        if in_sysex {
            continue;
        }
        let Some(status) = running else {
            // Stray data byte with no status in effect.
            continue;
        };
        // `data_len` is either 0 or 1 here (it is reset on every complete
        // message and on every status byte), so the index is in bounds.
        data[data_len] = b;
        data_len += 1;
        if data_len == voice_data_len(status) {
            out.push(decode_voice(status, data));
            data_len = 0;
        }
    }

    out
}

#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// CC value 0..127 is mapped linearly onto [min, max].
    Param {
        path: String,
        min: f64,
        max: f64,
    },
    Scene {
        name: String,
    },
    Cue {
        name: String,
    },
}

impl Target {
    /// Trigger semantics (note-on, or a CC bound to a scene/cue): a Param jumps
    /// to the top of its range; Scene and Cue fire their event.
    fn trigger(&self) -> EventKind {
        match self {
            Target::Param { path, max, .. } => EventKind::Param {
                path: path.clone(),
                value: *max,
            },
            Target::Scene { name } => EventKind::Scene { name: name.clone() },
            Target::Cue { name } => EventKind::Cue { name: name.clone() },
        }
    }

    /// Continuous semantics for a CC: Param scales 0..127 onto min..max.
    fn control(&self, value: u8) -> EventKind {
        match self {
            Target::Param { path, min, max } => EventKind::Param {
                path: path.clone(),
                value: min + (max - min) * f64::from(value) / 127.0,
            },
            // Cue/Scene have no continuous value; treat the CC like a trigger.
            other => other.trigger(),
        }
    }
}

/// Table from MIDI triggers to control targets.
///
/// Bindings ignore the MIDI channel in v1: a binding on note 60 fires for note
/// 60 on any channel (the frozen [`MidiMsg`] carries the channel, the map just
/// does not key on it). Rebinding the same note/CC replaces the old target.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ControlMap {
    /// Note-number bindings; at most one entry per note number.
    notes: Vec<(u8, Target)>,
    /// CC-number bindings; at most one entry per CC number.
    ccs: Vec<(u8, Target)>,
}

/// Insert `target` for `key`, replacing an existing binding for the same key.
fn bind(table: &mut Vec<(u8, Target)>, key: u8, target: Target) {
    match table.iter_mut().find(|(k, _)| *k == key) {
        Some(slot) => slot.1 = target,
        None => table.push((key, target)),
    }
}

impl ControlMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Note-on (any channel, velocity > 0) with this note number triggers `target`
    /// (Param -> value = max, i.e. the top of its range).
    pub fn bind_note(&mut self, note: u8, target: Target) {
        bind(&mut self.notes, note, target);
    }

    /// Control-change with this CC number drives `target` (Param: 0..127 -> min..max).
    pub fn bind_cc(&mut self, cc: u8, target: Target) {
        bind(&mut self.ccs, cc, target);
    }

    /// Translate one message into an EventKind; None when unbound or not a trigger.
    ///
    /// A note-on with velocity 0 is a note-off, and note-offs never trigger. A
    /// CC bound to a Scene/Cue acts as a momentary trigger: any non-zero value
    /// fires it, zero (released) does not.
    pub fn translate(&self, msg: &MidiMsg) -> Option<EventKind> {
        match msg {
            MidiMsg::NoteOn { note, velocity, .. } if *velocity > 0 => self
                .notes
                .iter()
                .find(|(n, _)| n == note)
                .map(|(_, target)| target.trigger()),
            MidiMsg::ControlChange { cc, value, .. } => {
                let (_, target) = self.ccs.iter().find(|(c, _)| c == cc)?;
                // A zero-valued CC bound to a scene/cue means "released"; a
                // Param target always reports its scaled value, zero included.
                if *value == 0 && !matches!(target, Target::Param { .. }) {
                    None
                } else {
                    Some(target.control(*value))
                }
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(name: &str) -> Target {
        Target::Cue {
            name: name.to_string(),
        }
    }

    fn note_on(channel: u8, note: u8, velocity: u8) -> MidiMsg {
        MidiMsg::NoteOn {
            channel,
            note,
            velocity,
        }
    }

    fn cc(channel: u8, cc: u8, value: u8) -> MidiMsg {
        MidiMsg::ControlChange { channel, cc, value }
    }

    // ---- parser: channel voice -------------------------------------------------

    #[test]
    fn midi_parse_note_on_off_with_channels() {
        // Acceptance case: two note-ons on different channels, the second with
        // velocity 0 (which is a note-on at parse level; the map treats it as off).
        assert_eq!(
            parse_bytes(&[0x90, 60, 100, 0x91, 61, 0]),
            vec![note_on(0, 60, 100), note_on(1, 61, 0)]
        );
        assert_eq!(
            parse_bytes(&[0x80, 60, 0]),
            vec![MidiMsg::NoteOff {
                channel: 0,
                note: 60,
                velocity: 0
            }]
        );
        assert_eq!(
            parse_bytes(&[0x8F, 72, 33]),
            vec![MidiMsg::NoteOff {
                channel: 15,
                note: 72,
                velocity: 33
            }]
        );
    }

    #[test]
    fn midi_parse_running_status_note_on() {
        // Acceptance case: one status byte, two notes.
        assert_eq!(
            parse_bytes(&[0x90, 60, 100, 62, 100]),
            vec![note_on(0, 60, 100), note_on(0, 62, 100)]
        );
        // Running status keeps the channel of the status byte.
        assert_eq!(
            parse_bytes(&[0x93, 1, 2, 3, 4]),
            vec![note_on(3, 1, 2), note_on(3, 3, 4)]
        );
    }

    #[test]
    fn midi_parse_running_status_control_change() {
        assert_eq!(
            parse_bytes(&[0xB0, 7, 64, 7, 10, 7, 127]),
            vec![cc(0, 7, 64), cc(0, 7, 10), cc(0, 7, 127)]
        );
    }

    #[test]
    fn midi_parse_program_change_is_single_data_byte() {
        // 0xC0 takes one data byte, so two bytes after it are two messages.
        assert_eq!(
            parse_bytes(&[0xC0, 5, 6]),
            vec![MidiMsg::Other(0xC0), MidiMsg::Other(0xC0)]
        );
        // ... and a second status byte after one data byte completes it.
        assert_eq!(
            parse_bytes(&[0xC2, 5, 0xD0, 9]),
            vec![MidiMsg::Other(0xC2), MidiMsg::Other(0xD0)]
        );
    }

    #[test]
    fn midi_parse_other_voice_messages_carry_status() {
        assert_eq!(
            parse_bytes(&[0xA1, 60, 100, 0xE0, 0, 64]),
            vec![MidiMsg::Other(0xA1), MidiMsg::Other(0xE0)]
        );
    }

    // ---- parser: realtime ------------------------------------------------------

    #[test]
    fn midi_parse_clock_and_transport_realtime() {
        // Acceptance case: two clock bytes.
        assert_eq!(
            parse_bytes(&[0xF8, 0xF8]),
            vec![MidiMsg::Clock, MidiMsg::Clock]
        );
        assert_eq!(
            parse_bytes(&[0xFA, 0xF8, 0xFB, 0xFC]),
            vec![
                MidiMsg::Start,
                MidiMsg::Clock,
                MidiMsg::Continue,
                MidiMsg::Stop
            ]
        );
        // Realtime bytes without other content: the rest become Other.
        assert_eq!(
            parse_bytes(&[0xFE, 0xFF]),
            vec![MidiMsg::Other(0xFE), MidiMsg::Other(0xFF)]
        );
    }

    #[test]
    fn midi_parse_realtime_between_data_bytes() {
        // A clock may interrupt a message without disturbing it.
        assert_eq!(
            parse_bytes(&[0x90, 60, 0xF8, 100]),
            vec![MidiMsg::Clock, note_on(0, 60, 100)]
        );
        // Realtime does not cancel running status. Emission follows byte order:
        // the first note completes before the clock is seen.
        assert_eq!(
            parse_bytes(&[0x90, 60, 100, 0xF8, 62, 100]),
            vec![note_on(0, 60, 100), MidiMsg::Clock, note_on(0, 62, 100)]
        );
    }

    // ---- parser: SysEx and system common ---------------------------------------

    #[test]
    fn midi_parse_skips_sysex() {
        // Acceptance case: a whole SysEx dump is invisible, the note survives.
        assert_eq!(
            parse_bytes(&[0xF0, 0x7E, 0xF7, 0x90, 60, 100]),
            vec![note_on(0, 60, 100)]
        );
        // Seven-bit SysEx payload bytes are swallowed, even ones that would be
        // data bytes for a channel message.
        assert_eq!(
            parse_bytes(&[0xF0, 0x3C, 0x7F, 0x01, 0xF7, 0x80, 60, 0]),
            vec![MidiMsg::NoteOff {
                channel: 0,
                note: 60,
                velocity: 0
            }]
        );
        // A non-realtime status byte implicitly terminates a SysEx and starts a
        // new message (realtime bytes may still be interleaved).
        assert_eq!(
            parse_bytes(&[0xF0, 0x01, 0x90, 60, 100]),
            vec![note_on(0, 60, 100)]
        );
        // Unterminated SysEx at end of input: nothing to report, no panic.
        assert!(parse_bytes(&[0xF0, 0x01, 0x02, 0x03]).is_empty());
    }

    #[test]
    fn midi_parse_sysex_cancels_running_status() {
        assert_eq!(
            parse_bytes(&[0x90, 60, 100, 0xF0, 1, 2, 0xF7, 62, 100]),
            vec![note_on(0, 60, 100)]
        );
    }

    #[test]
    fn midi_parse_skips_system_common() {
        // Song position pointer (0xF2, two data bytes) then a note.
        assert_eq!(
            parse_bytes(&[0xF2, 0x00, 0x00, 0x90, 60, 100]),
            vec![note_on(0, 60, 100)]
        );
        // System common cancels running status: trailing data bytes are stray.
        assert_eq!(
            parse_bytes(&[0x90, 60, 100, 0xF6, 62, 100]),
            vec![note_on(0, 60, 100)]
        );
        assert!(parse_bytes(&[0xF1, 0x00]).is_empty());
        assert!(parse_bytes(&[0xF3, 0x05]).is_empty());
    }

    // ---- parser: stray / malformed input ---------------------------------------

    #[test]
    fn midi_parse_drops_stray_data_bytes() {
        assert!(parse_bytes(&[0x01, 0x02, 0x7F]).is_empty());
        assert!(parse_bytes(&[]).is_empty());
        // A status byte mid-message discards the partial data.
        assert_eq!(
            parse_bytes(&[0x90, 60, 0x80, 60, 0]),
            vec![MidiMsg::NoteOff {
                channel: 0,
                note: 60,
                velocity: 0
            }]
        );
    }

    #[test]
    fn midi_parse_ignores_truncated_tail() {
        assert!(parse_bytes(&[0x90]).is_empty());
        assert!(parse_bytes(&[0x90, 60]).is_empty());
        // The complete first message survives, the truncated second does not.
        assert_eq!(parse_bytes(&[0x90, 60, 100, 62]), vec![note_on(0, 60, 100)]);
    }

    #[test]
    fn midi_parse_never_panics_on_arbitrary_bytes() {
        // Every single byte on its own.
        for b in 0..=u8::MAX {
            let _ = parse_bytes(&[b]);
        }
        // A deterministic pseudo-random corpus (small LCG, no RNG dependency),
        // decoded and then fed through a populated ControlMap.
        let mut map = ControlMap::new();
        map.bind_note(60, cue("hit"));
        map.bind_cc(
            7,
            Target::Param {
                path: "scan.n".to_string(),
                min: 0.0,
                max: 100.0,
            },
        );
        let mut state: u32 = 0x1234_5678;
        for len in 0..64usize {
            let mut buf = Vec::with_capacity(len);
            for _ in 0..len {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                buf.push((state >> 16) as u8);
            }
            for msg in parse_bytes(&buf) {
                let _ = map.translate(&msg);
            }
        }
    }

    // ---- ControlMap: notes -----------------------------------------------------

    #[test]
    fn midi_map_note_triggers_cue() {
        let mut map = ControlMap::new();
        map.bind_note(60, cue("hit"));
        assert_eq!(
            map.translate(&note_on(0, 60, 100)),
            Some(EventKind::Cue {
                name: "hit".to_string()
            })
        );
        // Bindings ignore the channel in v1.
        assert_eq!(
            map.translate(&note_on(9, 60, 1)),
            Some(EventKind::Cue {
                name: "hit".to_string()
            })
        );
        // A different note is unbound.
        assert_eq!(map.translate(&note_on(0, 61, 100)), None);
    }

    #[test]
    fn midi_map_note_triggers_scene_and_param() {
        let mut map = ControlMap::new();
        map.bind_note(
            48,
            Target::Scene {
                name: "intro".to_string(),
            },
        );
        map.bind_note(
            50,
            Target::Param {
                path: "fx.drive".to_string(),
                min: 0.0,
                max: 1.0,
            },
        );
        assert_eq!(
            map.translate(&note_on(0, 48, 64)),
            Some(EventKind::Scene {
                name: "intro".to_string()
            })
        );
        // Note trigger on a Param jumps to the top of its range.
        assert_eq!(
            map.translate(&note_on(0, 50, 64)),
            Some(EventKind::Param {
                path: "fx.drive".to_string(),
                value: 1.0
            })
        );
    }

    #[test]
    fn midi_map_note_off_and_zero_velocity_never_trigger() {
        let mut map = ControlMap::new();
        map.bind_note(60, cue("hit"));
        assert_eq!(map.translate(&note_on(0, 60, 0)), None);
        assert_eq!(
            map.translate(&MidiMsg::NoteOff {
                channel: 0,
                note: 60,
                velocity: 64
            }),
            None
        );
        // Realtime and other messages never trigger a note binding either.
        assert_eq!(map.translate(&MidiMsg::Clock), None);
        assert_eq!(map.translate(&MidiMsg::Other(0xC0)), None);
    }

    // ---- ControlMap: CC --------------------------------------------------------

    #[test]
    fn midi_map_cc_scales_param() {
        let mut map = ControlMap::new();
        map.bind_cc(
            7,
            Target::Param {
                path: "scan.n".to_string(),
                min: 0.0,
                max: 100.0,
            },
        );
        // Acceptance: 64 -> ~50.4.
        match map.translate(&cc(0, 7, 64)) {
            Some(EventKind::Param { path, value }) => {
                assert_eq!(path, "scan.n");
                assert!((value - 50.4).abs() < 0.01, "value {value} != ~50.4");
            }
            other => panic!("expected a Param event, got {other:?}"),
        }
        // Endpoints are exact.
        assert_eq!(
            map.translate(&cc(0, 7, 0)),
            Some(EventKind::Param {
                path: "scan.n".to_string(),
                value: 0.0
            })
        );
        assert_eq!(
            map.translate(&cc(0, 7, 127)),
            Some(EventKind::Param {
                path: "scan.n".to_string(),
                value: 100.0
            })
        );
        // Unbound CC -> None.
        assert_eq!(map.translate(&cc(0, 8, 64)), None);
    }

    #[test]
    fn midi_map_cc_scales_nonzero_min() {
        let mut map = ControlMap::new();
        map.bind_cc(
            1,
            Target::Param {
                path: "x".to_string(),
                min: 20.0,
                max: 120.0,
            },
        );
        // 20 + 100 * 64/127 = 70.3937...
        match map.translate(&cc(0, 1, 64)) {
            Some(EventKind::Param { value, .. }) => {
                assert!(
                    (value - 70.393_700_787_401_57).abs() < 1e-9,
                    "value {value}"
                );
            }
            other => panic!("expected a Param event, got {other:?}"),
        }
    }

    #[test]
    fn midi_map_cc_on_scene_acts_as_momentary_trigger() {
        let mut map = ControlMap::new();
        map.bind_cc(
            64,
            Target::Scene {
                name: "chorus".to_string(),
            },
        );
        assert_eq!(
            map.translate(&cc(0, 64, 127)),
            Some(EventKind::Scene {
                name: "chorus".to_string()
            })
        );
        // Released (value 0) does not fire; unbound stays silent.
        assert_eq!(map.translate(&cc(0, 64, 0)), None);
        assert_eq!(map.translate(&cc(0, 63, 127)), None);
    }

    // ---- ControlMap: table behaviour -------------------------------------------

    #[test]
    fn midi_map_rebind_replaces_old_target() {
        let mut map = ControlMap::new();
        map.bind_note(60, cue("hit"));
        map.bind_note(
            60,
            Target::Cue {
                name: "drop".to_string(),
            },
        );
        assert_eq!(
            map.translate(&note_on(0, 60, 100)),
            Some(EventKind::Cue {
                name: "drop".to_string()
            })
        );
        map.bind_cc(
            7,
            Target::Param {
                path: "a".to_string(),
                min: 0.0,
                max: 1.0,
            },
        );
        map.bind_cc(
            7,
            Target::Param {
                path: "b".to_string(),
                min: 0.0,
                max: 1.0,
            },
        );
        assert_eq!(
            map.translate(&cc(0, 7, 127)),
            Some(EventKind::Param {
                path: "b".to_string(),
                value: 1.0
            })
        );
    }

    #[test]
    fn midi_map_empty_has_no_triggers() {
        let map = ControlMap::new();
        assert_eq!(map, ControlMap::default());
        assert_eq!(map.translate(&note_on(0, 60, 100)), None);
        assert_eq!(map.translate(&cc(0, 7, 64)), None);
        assert_eq!(map.translate(&MidiMsg::Start), None);
    }
}
