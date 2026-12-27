//! Standard MIDI File import/export + control-track recording.
//!
//! ## Round-trip tolerance
//!
//! [`export_smf`] writes a 480 PPQ, 120 BPM type-0 file, so a sample position `s`
//! becomes tick `round(s * 960 / fs)`. [`import_smf`] inverts that to within **one
//! tick** — i.e. `fs / 960` samples (50 samples at 48 kHz, ~1.04 ms) — because ticks
//! are integers and a note-off is placed one tick after its note-on. Controller values
//! travel as 7-bit numbers, so a `Param` value survives to within `0.5 / 127`.
//!
//! ## What maps to what
//!
//! | MIDI on import                  | `EventKind`                        |
//! |---------------------------------|------------------------------------|
//! | note-on, velocity > 0           | `Cue { name: "note<N>" }`          |
//! | control change                  | `Param { path: "cc<CC>", value }`  |
//! | note-off, everything else       | skipped                            |
//!
//! Channels are ignored on both sides (the control surface addressing is flat);
//! export writes channel 0.
use crate::event::{Event, EventKind};
use midly::num::{u15, u24, u28, u4, u7};
use midly::{Format, Header, MetaMessage, MidiMessage, Smf, Timing, TrackEvent, TrackEventKind};

/// Tempo assumed when a file carries no tempo event: 500 000 us per quarter note (120 BPM).
const DEFAULT_TEMPO_US: u32 = 500_000;
/// Ticks per quarter note used by [`export_smf`].
const EXPORT_PPQ: u16 = 480;
/// 120 BPM = two quarter notes per second.
const EXPORT_BEATS_PER_SECOND: f64 = 2.0;
/// Velocity of exported note-ons (import ignores velocity).
const EXPORT_VELOCITY: u8 = 100;
/// Bytes of a chunk header: a four-byte id and a four-byte big-endian length.
const SMF_CHUNK_HEADER_LEN: usize = 8;
/// Bytes of the `MThd` payload the spec defines (format, track count, division).
const SMF_HEADER_LEN: usize = 6;
/// Fastest tempo accepted from a file: 1 ms per quarter note (60 000 BPM).
const MIN_TEMPO_US: u32 = 1_000;
/// Slowest tempo accepted from a file: 10 s per quarter note (6 BPM).
///
/// SMF has no checksum, so a corrupt byte inside a tempo meta cannot be told apart
/// from a legal value — but the tempo is the one field where corruption reschedules
/// every timestamp in the file. Anything outside this range is therefore rejected
/// rather than imported as an absurdly stretched (or collapsed) timeline.
const MAX_TEMPO_US: u32 = 10_000_000;

/// Import a type-0/1 SMF at `fs` samples per second: note-on -> Cue "note<N>",
/// control change -> Param "cc<CC>" with value = v/127; sample = tick time at the
/// file's tempo map. Err(String) on malformed input.
///
/// The bytes are validated before parsing, because `midly` 0.5 without its
/// `strict` feature silently accepts truncated files (a chunk that claims more
/// bytes than the file holds is read as if it ended at EOF), stops a track at the
/// first undecodable event, and ignores the header's track count. [`validate_smf`]
/// rejects all of that, so this function returns `Err` instead of a partial event
/// list when the file is truncated or corrupt.
pub fn import_smf(bytes: &[u8], fs: f64) -> Result<Vec<Event>, String> {
    if !(fs.is_finite() && fs > 0.0) {
        return Err(format!("sample rate must be positive and finite, got {fs}"));
    }
    validate_smf(bytes)?;
    let smf = Smf::parse(bytes).map_err(|e| format!("malformed SMF: {e}"))?;

    // Deltas are track-relative, so resolve every event to an absolute tick first.
    // Type 1 keeps the tempo map in track 0 by convention, but nothing enforces it,
    // so the map is collected across all tracks below.
    let mut absolute: Vec<Vec<u64>> = Vec::with_capacity(smf.tracks.len());
    for track in &smf.tracks {
        let mut tick = 0u64;
        let mut ticks = Vec::with_capacity(track.len());
        for ev in track {
            tick = tick.saturating_add(u64::from(ev.delta.as_int()));
            ticks.push(tick);
        }
        absolute.push(ticks);
    }

    let clock = TickClock::new(&smf, &absolute)?;

    let mut events = Vec::new();
    for (track, ticks) in smf.tracks.iter().zip(&absolute) {
        for (ev, &tick) in track.iter().zip(ticks) {
            let kind = match ev.kind {
                // A note-on with velocity 0 is a note-off by convention, hence the guard.
                TrackEventKind::Midi {
                    message: MidiMessage::NoteOn { key, vel },
                    ..
                } if vel.as_int() > 0 => EventKind::Cue {
                    name: format!("note{}", key.as_int()),
                },
                TrackEventKind::Midi {
                    message: MidiMessage::Controller { controller, value },
                    ..
                } => EventKind::Param {
                    path: format!("cc{}", controller.as_int()),
                    value: f64::from(value.as_int()) / 127.0,
                },
                // note-off and every other message kind is not a control event.
                _ => continue,
            };
            events.push(Event {
                sample: clock.samples(tick, fs),
                kind,
            });
        }
    }
    events.sort_by_key(|ev| ev.sample);
    Ok(events)
}

