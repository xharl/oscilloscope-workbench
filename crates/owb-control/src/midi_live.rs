//! Live MIDI input.
//!
//! `midir` opens a MIDI input port and hands raw byte slices to a callback; this module
//! turns that stream into events: bytes -> [`crate::midi::parse_bytes`] ->
//! [`crate::midi::ControlMap::translate`] -> [`EventQueue`].
//!
//! CONTRACT (frozen signatures — replace the `todo!()` bodies and add tests in this file).
//!
//! # Split messages
//!
//! A port delivers whatever bytes happened to arrive, so one message can span two
//! callbacks: `0x90 0x3C 0x7F` may show up as `0x90 0x3C` and then `0x7F`.
//! [`crate::midi::parse_bytes`] is a pure function of a byte slice: it reports the
//! messages it could decode but not how many bytes it consumed, nor the running
//! status left in effect at the end. Parsing each fragment on its own would
//! therefore drop the truncated tail — and, worse, drop a message that relies on
//! running status (`0x90 0x3C 0x7F 0x3E` split after `0x7F` leaves `0x3E 0x7F`
//! with no status byte of its own, which parses as stray data bytes).
//!
//! Every source here keeps the *unterminated* message of the previous poll and
//! prepends it to the new bytes before parsing: at most the channel-voice status
//! byte still in effect plus the data bytes accumulated for it (never more than
//! one, since two complete a message). [`unfinished_tail`] is that rule, derived
//! from the framing documented in [`crate::midi`] — `midi.rs` itself is unchanged.
//! Re-joining the carry with the next fragment parses exactly like the contiguous
//! stream, so `poll` boundaries are invisible to the control map.
//!
//! # Two drains, one stream
//!
//! A port hands out bytes; there are two ways to consume them:
//!
//! * [`MidiSource::poll`] — translated *control events* for a [`EventQueue`](crate::queue::EventQueue):
//! only a bound note-on / control-change becomes an event, so `Clock`, `Start`,
//! `Continue` and `Stop` are dropped there (`ControlMap::translate` has no
//! event for them).
//! * `drain_messages` (on [`MidirSource`] and [`ByteSource`]) — the parsed
//! [`MidiMsg`]s themselves, transport bytes included, for a caller that drives
//! a transport (a `Session` on a MIDI clock) or does its own translation.
//!
//! Both apply the same split-message carry rule, so the messages of a stream do
//! not depend on where a drain boundary falls. They also share the one carry, and
//! a drain takes the bytes: read a given source one way per turn, not both.

use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use midir::{Ignore, MidiInput, MidiInputConnection};

use crate::event::Event;
use crate::midi::{parse_bytes, ControlMap, MidiMsg};
use crate::queue::EventQueue;

/// A source of control events (testable without hardware).
pub trait MidiSource {
    /// Drain whatever bytes/messages are pending, translate them through `map`, stamp
    /// each event with `clock()`, push to `queue`. Returns the number of events pushed.
    ///
    /// A message split across two calls is completed on the later one: the
    /// not-yet-complete tail is retained, not dropped (see the module docs).
    fn poll(&mut self, queue: &EventQueue, map: &ControlMap, clock: &dyn Fn() -> u64) -> usize;
}

/// A `midir` input connection (ALSA sequencer on Linux). Creating one needs a MIDI port
/// on the host; `open` returns `Err(String)` when there is none (a headless container).
pub struct MidirSource {
    /// Dropping the connection closes the port, so it is held for the source's
    /// lifetime. Its payload type is the shared buffer below.
    _connection: MidiInputConnection<Arc<Mutex<Vec<u8>>>>,
    /// Bytes appended by midir's callback thread, drained by `poll`.
    buf: Arc<Mutex<Vec<u8>>>,
    /// Unterminated message carried over from the previous `poll` (<= 2 bytes).
    carry: Vec<u8>,
}

impl MidirSource {
    /// List the available input port names.
    pub fn ports() -> Result<Vec<String>, String> {
        let input = MidiInput::new("owb")
            .map_err(|e| format!("no MIDI input ports: MIDI subsystem unavailable ({e})"))?;
        let mut names = Vec::with_capacity(input.port_count());
        for port in input.ports() {
            let name = input
                .port_name(&port)
                .map_err(|e| format!("MIDI input port has no usable name: {e}"))?;
            names.push(name);
        }
        Ok(names)
    }

    /// Open the port named `port`, or the first available when `None`. Returns the source
    /// and the port name that was opened.
    ///
    /// # Errors
    ///
    /// Returns `Err` — never panics — when MIDI is unavailable, when the host has
    /// no input port at all (a normal condition in a container), when `port` names
    /// nothing, or when `midir` refuses the connection. Every message mentions
    /// "port" so a UI can show it verbatim.
    pub fn open(port: Option<&str>) -> Result<(Self, String), String> {
        let mut input = MidiInput::new("owb")
            .map_err(|e| format!("no MIDI input ports: MIDI subsystem unavailable ({e})"))?;
        // Deliver everything, SysEx and clock included: `parse_bytes` decides what
        // matters and silently ignores the rest.
        input.ignore(Ignore::None);

        let ports = input.ports();
        if ports.is_empty() {
            return Err("no MIDI input ports: no MIDI device is connected".to_string());
        }

        let chosen = match port {
            Some(want) => {
                let mut found = None;
                for candidate in &ports {
                    if input.port_name(candidate).as_deref() == Ok(want) {
                        found = Some(candidate.clone());
                        break;
                    }
                }
                found.ok_or_else(|| {
                    let mut available: Vec<String> = ports
                        .iter()
                        .filter_map(|p| input.port_name(p).ok())
                        .collect();
                    available.sort();
                    format!("no MIDI input port named {want:?} (available: {available:?})")
                })?
            }
            None => ports[0].clone(),
        };
        let name = input
            .port_name(&chosen)
            .map_err(|e| format!("MIDI input port has no usable name: {e}"))?;

        // The callback runs on midir's own thread, not the audio thread, so a
        // mutex is fine here; nothing on the render path touches it.
        let buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let callback_buf = Arc::clone(&buf);
        let connection = input
            .connect(
                &chosen,
                "owb-in",
                move |_timestamp, message, buf: &mut Arc<Mutex<Vec<u8>>>| {
                    // A poisoned lock only means an earlier callback panicked;
                    // keep appending rather than panicking on this thread too.
                    let mut pending = buf.lock().unwrap_or_else(|poison| poison.into_inner());
                    pending.extend_from_slice(message);
                },
                callback_buf,
            )
            .map_err(|e| format!("failed to open MIDI input port {name:?}: {e}"))?;

        Ok((
            Self {
                _connection: connection,
                buf,
                carry: Vec::new(),
            },
            name,
        ))
    }