/// Validate SMF framing and every track's event stream from the raw bytes.
///
/// `midly` 0.5 is used without its `strict` feature (the `Cargo.toml` is frozen, so
/// the feature cannot be enabled), which makes the parser lenient in three ways
/// that hide damaged files:
///
/// - a chunk whose declared length runs past EOF is read as if it ended at EOF, so
/// a truncated file parses into whatever events happened to fit;
/// - an undecodable event silently ends its track instead of failing the parse;
/// - the header's track count is ignored, so a file can advertise tracks it does not
/// contain (or none at all) and still be accepted.
///
/// The chunk walk below checks the framing independently of `midly`, and
/// [`validate_track_events`] re-walks each track payload with spec-strict rules.
fn validate_smf(bytes: &[u8]) -> Result<(), String> {
    if bytes.get(..4) != Some(b"MThd") {
        return Err(format!(
            "malformed SMF: {} byte(s) start without an MThd header chunk",
            bytes.len()
        ));
    }
    let header_len = read_be_u32(bytes, 4)? as usize;
    if header_len < SMF_HEADER_LEN {
        return Err(format!(
            "malformed SMF: header chunk is {header_len} byte(s), expected at least {SMF_HEADER_LEN}"
        ));
    }
    if SMF_CHUNK_HEADER_LEN + header_len > bytes.len() {
        return Err(format!(
            "malformed SMF: header chunk declares {header_len} byte(s) but only {} remain (truncated)",
            bytes.len() - SMF_CHUNK_HEADER_LEN
        ));
    }
    let declared_tracks = u16::from_be_bytes([bytes[10], bytes[11]]);

    let mut offset = SMF_CHUNK_HEADER_LEN + header_len;
    let mut tracks = 0usize;
    while offset < bytes.len() {
        let remaining = bytes.len() - offset;
        if remaining < SMF_CHUNK_HEADER_LEN {
            return Err(format!(
                "malformed SMF: {remaining} trailing byte(s) cannot hold a chunk header (truncated)"
            ));
        }
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_len = read_be_u32(bytes, offset + 4)? as usize;
        let body_start = offset + SMF_CHUNK_HEADER_LEN;
        let available = bytes.len() - body_start;
        if chunk_len > available {
            return Err(format!(
                "malformed SMF: chunk '{}' declares {chunk_len} byte(s) but only {available} remain (truncated)",
                String::from_utf8_lossy(chunk_id)
            ));
        }
        if chunk_id == b"MTrk" {
            validate_track_events(&bytes[body_start..body_start + chunk_len])
                .map_err(|detail| format!("malformed SMF: track {tracks}: {detail}"))?;
            tracks += 1;
        }
        // Unknown chunks are skipped, as the spec requires, but only once their
        // declared length has been proved to fit.
        offset = body_start + chunk_len;
    }
    if tracks != usize::from(declared_tracks) {
        return Err(format!(
            "malformed SMF: header declares {declared_tracks} track(s) but the file contains {tracks}"
        ));
    }
    Ok(())
}

/// Big-endian `u32` at `at`, or an error when fewer than four bytes are left.
fn read_be_u32(bytes: &[u8], at: usize) -> Result<u32, String> {
    let raw = bytes
        .get(at..at + 4)
        .ok_or_else(|| format!("malformed SMF: no 4-byte length at offset {at}"))?;
    let mut chunk = [0u8; 4];
    chunk.copy_from_slice(raw);
    Ok(u32::from_be_bytes(chunk))
}

/// Strict structural check of one `MTrk` payload.
///
/// Walks the delta/status stream the way a spec-compliant reader must: every
/// variable-length quantity terminates within four bytes, only the statuses SMF
/// permits appear, data bytes are 7-bit, and every meta / system-exclusive payload
/// is present in full. The walk has to consume the chunk exactly; anything else
/// means the track was truncated or corrupted. `midly` would accept several of
/// these cases and just lose or shift events.
fn validate_track_events(track: &[u8]) -> Result<(), String> {
    let mut rest = track;
    let mut running: Option<u8> = None;
    while !rest.is_empty() {
        read_varlen(&mut rest).map_err(|e| format!("delta time: {e}"))?;
        let Some(&first) = rest.first() else {
            return Err("track ends after a delta time (truncated)".to_string());
        };
        let status = if first < 0x80 {
            // Running status: the previous channel status supplies the message kind.
            running.ok_or_else(|| {
                format!("event starts with data byte 0x{first:02X} and no running status")
            })?
        } else {
            rest = &rest[1..];
            first
        };
        match status {
            0x80..=0xEF => {
                // Channel messages carry one data byte (program change, channel
                // pressure) or two; all of them are 7-bit.
                let data_len = if status & 0xF0 == 0xC0 || status & 0xF0 == 0xD0 {
                    1
                } else {
                    2
                };
                let data = take(&mut rest, data_len).map_err(|e| format!("data bytes: {e}"))?;
                if let Some(bad) = data.iter().find(|byte| **byte >= 0x80) {
                    return Err(format!("data byte 0x{bad:02X} has the status bit set"));
                }
                running = Some(status);
            }
            0xF0 | 0xF7 => {
                let len =
                    read_varlen(&mut rest).map_err(|e| format!("system-exclusive length: {e}"))?;
                take(&mut rest, len as usize)
                    .map_err(|e| format!("system-exclusive payload: {e}"))?;
                running = None;
            }
            0xFF => {
                let Some(&meta_type) = rest.first() else {
                    return Err("meta event without a type byte (truncated)".to_string());
                };
                rest = &rest[1..];
                let len = read_varlen(&mut rest).map_err(|e| format!("meta length: {e}"))?;
                let body =
                    take(&mut rest, len as usize).map_err(|e| format!("meta payload: {e}"))?;
                if meta_type == 0x51 && body.len() != 3 {
                    return Err(format!(
                        "tempo meta event carries {} byte(s), expected 3",
                        body.len()
                    ));
                }
                running = None;
            }
            // System common and system realtime messages cannot appear in a file.
            _ => {
                return Err(format!(
                    "status 0x{status:02X} cannot appear in an SMF track"
                ))
            }
        }
    }
    Ok(())
}

/// Read one SMF variable-length quantity: at most four 7-bit groups terminated by
/// a byte whose top bit is clear.
fn read_varlen(rest: &mut &[u8]) -> Result<u32, String> {
    let mut value: u32 = 0;
    for index in 0..4 {
        let Some(&byte) = rest.get(index) else {
            return Err("value runs past the end of the chunk (truncated)".to_string());
        };
        value = (value << 7) | u32::from(byte & 0x7F);
        if byte & 0x80 == 0 {
            *rest = &rest[index + 1..];
            return Ok(value);
        }
    }
    Err("value is longer than four bytes".to_string())
}

/// Split the first `len` bytes off `rest`, or report that the chunk is too short.
fn take<'a>(rest: &mut &'a [u8], len: usize) -> Result<&'a [u8], String> {
    if len > rest.len() {
        return Err(format!(
            "{len} byte(s) announced but only {} remain (truncated)",
            rest.len()
        ));
    }
    let (head, tail) = rest.split_at(len);
    *rest = tail;
    Ok(head)
}

/// Export events to SMF type 0 (480 PPQ, 120 BPM), sample -> tick at `fs`.
///
/// A `Cue { name: "note<N>" }` becomes a note-on followed by a note-off one tick
/// later; a `Param { path: "cc<CC>", value }` becomes a control change with `value`
/// clamped to `[0, 1]` and scaled to 0..=127. Events are written in sample order.
/// `Scene`/`Transport`, cue names that are not `note<N>` (N in 0..=127) and param
/// paths that are not `cc<C>` (C in 0..=127) have no SMF representation and are
/// skipped.
pub fn export_smf(events: &[Event], fs: f64) -> Result<Vec<u8>, String> {
    if !(fs.is_finite() && fs > 0.0) {
        return Err(format!("sample rate must be positive and finite, got {fs}"));
    }
    // 120 BPM: 480 ticks per beat, two beats per second.
    let ticks_per_sample = f64::from(EXPORT_PPQ) * EXPORT_BEATS_PER_SECOND / fs;

    let mut timed: Vec<(u64, MidiMessage)> = Vec::new();
    for ev in events {
        match &ev.kind {
            EventKind::Cue { name } => {
                let Some(key) = note_key(name) else {
                    continue; // not a note cue: nothing MIDI can carry
                };
                let tick = sample_to_tick(ev.sample, ticks_per_sample);
                timed.push((
                    tick,
                    MidiMessage::NoteOn {
                        key,
                        vel: u7::from(EXPORT_VELOCITY),
                    },
                ));
                timed.push((
                    tick.saturating_add(1),
                    MidiMessage::NoteOff {
                        key,
                        vel: u7::from(0),
                    },
                ));
            }
            EventKind::Param { path, value } => {
                let Some(controller) = cc_index(path) else {
                    continue;
                };
                let raw = if value.is_finite() {
                    (value.clamp(0.0, 1.0) * 127.0).round() as u8
                } else {
                    0
                };
                timed.push((
                    sample_to_tick(ev.sample, ticks_per_sample),
                    MidiMessage::Controller {
                        controller,
                        value: u7::from(raw),
                    },
                ));
            }
            EventKind::Scene { .. } | EventKind::Transport { .. } => {} // not representable
        }
    }
    // Stable sort: same-tick events keep their input order, so deltas stay >= 0.
    timed.sort_by_key(|&(tick, _)| tick);

    let mut track: Vec<TrackEvent<'static>> = Vec::with_capacity(timed.len() + 2);
    track.push(TrackEvent {
        delta: u28::from(0),
        kind: TrackEventKind::Meta(MetaMessage::Tempo(u24::from(DEFAULT_TEMPO_US))),
    });
    let mut previous = 0u64;
    for (tick, message) in timed {
        track.push(TrackEvent {
            delta: delta_u28(tick - previous)?,
            kind: TrackEventKind::Midi {
                channel: u4::from(0),
                message,
            },
        });
        previous = tick;
    }
    track.push(TrackEvent {
        delta: u28::from(0),
        kind: TrackEventKind::Meta(MetaMessage::EndOfTrack),
    });

    let mut smf = Smf::new(Header::new(
        Format::SingleTrack,
        Timing::Metrical(u15::from(EXPORT_PPQ)),
    ));
    smf.tracks.push(track);
    let mut out = Vec::with_capacity(64 + 8 * events.len());
    smf.write_std(&mut out)
        .map_err(|e| format!("failed to encode SMF: {e}"))?;
    Ok(out)
}