    /// The bytes delivered since the last drain, preceded by the carried-over tail of the
    /// previous one; stores the new tail. Both drains of this source go through here, so a
    /// message split across two drains is completed by whichever one sees its last byte.
    fn take_bytes(&mut self) -> Vec<u8> {
        let pending = {
            let mut pending = self.buf.lock().unwrap_or_else(|poison| poison.into_inner());
            // `mem::take` moves the bytes out and leaves the callback's buffer empty and
            // allocated: no lock is held while parsing.
            std::mem::take(&mut *pending)
        };
        frame_fragment(&mut self.carry, &pending)
    }

    /// Drain the port's parsed messages since the last drain — `Clock`, `Start`, `Continue`
    /// and `Stop` included, which [`MidiSource::poll`] cannot report because
    /// [`ControlMap::translate`](crate::midi::ControlMap::translate) has no event for them.
    ///
    /// Never blocks and never panics. A message split across two drains is completed on the
    /// later one (the same carry rule as `poll`, see the module docs). Read a source one way
    /// per turn: `poll` and `drain_messages` share the carry and each takes the pending bytes.
    pub fn drain_messages(&mut self) -> Vec<MidiMsg> {
        let bytes = self.take_bytes();
        parse_bytes(&bytes)
    }
}

impl MidiSource for MidirSource {
    fn poll(&mut self, queue: &EventQueue, map: &ControlMap, clock: &dyn Fn() -> u64) -> usize {
        let bytes = self.take_bytes();
        drain_into(&bytes, queue, map, clock)
    }
}

/// A byte-stream source for tests and file replay: feeds `parse_bytes` from a buffer in
/// arbitrary chunk sizes, keeping partial messages across drains.
pub struct ByteSource {
    pub(crate) buf: Vec<u8>,
    pub(crate) pos: usize,
    /// Most bytes released per drain; 0 = everything at once.
    chunk: usize,
    /// Unterminated message carried over from the previous drain (<= 2 bytes).
    carry: Vec<u8>,
}

impl ByteSource {
    pub fn new(bytes: &[u8]) -> Self {
        Self::chunked(bytes, 0)
    }

    /// Feed only the next `chunk` bytes on each `poll` (0 = everything at once).
    pub fn chunked(bytes: &[u8], chunk: usize) -> Self {
        Self {
            buf: bytes.to_vec(),
            pos: 0,
            chunk,
            carry: Vec::new(),
        }
    }

    /// The next chunk (all of it when `chunk` is 0), preceded by the carried-over tail of the
    /// previous one; stores the new tail.
    fn take_bytes(&mut self) -> Vec<u8> {
        let end = if self.chunk == 0 {
            self.buf.len()
        } else {
            self.pos.saturating_add(self.chunk).min(self.buf.len())
        };
        let bytes = frame_fragment(&mut self.carry, &self.buf[self.pos..end]);
        self.pos = end;
        bytes
    }

    /// Drain the next chunk as parsed messages — the in-memory counterpart of
    /// [`MidirSource::drain_messages`], with the same split-message carry rule, so a clock
    /// stream can be driven without hardware (tests, file replay).
    ///
    /// Read a source one way per turn: `poll` and `drain_messages` share the carry and each
    /// takes the next chunk.
    pub fn drain_messages(&mut self) -> Vec<MidiMsg> {
        let bytes = self.take_bytes();
        parse_bytes(&bytes)
    }
}

impl MidiSource for ByteSource {
    fn poll(&mut self, queue: &EventQueue, map: &ControlMap, clock: &dyn Fn() -> u64) -> usize {
        let bytes = self.take_bytes();
        drain_into(&bytes, queue, map, clock)
    }
}

/// Convenience: the raw MIDI messages of `bytes` — exactly what one `drain_messages` of a
/// source holding the whole stream returns — with no socket, no chunking and no carry.
pub fn messages_from_bytes(bytes: &[u8]) -> Vec<MidiMsg> {
    parse_bytes(bytes)
}

/// Convenience: translate raw MIDI bytes to events with `map` (no socket, no queue).
pub fn bytes_to_events(bytes: &[u8], map: &ControlMap) -> Vec<Event> {
    parse_bytes(bytes)
        .iter()
        .filter_map(|msg| map.translate(msg))
        .map(|kind| Event { sample: 0, kind })
        .collect()
}

// ------------------------------------------------------------------------ CcTap

/// MIDI channels the tap indexes (0–15).
pub const CC_CHANNELS: usize = 16;
/// Control-change numbers per channel (0–127).
pub const CC_NUMBERS: usize = 128;
/// Total slots of the latest-value table: 16 channels × 128 CCs.
pub const CC_SLOTS: usize = CC_CHANNELS * CC_NUMBERS;

/// Sentinel stored in a slot that has never received a control change.
const CC_NEVER_SEEN: u16 = u16::MAX;