/// One line of the control-track recording (JSON of `Event`, no newline).
///
/// A value that is not finite (`NaN` / `+-inf`) serialises as `null` and will not
/// survive [`parse_line`]; every finite event round-trips exactly.
pub fn record_line(ev: &Event) -> String {
    serde_json::to_string(ev).unwrap_or_default()
}

/// Parse one recorded line back into an Event (None when malformed).
pub fn parse_line(line: &str) -> Option<Event> {
    serde_json::from_str(line.trim()).ok()
}

/// Tick -> sample conversion: metrical files follow the tempo map, timecode files
/// run at a fixed tick rate.
enum TickClock {
    /// SMPTE timing: ticks per second, fixed for the whole file.
    Fixed(f64),
    /// Metrical timing: `(tick, us_per_quarter)` changes sorted by tick.
    Tempo { ppq: f64, changes: Vec<(u64, u32)> },
}

impl TickClock {
    fn new(smf: &Smf<'_>, absolute: &[Vec<u64>]) -> Result<Self, String> {
        match smf.header.timing {
            Timing::Timecode(fps, subframe) if subframe > 0 => Ok(TickClock::Fixed(
                f64::from(fps.as_f32()) * f64::from(subframe),
            )),
            Timing::Timecode(..) => {
                Err("malformed SMF: zero SMPTE subframes per frame".to_string())
            }
            Timing::Metrical(ppq) if ppq.as_int() > 0 => {
                let mut changes = Vec::new();
                for (track, ticks) in smf.tracks.iter().zip(absolute) {
                    for (ev, &tick) in track.iter().zip(ticks) {
                        if let TrackEventKind::Meta(MetaMessage::Tempo(us)) = ev.kind {
                            let us = us.as_int();
                            // A zero tempo is nonsense and a corrupt byte turns a
                            // sane tempo into an absurd one; both would poison every
                            // tick in the file, so they are rejected, not guessed at.
                            if !(MIN_TEMPO_US..=MAX_TEMPO_US).contains(&us) {
                                return Err(format!(
                                    "malformed SMF: tempo of {us} us per quarter at tick {tick} \
                                     is outside the accepted {MIN_TEMPO_US}..={MAX_TEMPO_US} range"
                                ));
                            }
                            changes.push((tick, us));
                        }
                    }
                }
                changes.sort_by_key(|&(tick, _)| tick);
                Ok(TickClock::Tempo {
                    ppq: f64::from(ppq.as_int()),
                    changes,
                })
            }
            Timing::Metrical(_) => Err("malformed SMF: zero ticks per quarter note".to_string()),
        }
    }

    fn samples(&self, tick: u64, fs: f64) -> u64 {
        let seconds = match self {
            TickClock::Fixed(ticks_per_second) => tick as f64 / ticks_per_second,
            TickClock::Tempo { ppq, changes } => metrical_seconds(tick, *ppq, changes),
        };
        if !seconds.is_finite() || seconds <= 0.0 {
            return 0;
        }
        let samples = (seconds * fs).round();
        if samples >= u64::MAX as f64 {
            u64::MAX
        } else {
            samples as u64
        }
    }
}

/// Seconds at `tick` for a metrical file, integrating the tempo map from tick 0.
/// A tempo change at the same tick as an earlier one replaces it (zero-length span).
fn metrical_seconds(tick: u64, ppq: f64, changes: &[(u64, u32)]) -> f64 {
    let mut seconds = 0.0;
    let mut at = 0u64;
    let mut us_per_quarter = DEFAULT_TEMPO_US;
    for &(change_tick, change_us) in changes {
        if change_tick > tick {
            break;
        }
        if change_tick > at {
            seconds += (change_tick - at) as f64 * f64::from(us_per_quarter) / (ppq * 1_000_000.0);
            at = change_tick;
        }
        us_per_quarter = change_us;
    }
    seconds + (tick - at) as f64 * f64::from(us_per_quarter) / (ppq * 1_000_000.0)
}

/// `note<N>` -> MIDI key, for N in 0..=127. Anything else is not representable.
fn note_key(name: &str) -> Option<u7> {
    let key: u8 = name.strip_prefix("note")?.parse().ok()?;
    if key > 127 {
        None
    } else {
        Some(u7::from(key))
    }
}

/// `cc<C>` -> controller index, for C in 0..=127. Anything else is not representable.
fn cc_index(path: &str) -> Option<u7> {
    let cc: u8 = path.strip_prefix("cc")?.parse().ok()?;
    if cc > 127 {
        None
    } else {
        Some(u7::from(cc))
    }
}

/// SMF delta times are 28-bit variable-length values.
fn delta_u28(ticks: u64) -> Result<u28, String> {
    let raw = u32::try_from(ticks)
        .map_err(|_| format!("event gap of {ticks} ticks overflows the SMF delta"))?;
    u28::try_from(raw)
        .ok_or_else(|| format!("event gap of {ticks} ticks exceeds the SMF delta limit (2^28-1)"))
}

/// Sample position -> tick, rounded to nearest. Saturates rather than overflowing;
/// an out-of-range tick is rejected later by [`delta_u28`].
fn sample_to_tick(sample: u64, ticks_per_sample: f64) -> u64 {
    let tick = sample as f64 * ticks_per_sample;
    if !tick.is_finite() || tick <= 0.0 {
        0
    } else if tick >= u64::MAX as f64 {
        u64::MAX
    } else {
        tick.round() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use midly::Fps;

    /// Build SMF bytes from per-track `(delta, kind)` events, appending EndOfTrack.
    fn build_smf_bytes(
        timing: Timing,
        tracks: Vec<Vec<(u32, TrackEventKind<'static>)>>,
    ) -> Vec<u8> {
        let format = if tracks.len() == 1 {
            Format::SingleTrack
        } else {
            Format::Parallel
        };
        let mut smf = Smf::new(Header::new(format, timing));
        for events in tracks {
            let mut track: Vec<TrackEvent<'static>> = events
                .into_iter()
                .map(|(delta, kind)| TrackEvent {
                    delta: u28::from(delta),
                    kind,
                })
                .collect();
            track.push(TrackEvent {
                delta: u28::from(0),
                kind: TrackEventKind::Meta(MetaMessage::EndOfTrack),
            });
            smf.tracks.push(track);
        }
        let mut bytes = Vec::new();
        smf.write_std(&mut bytes).expect("encode test SMF");
        bytes
    }

    fn note_on(delta: u32, key: u8, vel: u8) -> (u32, TrackEventKind<'static>) {
        (
            delta,
            TrackEventKind::Midi {
                channel: 0.into(),
                message: MidiMessage::NoteOn {
                    key: key.into(),
                    vel: vel.into(),
                },
            },
        )
    }

    fn cc(delta: u32, controller: u8, value: u8) -> (u32, TrackEventKind<'static>) {
        (
            delta,
            TrackEventKind::Midi {
                channel: 0.into(),
                message: MidiMessage::Controller {
                    controller: controller.into(),
                    value: value.into(),
                },
            },
        )
    }

    #[test]
    fn smf_export_import_roundtrip() {
        let fs = 48_000.0;
        let events = vec![
            Event {
                sample: 0,
                kind: EventKind::Cue {
                    name: "note60".to_string(),
                },
            },
            Event {
                sample: 48_000,
                kind: EventKind::Param {
                    path: "cc7".to_string(),
                    value: 0.5,
                },
            },
        ];
        let bytes = export_smf(&events, fs).expect("export");

        // Header sanity: type 0, 480 PPQ, explicit 120 BPM tempo.
        let parsed = Smf::parse(&bytes).expect("parse exported bytes");
        assert_eq!(parsed.header.format, Format::SingleTrack);
        assert_eq!(parsed.header.timing, Timing::Metrical(u15::from(480)));
        assert_eq!(
            parsed.tracks[0][0].kind,
            TrackEventKind::Meta(MetaMessage::Tempo(u24::from(500_000)))
        );

        let back = import_smf(&bytes, fs).expect("import");
        assert_eq!(back.len(), 2, "note-offs are not events: {back:?}");
        // One tick = fs / 960 samples at 480 PPQ / 120 BPM.
        let tick_samples = (fs / 960.0) as u64;
        assert_eq!(
            back[0].kind,
            EventKind::Cue {
                name: "note60".to_string()
            }
        );
        assert!(back[0].sample.abs_diff(0) <= tick_samples);
        match &back[1].kind {
            EventKind::Param { path, value } => {
                assert_eq!(path, "cc7");
                // 7-bit wire value: 0.5 * 127 = 63.5 -> 64 -> 64/127.
                assert!(
                    (value - 0.5).abs() <= 0.5 / 127.0,
                    "cc7 came back as {value}"
                );
            }
            other => panic!("expected cc7, got {other:?}"),
        }
        assert!(back[1].sample.abs_diff(48_000) <= tick_samples);
        assert!(back.windows(2).all(|w| w[0].sample <= w[1].sample));
    }

    #[test]
    fn smf_garbage_bytes_are_rejected() {
        let fs = 48_000.0;
        assert!(import_smf(b"", fs).is_err(), "empty input");
        assert!(
            import_smf(b"not a midi file at all", fs).is_err(),
            "arbitrary text"
        );
        assert!(import_smf(&[0xFF; 128], fs).is_err(), "arbitrary bytes");
        assert!(import_smf(b"MThd", fs).is_err(), "truncated header");

        let good = build_smf_bytes(
            Timing::Metrical(u15::from(480)),
            vec![vec![note_on(0, 60, 100)]],
        );
        assert!(
            import_smf(&good[..10], fs).is_err(),
            "header cut in half still advertises 6 more bytes"
        );
        assert!(import_smf(&good, 0.0).is_err(), "zero sample rate");
        assert!(import_smf(&good, -1.0).is_err(), "negative sample rate");
        assert!(import_smf(&good, f64::NAN).is_err(), "NaN sample rate");
    }

    #[test]
    fn smf_json_lines_roundtrip_exactly() {
        let events = vec![
            Event {
                sample: 0,
                kind: EventKind::Transport {
                    playing: true,
                    beat: None,
                },
            },
            Event {
                sample: 123_456,
                kind: EventKind::Param {
                    path: "cc7".to_string(),
                    value: 0.503_937_007_874_015_7,
                },
            },
            Event {
                sample: u64::MAX,
                kind: EventKind::Cue {
                    name: "note60".to_string(),
                },
            },
            Event {
                sample: 7,
                kind: EventKind::Scene {
                    name: "quoted \"name\" \\ ünïcode".to_string(),
                },
            },
            Event {
                sample: 9,
                kind: EventKind::Param {
                    path: "cc1".to_string(),
                    value: -0.0,
                },
            },
        ];
        for ev in &events {
            let line = record_line(ev);
            assert_eq!(line, serde_json::to_string(ev).expect("serialise"));
            assert!(!line.contains('\n'), "one event per line: {line}");
            assert_eq!(parse_line(&line).as_ref(), Some(ev), "line: {line}");
        }
        // A trailing newline from a recorded file is tolerated.
        let line = record_line(&events[1]);
        assert_eq!(parse_line(&format!("{line}\n")).as_ref(), Some(&events[1]));

        assert_eq!(parse_line("not json"), None);
        assert_eq!(parse_line(""), None);
        assert_eq!(parse_line("{}"), None);
        assert_eq!(parse_line("{\"sample\": 1}"), None);
        assert_eq!(parse_line("null"), None);
    }

    #[test]
    fn smf_default_tempo_is_500ms_per_quarter() {
        // 96 ticks per quarter, one note exactly one quarter in -> 0.5 s.
        let bytes = build_smf_bytes(
            Timing::Metrical(u15::from(96)),
            vec![vec![note_on(96, 62, 64)]],
        );
        let events = import_smf(&bytes, 8_000.0).expect("import");
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].kind,
            EventKind::Cue {
                name: "note62".into()
            }
        );
        assert_eq!(events[0].sample, 4_000);
    }

    #[test]
    fn smf_tempo_map_drives_tick_to_sample_conversion() {
        let fs = 48_000.0;
        // Type 1: track 0 carries the tempo map, track 1 the note.
        // 500 000 us/quarter, then 250 000 us/quarter at beat 1.
        let bytes = build_smf_bytes(
            Timing::Metrical(u15::from(480)),
            vec![
                vec![
                    (
                        0,
                        TrackEventKind::Meta(MetaMessage::Tempo(u24::from(500_000))),
                    ),
                    (
                        480,
                        TrackEventKind::Meta(MetaMessage::Tempo(u24::from(250_000))),
                    ),
                ],
                vec![note_on(960, 60, 100)],
            ],
        );
        let events = import_smf(&bytes, fs).expect("import");
        assert_eq!(events.len(), 1);
        // Beat 1 at 500 ms + beat 2 at 250 ms = 0.75 s = 36 000 samples at 48 kHz.
        assert_eq!(events[0].sample, 36_000);
    }

    #[test]
    fn smf_parallel_tracks_are_sorted_by_sample() {
        let fs = 48_000.0;
        // Track 1 starts at wall time 0 while track 0's first event is a beat in.
        let bytes = build_smf_bytes(
            Timing::Metrical(u15::from(480)),
            vec![
                vec![note_on(480, 72, 100)],
                vec![note_on(0, 60, 100), cc(240, 1, 64)],
            ],
        );
        let events = import_smf(&bytes, fs).expect("import");
        let samples: Vec<u64> = events.iter().map(|ev| ev.sample).collect();
        assert_eq!(samples, vec![0, 12_000, 24_000]);
        assert_eq!(
            events[0].kind,
            EventKind::Cue {
                name: "note60".into()
            }
        );
        assert_eq!(
            events[1].kind,
            EventKind::Param {
                path: "cc1".into(),
                value: 64.0 / 127.0
            }
        );
        assert_eq!(
            events[2].kind,
            EventKind::Cue {
                name: "note72".into()
            }
        );
    }

    #[test]
    fn smf_skips_note_off_velocity_zero_and_other_messages() {
        let fs = 48_000.0;
        let bytes = build_smf_bytes(
            Timing::Metrical(u15::from(480)),
            vec![vec![
                (
                    0,
                    TrackEventKind::Midi {
                        channel: 0.into(),
                        message: MidiMessage::ProgramChange { program: 5.into() },
                    },
                ),
                note_on(0, 60, 0), // velocity 0 == note-off by convention
                (
                    10,
                    TrackEventKind::Midi {
                        channel: 0.into(),
                        message: MidiMessage::NoteOff {
                            key: 60.into(),
                            vel: 64.into(),
                        },
                    },
                ),
                (
                    10,
                    TrackEventKind::Midi {
                        channel: 0.into(),
                        message: MidiMessage::Aftertouch {
                            key: 60.into(),
                            vel: 70.into(),
                        },
                    },
                ),
                cc(0, 64, 127),
            ]],
        );
        let events = import_smf(&bytes, fs).expect("import");
        assert_eq!(events.len(), 1, "only the CC survives: {events:?}");
        assert_eq!(
            events[0].kind,
            EventKind::Param {
                path: "cc64".into(),
                value: 1.0
            }
        );
        // Tick 20 of 480 PPQ at 120 BPM = 20/960 s = 1000 samples at 48 kHz.
        assert_eq!(events[0].sample, 1_000);
    }

    #[test]
    fn smf_timecode_timing_uses_fixed_tick_rate() {
        let fs = 48_000.0;
        // 30 fps * 80 subframes = 2400 ticks per second: tick 2400 is one second.
        let bytes = build_smf_bytes(
            Timing::Timecode(Fps::Fps30, 80),
            vec![vec![note_on(2400, 60, 100)]],
        );
        let events = import_smf(&bytes, fs).expect("import");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].sample, 48_000);
    }

    #[test]
    fn smf_roundtrip_multiple_notes_and_controllers() {
        let fs: f64 = 44_100.0;
        let tick_samples = (fs / 960.0).round() as u64; // one tick
        let events = vec![
            Event {
                sample: 0,
                kind: EventKind::Cue {
                    name: "note36".to_string(),
                },
            },
            Event {
                sample: 441,
                kind: EventKind::Cue {
                    name: "note60".to_string(),
                },
            },
            Event {
                sample: 22_050,
                kind: EventKind::Param {
                    path: "cc1".to_string(),
                    value: 1.0,
                },
            },
            Event {
                sample: 44_100,
                kind: EventKind::Cue {
                    name: "note127".to_string(),
                },
            },
            Event {
                sample: 88_200,
                kind: EventKind::Param {
                    path: "cc64".to_string(),
                    value: 0.0,
                },
            },
        ];
        let bytes = export_smf(&events, fs).expect("export");
        let back = import_smf(&bytes, fs).expect("import");
        assert_eq!(back.len(), events.len(), "got {back:?}");
        for (sent, got) in events.iter().zip(&back) {
            let drift = sent.sample.abs_diff(got.sample);
            assert!(
                drift <= tick_samples,
                "sample drift of {drift} exceeds one tick ({tick_samples} samples)"
            );
            match (&sent.kind, &got.kind) {
                (EventKind::Cue { name: a }, EventKind::Cue { name: b }) => assert_eq!(a, b),
                (
                    EventKind::Param { path: a, value: va },
                    EventKind::Param { path: b, value: vb },
                ) => {
                    assert_eq!(a, b);
                    assert!(
                        (va - vb).abs() <= 0.5 / 127.0,
                        "{a}: {va} -> {vb} (7-bit quantisation)"
                    );
                }
                (a, b) => panic!("kind changed across the round trip: {a:?} -> {b:?}"),
            }
        }
        assert!(back.windows(2).all(|w| w[0].sample <= w[1].sample));
    }

    #[test]
    fn smf_export_skips_events_midi_cannot_carry() {
        let fs = 48_000.0;
        let events = vec![
            Event {
                sample: 0,
                kind: EventKind::Scene {
                    name: "intro".to_string(),
                },
            },
            Event {
                sample: 0,
                kind: EventKind::Transport {
                    playing: true,
                    beat: Some(1.0),
                },
            },
            Event {
                sample: 0,
                kind: EventKind::Cue {
                    name: "start".to_string(),
                },
            },
            Event {
                sample: 0,
                kind: EventKind::Cue {
                    name: "note128".to_string(),
                },
            },
            Event {
                sample: 0,
                kind: EventKind::Param {
                    path: "gain".to_string(),
                    value: 0.5,
                },
            },
            Event {
                sample: 0,
                kind: EventKind::Param {
                    path: "cc200".to_string(),
                    value: 0.5,
                },
            },
            Event {
                sample: 0,
                kind: EventKind::Cue {
                    name: "note60".to_string(),
                },
            },
        ];
        let back = import_smf(&export_smf(&events, fs).expect("export"), fs).expect("import");
        assert_eq!(
            back,
            vec![Event {
                sample: 0,
                kind: EventKind::Cue {
                    name: "note60".to_string()
                },
            }]
        );

        // An empty control track is still a valid, empty SMF.
        let empty = export_smf(&[], fs).expect("export empty");
        assert!(import_smf(&empty, fs).expect("import empty").is_empty());
    }

    #[test]
    fn smf_export_rejects_invalid_sample_rate() {
        assert!(export_smf(&[], 0.0).is_err());
        assert!(export_smf(&[], -48_000.0).is_err());
        assert!(export_smf(&[], f64::INFINITY).is_err());
        assert!(export_smf(&[], f64::NAN).is_err());
    }

    #[test]
    fn issue_19_import_smf_rejects_truncated_and_corrupt_files() {
        let fs = 48_000.0;
        let events = vec![
            Event {
                sample: 0,
                kind: EventKind::Cue {
                    name: "note60".to_string(),
                },
            },
            Event {
                sample: 24_000,
                kind: EventKind::Cue {
                    name: "note64".to_string(),
                },
            },
            Event {
                sample: 48_000,
                kind: EventKind::Param {
                    path: "cc7".to_string(),
                    value: 0.5,
                },
            },
        ];
        let good = export_smf(&events, fs).expect("export");
        assert_eq!(import_smf(&good, fs).expect("good file").len(), 3);

        // Pin the layout the corruptions below rely on: byte 22 starts the track
        // chunk, so byte 26 is the high byte of the 500 000 us/quarter tempo meta
        // (0x07A120) and byte 30 the note-on status of the second event.
        assert_eq!(&good[..4], b"MThd");
        assert_eq!(good[8..10], [0x00, 0x00], "format 0");
        assert_eq!(good[10..12], [0x00, 0x01], "one declared track");
        assert_eq!(good[26], 0x07, "tempo 500 000 us/quarter, high byte");
        assert_eq!(good[30], 0x90, "note-on status");

        // midly 0.5 (built without its `strict` feature) treats a chunk whose
        // declared length runs past EOF as if it ended at EOF, so every truncation
        // past the header used to come back Ok with a subset of the events.
        for cut in 14..good.len() {
            let got = import_smf(&good[..cut], fs);
            assert!(
                got.is_err(),
                "truncated to {cut} of {} bytes returned {:?}",
                good.len(),
                got.map(|events| events.len())
            );
        }

        // A single corrupted byte inside the tempo meta (0x07 -> 0xF4) turns
        // 500 ms/quarter into 16 s/quarter and used to reschedule every event
        // without any error; a corrupted status byte is not an event at all.
        let mut tempo_byte = good.clone();
        tempo_byte[26] = 0xF4;
        assert!(
            import_smf(&tempo_byte, fs).is_err(),
            "corrupt tempo byte 26 returned {:?}",
            import_smf(&tempo_byte, fs).map(|events| events.len())
        );
        let mut status_byte = good.clone();
        status_byte[30] = 0xF4;
        assert!(
            import_smf(&status_byte, fs).is_err(),
            "corrupt status byte 30 returned {:?}",
            import_smf(&status_byte, fs).map(|events| events.len())
        );

        // The header's track count must match the track chunks actually present.
        let mut wrong_count = good.clone();
        wrong_count[10..12].copy_from_slice(&2u16.to_be_bytes());
        assert!(
            import_smf(&wrong_count, fs).is_err(),
            "header declares 2 tracks, file carries 1"
        );
        let mut no_tracks = good.clone();
        no_tracks[10..12].copy_from_slice(&0u16.to_be_bytes());
        assert!(
            import_smf(&no_tracks, fs).is_err(),
            "header declares 0 tracks, file carries 1"
        );

        // Framing is validated against the bytes, not the header alone: a chunk
        // that overruns EOF is rejected even when the header is intact.
        let mut overrun = good.clone();
        let declared = u32::from_be_bytes(good[18..22].try_into().expect("chunk length"));
        overrun[18..22].copy_from_slice(&(declared + 1).to_be_bytes());
        assert!(
            import_smf(&overrun, fs).is_err(),
            "track chunk overruns EOF"
        );
    }

    #[test]
    fn smf_strict_validation_accepts_valid_variants() {
        // Hand-built type 0 file: running status, a text meta, a SysEx event, an
        // unknown chunk after the track, and a header chunk longer than 6 bytes.
        let mut track: Vec<u8> = Vec::new();
        track.extend_from_slice(&[0x00, 0x90, 0x3C, 0x64]); // note on, delta 0
        track.extend_from_slice(&[0x10, 0x40, 0x64]); // running status, delta 16
        track.extend_from_slice(&[0x00, 0xFF, 0x01, 0x05]); // text meta
        track.extend_from_slice(b"hello");
        track.extend_from_slice(&[0x00, 0xF0, 0x03, 0x7E, 0x7F, 0xF7]); // sysex
        track.extend_from_slice(&[0x00, 0xFF, 0x2F, 0x00]); // end of track

        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(b"MThd");
        bytes.extend_from_slice(&8u32.to_be_bytes()); // long header
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x01, 0xE0, 0xAA, 0xBB]);
        bytes.extend_from_slice(b"MTrk");
        bytes.extend_from_slice(&(track.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&track);
        bytes.extend_from_slice(b"XFIH"); // unknown chunk, skipped
        bytes.extend_from_slice(&4u32.to_be_bytes());
        bytes.extend_from_slice(&[1, 2, 3, 4]);

        let events = import_smf(&bytes, 48_000.0).expect("valid variants import");
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0].sample, 0);
        // 16 ticks at 480 PPQ / 120 BPM = 16/960 s = 800 samples at 48 kHz.
        assert_eq!(events[1].sample, 800);
    }

    #[test]
    fn smf_clamps_out_of_range_controller_values() {
        let fs = 48_000.0;
        let events = vec![
            Event {
                sample: 0,
                kind: EventKind::Param {
                    path: "cc11".to_string(),
                    value: 2.5,
                },
            },
            Event {
                sample: 48_000,
                kind: EventKind::Param {
                    path: "cc12".to_string(),
                    value: -1.0,
                },
            },
        ];
        let back = import_smf(&export_smf(&events, fs).expect("export"), fs).expect("import");
        assert_eq!(
            back,
            vec![
                Event {
                    sample: 0,
                    kind: EventKind::Param {
                        path: "cc11".to_string(),
                        value: 1.0
                    }
                },
                Event {
                    sample: 48_000,
                    kind: EventKind::Param {
                        path: "cc12".to_string(),
                        value: 0.0
                    }
                },
            ]
        );
    }
}