/// The slot of `(channel, cc)` in the latest-value table.
#[inline]
fn cc_index(channel: u8, cc: u8) -> usize {
    usize::from(channel) * CC_NUMBERS + usize::from(cc)
}

/// A lock-free, allocation-free tap for the latest value of every MIDI CC.
///
/// `midir`'s callback thread — or any producer that drains a [`MidiPump`] — feeds
/// parsed messages into [`absorb`](CcTap::absorb): each `MidiMsg::ControlChange`
/// writes its 7-bit value into a fixed `[AtomicU16; 2048]` table (16 channels × 128 CC
/// numbers; `u16::MAX` means "never seen") and bumps a generation counter. A render or
/// audio thread samples [`latest`](CcTap::latest) at the top of its tick: no lock, no
/// allocation, no debounce and no extra thread hop.
///
/// Bindings ignore the MIDI channel (the same rule as
/// [`ControlMap`](crate::midi::ControlMap)): [`latest_any`](CcTap::latest_any) answers
/// the value of a CC on whichever channel wrote it most recently, using the per-slot
/// sequence number.
///
/// The type is `Send + Sync` and every method takes `&self`, so one tap can be shared
/// between the thread that drains MIDI and the thread that renders frames or audio.
pub struct CcTap {
    /// Latest 7-bit value per `(channel, cc)`; [`CC_NEVER_SEEN`] until written.
    values: [AtomicU16; CC_SLOTS],
    /// Sequence number of the last write to each slot (`0` = never written).
    last_seq: [AtomicU64; CC_SLOTS],
    /// Global count of control-change writes (the generation/sequence counter).
    seq: AtomicU64,
}

impl CcTap {
    /// An empty tap: no control change has been seen yet.
    pub const fn new() -> Self {
        Self {
            values: [const { AtomicU16::new(CC_NEVER_SEEN) }; CC_SLOTS],
            last_seq: [const { AtomicU64::new(0) }; CC_SLOTS],
            seq: AtomicU64::new(0),
        }
    }

    /// Absorb one parsed message. Only `MidiMsg::ControlChange` is recorded; clock,
    /// transport, notes and every other message leave the tap — and its sequence
    /// counter — untouched.
    ///
    /// Lock-free and allocation-free (the hot path). An out-of-range channel or
    /// controller number is ignored rather than panicking; a value above 127 saturates
    /// to 127.
    pub fn absorb(&self, msg: &MidiMsg) {
        if let MidiMsg::ControlChange { channel, cc, value } = *msg {
            self.store(channel, cc, value);
        }
    }

    /// Absorb a batch of drained messages in order — the counterpart of
    /// `drain_messages()` on [`MidirSource`] / [`ByteSource`].
    pub fn absorb_messages(&self, msgs: &[MidiMsg]) {
        for msg in msgs {
            self.absorb(msg);
        }
    }

    /// Drain `source` and absorb every message it yields.
    ///
    /// The drain itself allocates the parsed-message `Vec` (on the consumer thread);
    /// [`absorb`](CcTap::absorb) stays allocation-free. Messages are absorbed in stream
    /// order, so the last CC of a batch is the one [`latest`](CcTap::latest) reports.
    pub fn drain_from(&self, source: &mut impl MidiPump) {
        let msgs = source.drain_messages();
        self.absorb_messages(&msgs);
    }

    /// The latest value of `(channel, cc)`, or `None` when that control has never been
    /// seen. An out-of-range channel or controller number answers `None`.
    pub fn latest(&self, channel: u8, cc: u8) -> Option<u8> {
        if usize::from(channel) >= CC_CHANNELS || usize::from(cc) >= CC_NUMBERS {
            return None;
        }
        match self.values[cc_index(channel, cc)].load(Ordering::Acquire) {
            CC_NEVER_SEEN => None,
            value => Some(value as u8),
        }
    }

    /// The latest value of `cc` on any channel: when several channels have sent the
    /// same controller number, the most recent write wins. `None` when no channel has
    /// sent it.
    pub fn latest_any(&self, cc: u8) -> Option<u8> {
        if usize::from(cc) >= CC_NUMBERS {
            return None;
        }
        let mut newest: Option<(u64, u8)> = None;
        for channel in 0..CC_CHANNELS as u8 {
            let index = cc_index(channel, cc);
            let seq = self.last_seq[index].load(Ordering::Acquire);
            if seq == 0 {
                continue;
            }
            if newest.map_or(true, |(newest_seq, _)| seq > newest_seq) {
                let value = self.values[index].load(Ordering::Acquire);
                if value != CC_NEVER_SEEN {
                    newest = Some((seq, value as u8));
                }
            }
        }
        newest.map(|(_, value)| value)
    }

    /// The number of control-change writes since the tap was created — the global
    /// generation/sequence counter. Only CC messages bump it.
    pub fn sequence(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// The sequence number of the last write to `(channel, cc)` (`0` = never written),
    /// for change detection against an earlier [`sequence`](CcTap::sequence) reading or
    /// another slot.
    pub fn last_sequence(&self, channel: u8, cc: u8) -> u64 {
        if usize::from(channel) >= CC_CHANNELS || usize::from(cc) >= CC_NUMBERS {
            return 0;
        }
        self.last_seq[cc_index(channel, cc)].load(Ordering::Acquire)
    }

    /// Record one control-change write.
    fn store(&self, channel: u8, cc: u8, value: u8) {
        if usize::from(channel) >= CC_CHANNELS || usize::from(cc) >= CC_NUMBERS {
            return;
        }
        let index = cc_index(channel, cc);
        // Unique and monotonically increasing per write; 0 stays "never written".
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        self.values[index].store(u16::from(value.min(127)), Ordering::Release);
        self.last_seq[index].store(seq, Ordering::Release);
    }
}

impl Default for CcTap {
    fn default() -> Self {
        Self::new()
    }
}

/// A source whose `drain_messages` yields parsed [`MidiMsg`]s — [`MidirSource`] and
/// [`ByteSource`], so [`CcTap::drain_from`] works with hardware or scripted bytes.
pub trait MidiPump {
    /// Drain whatever messages are pending (see the module docs for the carry rule).
    fn drain_messages(&mut self) -> Vec<MidiMsg>;
}

impl MidiPump for MidirSource {
    fn drain_messages(&mut self) -> Vec<MidiMsg> {
        MidirSource::drain_messages(self)
    }
}

impl MidiPump for ByteSource {
    fn drain_messages(&mut self) -> Vec<MidiMsg> {
        ByteSource::drain_messages(self)
    }
}

/// Number of data bytes that complete a channel-voice message with `status`.
///
/// Mirrors the helper of the same name inside [`crate::midi`], which is private and
/// frozen; the framer below needs the same rule (`0xCn`/`0xDn` take one data byte,
/// every other channel-voice message two).
fn voice_data_len(status: u8) -> usize {
    match status & 0xF0 {
        0xC0 | 0xD0 => 1,
        _ => 2,
    }
}

/// Join the carried-over tail of the previous drain with `fresh`, store the new tail in
/// `carry`, and return the bytes to parse.
///
/// Every drain (`poll` and `drain_messages`, on both sources) goes through this, so the
/// split-message rule is applied identically however a stream is read.
fn frame_fragment(carry: &mut Vec<u8>, fresh: &[u8]) -> Vec<u8> {
    let mut bytes = std::mem::take(carry);
    bytes.extend_from_slice(fresh);
    *carry = unfinished_tail(&bytes);
    bytes
}

/// The bytes of an unterminated message at the end of `bytes`, or empty when the
/// stream ends on a message boundary.
///
/// [`parse_bytes`] cannot report the running status it ends with, so this replays
/// its framing rules — realtime bytes never disturb a partial message, any other
/// status byte abandons one, SysEx payloads are skipped, stray data bytes are
/// dropped — and returns the one message that is still in progress: the status
/// byte in effect plus its accumulated data byte, if any. Prepending that to the
/// next fragment makes the next parse see the contiguous stream.
fn unfinished_tail(bytes: &[u8]) -> Vec<u8> {
    // Channel-voice status in effect, if any.
    let mut running: Option<u8> = None;
    // Data bytes accumulated for the message being assembled.
    let mut data = [0u8; 2];
    let mut data_len = 0usize;
    // Inside a SysEx dump: its payload bytes are not data bytes.
    let mut in_sysex = false;

    for &b in bytes {
        // Realtime: allowed anywhere, never cancels running status or data.
        if b >= 0xF8 {
            continue;
        }
        if b >= 0x80 {
            in_sysex = b == 0xF0;
            running = if b <= 0xEF { Some(b) } else { None };
            data_len = 0;
            continue;
        }
        if in_sysex {
            continue;
        }
        let Some(status) = running else {
            continue;
        };
        data[data_len] = b;
        data_len += 1;
        if data_len == voice_data_len(status) {
            data_len = 0;
        }
    }

    // A channel-voice status is still in effect across the boundary, so it has to
    // travel with the data bytes: without it the next fragment would parse as
    // stray data. Keeping it when no data byte is pending is required too — the
    // following message then continues under running status.
    let mut tail = Vec::with_capacity(2);
    if let Some(status) = running {
        tail.push(status);
        tail.extend_from_slice(&data[..data_len]);
    }
    tail
}

/// Parse `bytes`, translate every message through `map`, stamp it with `clock()`
/// and push it to `queue`; returns the number of events actually queued.
///
/// A full queue stops the drain (`EventQueue::push` never blocks); the rest of the
/// batch is dropped rather than overwriting older events, so the count can be
/// smaller than the number of bound messages in the batch.
fn drain_into(
    bytes: &[u8],
    queue: &EventQueue,
    map: &ControlMap,
    clock: &dyn Fn() -> u64,
) -> usize {
    let mut pushed = 0;
    for msg in parse_bytes(bytes) {
        let Some(kind) = map.translate(&msg) else {
            continue;
        };
        // One clock read per event; a clock that only moves between blocks stamps
        // a whole batch alike, which is what a block-boundary poll wants.
        let event = Event {
            sample: clock(),
            kind,
        };
        if !queue.push(event) {
            break;
        }
        pushed += 1;
    }
    pushed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::EventKind;
    use crate::midi::Target;

    fn cue(name: &str) -> Target {
        Target::Cue {
            name: name.to_string(),
        }
    }

    fn param(path: &str, min: f64, max: f64) -> Target {
        Target::Param {
            path: path.to_string(),
            min,
            max,
        }
    }

    fn kinds(events: &[Event]) -> Vec<EventKind> {
        events.iter().map(|e| e.kind.clone()).collect()
    }

    // ---- ByteSource: whole buffer ----------------------------------------------

    #[test]
    fn byte_source_whole_buffer_emits_one_cue() {
        // Acceptance case: note-on 60 (bound) followed by a running-status note-on
        // 62 (unbound), so exactly one Cue comes out.
        let mut map = ControlMap::new();
        map.bind_note(60, cue("hit"));
        let queue = EventQueue::new(8);
        let mut source = ByteSource::new(&[0x90, 0x3C, 0x7F, 0x3E, 0x7F]);

        assert_eq!(source.poll(&queue, &map, &|| 480), 1);
        assert_eq!(
            queue.pop(),
            Some(Event {
                sample: 480,
                kind: EventKind::Cue {
                    name: "hit".to_string()
                }
            })
        );
        assert_eq!(queue.pop(), None);
        // Drained: polling again is silent and harmless.
        assert_eq!(source.poll(&queue, &map, &|| 480), 0);
        assert_eq!(source.poll(&queue, &map, &|| 480), 0);
    }

    #[test]
    fn byte_source_empty_buffer_is_silent() {
        let mut map = ControlMap::new();
        map.bind_note(60, cue("hit"));
        let queue = EventQueue::new(4);
        let mut source = ByteSource::new(&[]);
        assert_eq!(source.poll(&queue, &map, &|| 0), 0);
        assert!(queue.is_empty());
    }

    // ---- ByteSource: chunked feeds ---------------------------------------------

    #[test]
    fn byte_source_chunked_by_one_keeps_partial_message() {
        // Acceptance case: the same stream one byte per poll. The event can only
        // appear on the third poll; the earlier ones see a partial message.
        let mut map = ControlMap::new();
        map.bind_note(60, cue("hit"));
        let queue = EventQueue::new(8);
        let mut source = ByteSource::chunked(&[0x90, 0x3C, 0x7F, 0x3E, 0x7F], 1);

        let mut per_poll = Vec::new();
        for _ in 0..5 {
            per_poll.push(source.poll(&queue, &map, &|| 7));
        }
        assert_eq!(
            per_poll,
            vec![0, 0, 1, 0, 0],
            "the note completes on the third byte, not earlier"
        );

        let events: Vec<Event> = std::iter::from_fn(|| queue.pop()).collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].sample, 7);
        assert_eq!(
            events[0].kind,
            EventKind::Cue {
                name: "hit".to_string()
            }
        );
        // Nothing left after the buffer is consumed.
        assert_eq!(source.poll(&queue, &map, &|| 7), 0);
    }

    #[test]
    fn byte_source_chunked_keeps_running_status_across_polls() {
        // Both notes share the one status byte at the head of the stream. A parser
        // per chunk would see the second note's data bytes as stray and lose it.
        let mut map = ControlMap::new();
        map.bind_note(60, cue("a"));
        map.bind_note(62, cue("b"));
        let queue = EventQueue::new(8);
        // Chunks of 2: [90 3C] [7F 3E] [7F].
        let mut source = ByteSource::chunked(&[0x90, 0x3C, 0x7F, 0x3E, 0x7F], 2);

        let mut pushed = 0;
        for _ in 0..3 {
            pushed += source.poll(&queue, &map, &|| 0);
        }
        assert_eq!(pushed, 2, "both notes must survive the chunk boundaries");

        let events: Vec<Event> = std::iter::from_fn(|| queue.pop()).collect();
        assert_eq!(
            kinds(&events),
            vec![
                EventKind::Cue {
                    name: "a".to_string()
                },
                EventKind::Cue {
                    name: "b".to_string()
                },
            ],
            "events must keep stream order"
        );
    }

    #[test]
    fn byte_source_chunk_zero_feeds_everything_at_once() {
        let mut map = ControlMap::new();
        map.bind_note(60, cue("hit"));
        let queue = EventQueue::new(4);
        // `chunked(.., 0)` is documented as "all at once", i.e. the same as `new`.
        let mut chunked = ByteSource::chunked(&[0x90, 60, 100], 0);
        let mut whole = ByteSource::new(&[0x90, 60, 100]);
        assert_eq!(chunked.poll(&queue, &map, &|| 1), 1);
        assert_eq!(whole.poll(&queue, &map, &|| 1), 1);
        assert_eq!(chunked.poll(&queue, &map, &|| 1), 0);
    }

    #[test]
    fn byte_source_chunked_retains_a_lone_status_byte() {
        // Split between the status byte and its data: the status must be carried
        // over, otherwise both data bytes would be stray.
        let mut map = ControlMap::new();
        map.bind_note(60, cue("hit"));
        let queue = EventQueue::new(4);
        let mut source = ByteSource::chunked(&[0x90, 0x3C, 0x7F], 1);

        assert_eq!(source.poll(&queue, &map, &|| 0), 0);
        assert_eq!(source.poll(&queue, &map, &|| 0), 0);
        assert_eq!(source.poll(&queue, &map, &|| 0), 1);
        assert!(matches!(
            queue.pop().map(|e| e.kind),
            Some(EventKind::Cue { .. })
        ));
    }

    #[test]
    fn byte_source_chunked_control_change_scales_param() {
        // Acceptance case: CC 7 value 64 -> Param over [0, 1] is 64/127 ~= 0.504.
        let mut map = ControlMap::new();
        map.bind_cc(7, param("scan.n", 0.0, 1.0));
        let queue = EventQueue::new(4);
        let mut source = ByteSource::chunked(&[0xB0, 0x07, 0x40], 1);

        let mut pushed = 0;
        for _ in 0..3 {
            pushed += source.poll(&queue, &map, &|| 96);
        }
        assert_eq!(pushed, 1);
        match queue.pop() {
            Some(Event {
                sample: 96,
                kind: EventKind::Param { path, value },
            }) => {
                assert_eq!(path, "scan.n");
                assert!((value - 0.5).abs() < 0.01, "value {value} is not ~0.5");
            }
            other => panic!("expected one Param event at sample 96, got {other:?}"),
        }
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn byte_source_pushes_several_events_in_one_poll() {
        let mut map = ControlMap::new();
        map.bind_cc(7, param("scan.n", 0.0, 1.0));
        map.bind_note(60, cue("hit"));
        let queue = EventQueue::new(8);
        let mut source = ByteSource::new(&[0xB0, 7, 0, 0xB0, 7, 64, 0x90, 60, 127]);

        assert_eq!(source.poll(&queue, &map, &|| 4), 3);
        let events: Vec<Event> = std::iter::from_fn(|| queue.pop()).collect();
        assert_eq!(
            kinds(&events),
            vec![
                EventKind::Param {
                    path: "scan.n".to_string(),
                    value: 0.0
                },
                EventKind::Param {
                    path: "scan.n".to_string(),
                    value: 64.0 / 127.0
                },
                EventKind::Cue {
                    name: "hit".to_string()
                },
            ]
        );
        assert!(events.iter().all(|e| e.sample == 4));
    }

    #[test]
    fn byte_source_full_queue_reports_what_it_pushed() {
        // A full queue must not panic or overwrite: the count reflects the pushes
        // that succeeded.
        let mut map = ControlMap::new();
        map.bind_note(60, cue("hit"));
        let queue = EventQueue::new(2);
        let mut source = ByteSource::new(&[0x90, 60, 100, 60, 100, 60, 100]);
        assert_eq!(source.poll(&queue, &map, &|| 0), 2);
        assert_eq!(source.poll(&queue, &map, &|| 0), 0);
        assert_eq!(queue.len(), 2);
    }

    // ---- bytes_to_events ------------------------------------------------------

    #[test]
    fn bytes_to_events_ignores_unbound_and_velocity_zero() {
        // Acceptance case: unbound notes and a velocity-0 note-on (a note-off) are
        // invisible; a bound note-off never triggers either.
        let mut map = ControlMap::new();
        map.bind_note(60, cue("hit"));
        let bytes = [
            0x90, 60, 100, // bound note-on -> Cue
            0x91, 61, 100, // unbound
            0x92, 60, 0, // velocity 0: a note-off
            0x80, 60, 64, // explicit note-off
        ];
        assert_eq!(
            bytes_to_events(&bytes, &map),
            vec![Event {
                sample: 0,
                kind: EventKind::Cue {
                    name: "hit".to_string()
                }
            }]
        );
    }

    #[test]
    fn bytes_to_events_has_no_clock_and_ignores_realtime() {
        let mut map = ControlMap::new();
        map.bind_note(60, cue("hit"));
        map.bind_cc(7, param("gain", 0.0, 1.0));
        // Clock between the two messages changes nothing and adds no event.
        let bytes = [0x90, 60, 100, 0xF8, 0xB0, 7, 127];
        let events = bytes_to_events(&bytes, &map);
        assert_eq!(
            kinds(&events),
            vec![
                EventKind::Cue {
                    name: "hit".to_string()
                },
                EventKind::Param {
                    path: "gain".to_string(),
                    value: 1.0
                },
            ]
        );
        assert!(
            events.iter().all(|e| e.sample == 0),
            "no clock: sample is 0"
        );
        assert!(bytes_to_events(&[], &map).is_empty());
        assert!(bytes_to_events(&[0xF8, 0xFA, 0xFC], &map).is_empty());
    }

    // ---- partial-message framer -----------------------------------------------

    #[test]
    fn unfinished_tail_matches_parse_bytes_framing() {
        // Nothing in progress.
        assert_eq!(unfinished_tail(&[]), Vec::<u8>::new());
        assert_eq!(unfinished_tail(&[0x90, 60, 100]), vec![0x90]);
        assert_eq!(unfinished_tail(&[0xB0, 7, 64]), vec![0xB0]);
        // Status byte with no data yet, and status + one data byte.
        assert_eq!(unfinished_tail(&[0x90]), vec![0x90]);
        assert_eq!(unfinished_tail(&[0x90, 60]), vec![0x90, 60]);
        // A one-data-byte message completes immediately; only its status remains.
        assert_eq!(unfinished_tail(&[0xC0, 5]), vec![0xC0]);
        // Realtime bytes are self-contained and never disturb a partial message.
        assert_eq!(unfinished_tail(&[0x90, 0xF8]), vec![0x90]);
        assert_eq!(unfinished_tail(&[0x90, 60, 0xF8]), vec![0x90, 60]);
        assert_eq!(unfinished_tail(&[0xF8, 0xFA]), Vec::<u8>::new());
        // SysEx and system common cancel running status and leave nothing behind.
        assert_eq!(unfinished_tail(&[0xF0, 0x7E, 0x01]), Vec::<u8>::new());
        assert_eq!(
            unfinished_tail(&[0x90, 60, 100, 0xF0, 0x01]),
            Vec::<u8>::new()
        );
        assert_eq!(unfinished_tail(&[0xF6]), Vec::<u8>::new());
        // A status byte mid-message abandons the partial data.
        assert_eq!(unfinished_tail(&[0x90, 60, 0x80]), vec![0x80]);
    }

    #[test]
    fn chunked_stream_matches_whole_buffer_parse() {
        // Property: however a stream is split, the events are the same as parsing
        // it in one go. This is what the carry exists for; random bytes exercise
        // SysEx, system common, realtime and running status together.
        let mut map = ControlMap::new();
        map.bind_note(60, cue("a"));
        map.bind_note(62, cue("b"));
        map.bind_note(
            64,
            Target::Scene {
                name: "s".to_string(),
            },
        );
        map.bind_cc(7, param("scan.n", 0.0, 1.0));
        map.bind_cc(64, cue("hold"));

        // Deterministic LCG (no RNG dependency), same generator style as midi.rs.
        let mut state: u32 = 0x00C0_FFEE;
        let mut next = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as u8
        };

        for case in 0..200u32 {
            let len = (next() % 24) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| next()).collect();
            let chunk = 1 + (next() % 5) as usize;

            let whole = bytes_to_events(&bytes, &map);
            let queue = EventQueue::new(64);
            let mut source = ByteSource::chunked(&bytes, chunk);
            let mut pushed = 0;
            // Enough polls to consume the buffer, plus one to prove it goes quiet.
            for _ in 0..(len + chunk) / chunk + 1 {
                pushed += source.poll(&queue, &map, &|| 0);
            }
            let got: Vec<Event> = std::iter::from_fn(|| queue.pop()).collect();
            assert_eq!(got.len(), pushed, "case {case}: count must match the queue");
            assert_eq!(
                got, whole,
                "case {case}: chunk {chunk} of {bytes:02X?} diverged from a whole-buffer parse"
            );
        }
    }

    // ---- raw message drain -----------------------------------------------------

    /// Read `calls` chunks of `source` as messages and concatenate them.
    fn drain_all(source: &mut ByteSource, calls: usize) -> Vec<MidiMsg> {
        let mut out = Vec::new();
        for _ in 0..calls {
            out.extend(source.drain_messages());
        }
        out
    }

    #[test]
    fn drain_messages_script_is_start_then_every_clock() {
        // Acceptance case: a clock stream one byte per drain. `Start` first, then every clock
        // in stream order — none may be dropped at a chunk boundary.
        let mut bytes = vec![0xFAu8];
        bytes.extend_from_slice(&[0xF8; 8]);
        let mut source = ByteSource::chunked(&bytes, 1);

        let messages = drain_all(&mut source, bytes.len());
        let mut want = vec![MidiMsg::Start];
        want.extend_from_slice(&[MidiMsg::Clock; 8]);
        assert_eq!(messages, want, "Start then eight Clocks, in order");
        // Drained: further drains are silent.
        assert!(source.drain_messages().is_empty());
        assert!(source.drain_messages().is_empty());
    }

    #[test]
    fn drain_messages_clock_inside_a_note_on_leaves_the_note_intact() {
        // A clock byte arrives between the data bytes of a note-on (legal MIDI: realtime may
        // interrupt any message). One byte per drain: the clock is reported where it arrived
        // and the note still completes with its own note number and velocity.
        let mut source = ByteSource::chunked(&[0x90, 0x3C, 0xF8, 0x7F, 0xF8], 1);

        assert_eq!(
            drain_all(&mut source, 5),
            vec![
                MidiMsg::Clock,
                MidiMsg::NoteOn {
                    channel: 0,
                    note: 60,
                    velocity: 127
                },
                MidiMsg::Clock,
            ],
            "the realtime byte is reported in order and the note survives it"
        );
    }

    #[test]
    fn drain_messages_keeps_running_status_across_drains() {
        // Both notes share the one status byte at the head of the stream; a per-chunk parser
        // would see the second note's data bytes as stray and lose it.
        let mut source = ByteSource::chunked(&[0x90, 0x3C, 0x7F, 0x3E, 0x7F], 2);
        let messages = drain_all(&mut source, 3);
        assert_eq!(
            messages,
            vec![
                MidiMsg::NoteOn {
                    channel: 0,
                    note: 60,
                    velocity: 127
                },
                MidiMsg::NoteOn {
                    channel: 0,
                    note: 62,
                    velocity: 127
                },
            ]
        );
    }

    #[test]
    fn drain_messages_chunked_matches_a_whole_buffer_parse() {
        // Property: however a stream is split, the messages a source hands out are the
        // messages of the contiguous stream — the carry rule, over random bytes (SysEx,
        // system common, realtime and running status all included).
        let mut state: u32 = 0x00C0_FFEE;
        let mut next = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as u8
        };

        for case in 0..200u32 {
            let len = (next() % 24) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| next()).collect();
            let chunk = 1 + (next() % 5) as usize;

            let mut source = ByteSource::chunked(&bytes, chunk);
            // Enough drains to consume the buffer, plus one to prove it goes quiet.
            let drained = drain_all(&mut source, (len + chunk) / chunk + 1);
            assert_eq!(
                drained,
                messages_from_bytes(&bytes),
                "case {case}: chunk {chunk} of {bytes:02X?} diverged from a whole-buffer parse"
            );
        }
    }

    // ---- MidirSource: no hardware in this container ----------------------------

    #[test]
    fn midir_ports_returns_instead_of_panicking() {
        // On a headless container either Ok(vec![]) or Err(..) is correct; on a
        // host with hardware, names. The contract is that the call returns.
        match MidirSource::ports() {
            Ok(names) => {
                let _ = names;
            }
            Err(msg) => assert!(!msg.is_empty(), "Err must carry a message"),
        }
    }

    #[test]
    fn midir_open_without_a_port_errs_instead_of_panicking() {
        let no_ports = MidirSource::ports()
            .map(|names| names.is_empty())
            .unwrap_or(true);
        match MidirSource::open(None) {
            Err(msg) => assert!(
                msg.to_ascii_lowercase().contains("port"),
                "the error must mention ports, got {msg:?}"
            ),
            // Only legitimate if this host really has an input port.
            Ok((_source, name)) => assert!(
                !no_ports,
                "open returned port {name:?} although no input ports exist"
            ),
        }
    }

    #[test]
    fn midir_open_unknown_port_name_errs() {
        match MidirSource::open(Some("owb-no-such-controller")) {
            Err(msg) => assert!(
                msg.to_ascii_lowercase().contains("port"),
                "the error must mention ports, got {msg:?}"
            ),
            Ok((_source, name)) => panic!("no port should carry that name, opened {name:?}"),
        }
    }

    // ---- CcTap: lock-free latest-value table ------------------------------------

    fn cc(channel: u8, cc: u8, value: u8) -> MidiMsg {
        MidiMsg::ControlChange { channel, cc, value }
    }

    #[test]
    fn cc_tap_is_send_sync_and_starts_empty() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<CcTap>();

        let tap = CcTap::new();
        assert_eq!(tap.sequence(), 0);
        assert_eq!(tap.latest(0, 7), None);
        assert_eq!(tap.latest_any(7), None);
        assert_eq!(tap.last_sequence(0, 7), 0);
        assert_eq!(CcTap::default().sequence(), 0);
    }

    #[test]
    fn cc_tap_drain_from_byte_source_absorbs_cc_bytes() {
        // Acceptance: raw CC bytes (`0xB0 0x07 0x40` = channel 0, CC 7, value 64) reach
        // the table through a ByteSource drain.
        let tap = CcTap::new();
        let mut source = ByteSource::new(&[0xB0, 0x07, 0x40]);
        tap.drain_from(&mut source);

        assert_eq!(tap.latest(0, 7), Some(64));
        assert_eq!(tap.latest_any(7), Some(64));
        assert_eq!(tap.sequence(), 1);
        assert_eq!(tap.last_sequence(0, 7), 1);
        assert_eq!(tap.last_sequence(0, 8), 0, "other CCs stay unseen");
    }

    #[test]
    fn cc_tap_latest_value_updates_on_every_cc() {
        let tap = CcTap::new();
        let mut source = ByteSource::new(&[
            0xB0, 7, 64, // 64
            0xB0, 7, 127, // 127
            0xB0, 7, 0, // 0
        ]);
        tap.drain_from(&mut source);

        assert_eq!(tap.latest(0, 7), Some(0), "the latest value wins");
        assert_eq!(tap.sequence(), 3);
        assert_eq!(tap.last_sequence(0, 7), 3);
    }

    #[test]
    fn cc_tap_separates_channels_and_leaves_unknown_ccs_none() {
        let tap = CcTap::new();
        let mut source = ByteSource::new(&[
            0xB0, 1, 10, // channel 0, CC 1
            0xB1, 1, 20, // channel 1, CC 1
            0xB2, 74, 127, // channel 2, CC 74
        ]);
        tap.drain_from(&mut source);

        assert_eq!(tap.latest(0, 1), Some(10));
        assert_eq!(tap.latest(1, 1), Some(20));
        assert_eq!(tap.latest(2, 1), None, "channel 2 never sent CC 1");
        assert_eq!(tap.latest(0, 74), None, "channel 0 never sent CC 74");
        assert_eq!(tap.latest(2, 74), Some(127));
        assert_eq!(tap.latest(0, 73), None, "an unseen CC stays None");
        assert_eq!(tap.latest(15, 127), None);

        // Out-of-range addresses answer None rather than panicking.
        assert_eq!(tap.latest(16, 0), None);
        assert_eq!(tap.latest(0, 128), None);
        assert_eq!(tap.latest_any(128), None);
        assert_eq!(tap.last_sequence(16, 0), 0);
    }

    #[test]
    fn cc_tap_latest_any_follows_the_most_recent_channel() {
        let tap = CcTap::new();
        tap.absorb(&cc(0, 7, 10));
        tap.absorb(&cc(3, 7, 40));
        assert_eq!(tap.latest_any(7), Some(40), "channel 3 is newer");

        tap.absorb(&cc(0, 7, 90));
        assert_eq!(tap.latest_any(7), Some(90), "channel 0 is newer again");
        assert_eq!(tap.latest(3, 7), Some(40), "per-channel value is intact");
        assert_eq!(tap.sequence(), 3);
        assert_eq!(tap.last_sequence(0, 7), 3);
        assert_eq!(tap.last_sequence(3, 7), 2);
    }

    #[test]
    fn cc_tap_sequence_bumps_only_on_cc_messages() {
        let tap = CcTap::new();
        let bytes = [
            0xF8, // clock
            0x90, 60, 100, // note on
            0x80, 60, 0, // note off
            0xFA, 0xFB, 0xFC, // start, continue, stop
            0xB0, 7, 64, // CC (write 1)
            0xB1, 64, 127,  // CC (write 2)
            0xF8, // clock after the CCs
        ];
        let mut source = ByteSource::new(&bytes);
        tap.drain_from(&mut source);

        assert_eq!(tap.sequence(), 2, "only the two CCs count");
        assert_eq!(tap.latest(0, 7), Some(64));
        assert_eq!(tap.latest(1, 64), Some(127));
        assert_eq!(tap.last_sequence(0, 7), 1);
        assert_eq!(tap.last_sequence(1, 64), 2);

        // Absorbing non-CC messages directly is equally silent.
        for msg in [
            MidiMsg::Clock,
            MidiMsg::Start,
            MidiMsg::Continue,
            MidiMsg::Stop,
            MidiMsg::NoteOn {
                channel: 0,
                note: 60,
                velocity: 100,
            },
            MidiMsg::NoteOff {
                channel: 0,
                note: 60,
                velocity: 0,
            },
            MidiMsg::Other(0xC0),
        ] {
            tap.absorb(&msg);
        }
        assert_eq!(tap.sequence(), 2, "no non-CC message bumps the sequence");
        assert_eq!(tap.latest(0, 7), Some(64));
    }

    #[test]
    fn cc_tap_absorb_messages_and_drain_from_agree() {
        let bytes = [0xB0, 7, 64, 0xB0, 7, 10];

        let direct = CcTap::new();
        direct.absorb_messages(&messages_from_bytes(&bytes));

        // One byte per drain: the single CC completes on the third drain, so the
        // split-message carry rule still applies to a tapped source.
        let drained = CcTap::new();
        let mut source = ByteSource::chunked(&bytes, 1);
        for _ in 0..bytes.len() {
            drained.drain_from(&mut source);
        }

        assert_eq!(direct.latest(0, 7), Some(10));
        assert_eq!(drained.latest(0, 7), Some(10));
        assert_eq!(direct.sequence(), 2);
        assert_eq!(drained.sequence(), 2);
    }

    #[test]
    fn cc_tap_ignores_out_of_range_messages_and_saturates_values() {
        let tap = CcTap::new();
        tap.absorb(&cc(16, 0, 64));
        tap.absorb(&cc(0, 128, 64));
        assert_eq!(tap.sequence(), 0, "invalid addresses are not writes");
        assert_eq!(tap.latest(0, 0), None);

        // A hand-built value above 127 saturates to 127.
        tap.absorb(&cc(0, 0, 200));
        assert_eq!(tap.latest(0, 0), Some(127));
        assert_eq!(tap.sequence(), 1);
    }
}
