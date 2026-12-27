//! Control-track recording/replay and cue playback.
//!
//! A [`ControlTrack`] is a sorted list of timestamped [`Event`]s (recorded from a live
//! source, saved as JSON-lines with [`crate::smf::record_line`], loaded back with
//! [`crate::smf::parse_line`], and replayed into an [`EventQueue`] by sample time).
//! A [`CueSheet`] maps cue names to scene names; a [`CuePlayer`] turns `Cue`/`Scene`
//! events into scene switches through a caller-supplied applier, bumping the scene
//! generation once per applied switch (the crossfade contract of `owb-audio`).
//!
//! CONTRACT (frozen signatures — replace the `todo!()` bodies and add tests in this file).

use std::path::Path;

use crate::event::{Event, EventKind};
use crate::queue::EventQueue;

/// Recorded control events, sorted by `sample` (stable: equal samples keep record order).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ControlTrack {
    pub(crate) events: Vec<Event>,
}

impl ControlTrack {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one event; inserts so `events()` stays sorted by `sample`.
    ///
    /// The insertion point is found with a partition point on `sample <= ev.sample`,
    /// so an event goes *after* every already-recorded event with the same sample:
    /// the relative order of equal-sample events is the order they were recorded.
    pub fn record(&mut self, ev: Event) {
        let at = self
            .events
            .partition_point(|recorded| recorded.sample <= ev.sample);
        self.events.insert(at, ev);
    }

    pub fn events(&self) -> &[Event] {
        &self.events
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Save as JSON lines (one `smf::record_line` per event, `\n`-terminated).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let mut text = String::new();
        for ev in &self.events {
            text.push_str(&crate::smf::record_line(ev));
            text.push('\n');
        }
        std::fs::write(path, text)
    }

    /// Load a saved track. Blank lines are skipped; a malformed line is an error that
    /// names its line number. The result is sorted by `sample` (stable).
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|err| format!("{}: cannot read control track: {err}", path.display()))?;
        let mut track = Self::new();
        // `str::lines` splits on '\n' and tolerates a CRLF '\r', so line numbers are
        // 1-based and a trailing newline does not invent an extra line.
        for (index, line) in text.lines().enumerate() {
            let number = index + 1;
            if line.trim().is_empty() {
                continue;
            }
            let Some(ev) = crate::smf::parse_line(line) else {
                return Err(format!(
                    "{}: line {number}: not a recorded event: {line:?}",
                    path.display()
                ));
            };
            track.events.push(ev);
        }
        // Stable: same-sample events keep their file order.
        track.events.sort_by_key(|ev| ev.sample);
        Ok(track)
    }

    /// Push every event with `sample <= up_to_sample` that `cursor` has not passed yet
    /// (advances `cursor`). Returns the number pushed (a push into a full queue is
    /// counted only when it succeeded — the event stays pending).
    pub fn replay_to(&self, queue: &EventQueue, up_to_sample: u64, cursor: &mut usize) -> usize {
        let mut at = *cursor;
        let mut pushed = 0;
        while let Some(ev) = self.events.get(at) {
            if ev.sample > up_to_sample {
                break;
            }
            if !queue.push(ev.clone()) {
                // Full queue: stop with the cursor still on this event, so the next
                // call retries it once the consumer has drained a slot.
                break;
            }
            at += 1;
            pushed += 1;
        }
        *cursor = at;
        pushed
    }

    /// True when the track has a `Transport` event (any) — a cheap "is this a timeline".
    pub fn has_transport(&self) -> bool {
        self.events
            .iter()
            .any(|ev| matches!(ev.kind, EventKind::Transport { .. }))
    }
}

/// What fires a cue: a MIDI note (as translated by `ControlMap` into `Cue{name}`), or
/// an explicit cue name. Kept as a name matcher so the sheet is transport-independent.
#[derive(Debug, Clone, PartialEq)]
pub struct Cue {
    /// The cue name an incoming `EventKind::Cue { name }` must equal.
    pub cue: String,
    /// The scene to apply when it fires.
    pub scene: String,
}

/// A list of cue -> scene mappings.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CueSheet {
    pub(crate) cues: Vec<Cue>,
}

impl CueSheet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Map `cue` to `scene` (replaces an existing mapping for the same cue name).
    pub fn bind(&mut self, cue: &str, scene: &str) {
        match self.cues.iter_mut().find(|bound| bound.cue == cue) {
            Some(bound) => bound.scene = scene.to_string(),
            None => self.cues.push(Cue {
                cue: cue.to_string(),
                scene: scene.to_string(),
            }),
        }
    }

    /// The scene for `cue`, if bound.
    pub fn scene_for(&self, cue: &str) -> Option<&str> {
        self.cues
            .iter()
            .find(|bound| bound.cue == cue)
            .map(|bound| bound.scene.as_str())
    }

    /// Parse a simple line format: `cue <name> -> <scene>` (whitespace tolerant, `#`
    /// starts a comment). Returns the sheet or an error naming the bad line.
    ///
    /// `<name>` and `<scene>` are single tokens: surrounding whitespace is ignored,
    /// but an empty token or one containing whitespace is rejected rather than
    /// silently binding a scene name nobody meant to type.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut sheet = Self::new();
        for (index, raw) in text.lines().enumerate() {
            let number = index + 1;
            let body = raw.split('#').next().unwrap_or("").trim();
            if body.is_empty() {
                continue;
            }
            let bad = || {
                format!("cue sheet line {number}: expected `cue <name> -> <scene>`, got {raw:?}")
            };
            let Some(rest) = body.strip_prefix("cue") else {
                return Err(bad());
            };
            // `cue` must be a whole keyword: `cueball -> x` is not a binding.
            if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
                return Err(bad());
            }
            let Some((name, scene)) = rest.split_once("->") else {
                return Err(bad());
            };
            let (name, scene) = (name.trim(), scene.trim());
            if name.is_empty() || scene.is_empty() {
                return Err(bad());
            }
            if name.chars().any(char::is_whitespace) || scene.chars().any(char::is_whitespace) {
                return Err(bad());
            }
            sheet.bind(name, scene);
        }
        Ok(sheet)
    }
}

/// Applies a scene by name; the `u64` is the new generation (bumped per switch).
pub trait SceneApply {
    fn apply(&mut self, scene: &str, generation: u64) -> Result<(), String>;
}

/// Consumes `Cue` and `Scene` events off a queue and applies the mapped scene.
#[derive(Debug, Clone, Default)]
pub struct CuePlayer {
    pub(crate) sheet: CueSheet,
    pub(crate) generation: u64,
    pub(crate) applied: u64,
}

impl CuePlayer {
    pub fn new(sheet: CueSheet) -> Self {
        Self {
            sheet,
            generation: 0,
            applied: 0,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Number of scene switches applied so far.
    pub fn applied(&self) -> u64 {
        self.applied
    }

    /// Pop events until the queue is empty; a `Cue` bound in the sheet, or a `Scene`,
    /// applies its scene through `apply` and bumps `generation`. A failed apply is
    /// counted as an error but does not bump the generation. Returns the number of
    /// events consumed. (`Param` / `Transport` events are consumed and ignored here.)
    pub fn step(&mut self, queue: &EventQueue, apply: &mut dyn SceneApply) -> usize {
        let mut consumed = 0;
        while let Some(ev) = queue.pop() {
            consumed += 1;
            // Resolve to an owned name so the immutable borrow of `self.sheet` ends
            // before `generation` is updated below.
            let scene = match &ev.kind {
                EventKind::Cue { name } => self.sheet.scene_for(name).map(str::to_owned),
                EventKind::Scene { name } => Some(name.clone()),
                EventKind::Param { .. } | EventKind::Transport { .. } => None,
            };
            let Some(scene) = scene else {
                continue;
            };
            let next = self.generation.saturating_add(1);
            if apply.apply(&scene, next).is_ok() {
                self.generation = next;
                self.applied += 1;
            }
            // A failed apply leaves `generation` alone (the consumer keeps rendering
            // the current scene) and the loop carries on with the next event.
        }
        consumed
    }
}

/// Convenience: the scene name an event addresses, if any.
pub fn scene_of(kind: &EventKind) -> Option<&str> {
    match kind {
        EventKind::Scene { name } => Some(name.as_str()),
        EventKind::Param { .. } | EventKind::Cue { .. } | EventKind::Transport { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::midi::{parse_bytes, ControlMap, Target};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    // ---- helpers --------------------------------------------------------------

    fn scene(sample: u64, name: &str) -> Event {
        Event {
            sample,
            kind: EventKind::Scene {
                name: name.to_string(),
            },
        }
    }

    fn cue(sample: u64, name: &str) -> Event {
        Event {
            sample,
            kind: EventKind::Cue {
                name: name.to_string(),
            },
        }
    }

    fn param(sample: u64, path: &str, value: f64) -> Event {
        Event {
            sample,
            kind: EventKind::Param {
                path: path.to_string(),
                value,
            },
        }
    }

    fn transport(sample: u64, playing: bool) -> Event {
        Event {
            sample,
            kind: EventKind::Transport {
                playing,
                beat: None,
            },
        }
    }

    /// Records `(scene, generation)` for every successful apply; can fail a scene.
    #[derive(Default)]
    struct Recorder {
        calls: Vec<(String, u64)>,
        fail_on: Option<String>,
    }

    impl Recorder {
        fn new() -> Self {
            Self::default()
        }

        fn failing(scene: &str) -> Self {
            Self {
                calls: Vec::new(),
                fail_on: Some(scene.to_string()),
            }
        }
    }

    impl SceneApply for Recorder {
        fn apply(&mut self, scene: &str, generation: u64) -> Result<(), String> {
            if self.fail_on.as_deref() == Some(scene) {
                return Err(format!("cannot apply scene {scene}"));
            }
            self.calls.push((scene.to_string(), generation));
            Ok(())
        }
    }

    /// A temp directory named after this process and a per-process counter, removed on
    /// drop (also while unwinding a failing test).
    struct TempDir {
        path: PathBuf,
    }

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let unique = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "owb-control-track-{}-{tag}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    // ---- ControlTrack: recording ---------------------------------------------

    #[test]
    fn track_new_is_empty() {
        let track = ControlTrack::new();
        assert_eq!(track, ControlTrack::default());
        assert!(track.is_empty());
        assert_eq!(track.len(), 0);
        assert_eq!(track.events(), &[]);
        assert!(!track.has_transport());
    }

    #[test]
    fn track_record_keeps_sorted_stable() {
        let mut track = ControlTrack::new();
        track.record(param(30, "a", 0.3));
        track.record(param(10, "b", 0.1));
        track.record(param(20, "c", 0.2));
        track.record(param(10, "d", 0.4));
        track.record(scene(0, "intro"));

        let samples: Vec<u64> = track.events().iter().map(|ev| ev.sample).collect();
        assert_eq!(samples, vec![0, 10, 10, 20, 30], "events must be sorted");
        assert_eq!(track.len(), 5);

        // Equal samples keep record order: "b" was recorded before "d".
        let order: Vec<&str> = track
            .events()
            .iter()
            .filter_map(|ev| match &ev.kind {
                EventKind::Param { path, .. } => Some(path.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(order, vec!["b", "d", "c", "a"]);
    }

    #[test]
    fn track_has_transport_detects_timeline() {
        let mut track = ControlTrack::new();
        track.record(param(0, "cc7", 0.5));
        track.record(scene(10, "ring"));
        assert!(!track.has_transport());

        track.record(transport(20, true));
        assert!(track.has_transport());

        let mut other = ControlTrack::new();
        other.record(transport(0, false));
        assert!(other.has_transport());
    }

    // ---- ControlTrack: persistence -------------------------------------------

    #[test]
    fn track_save_load_roundtrip_jsonl() {
        let dir = TempDir::new("roundtrip");
        let path = dir.path().join("take.jsonl");

        let mut track = ControlTrack::new();
        track.record(transport(0, true));
        track.record(param(7, "cc7", 0.503_937_007_874_015_7));
        track.record(cue(123_456, "note60"));
        track.record(scene(9, "quoted \"name\" \\ ünïcode"));
        track.save(&path).expect("save");

        // One `record_line` per event, in sorted order, each newline-terminated.
        let text = std::fs::read_to_string(&path).expect("read saved track");
        assert!(
            text.ends_with('\n'),
            "file must end with a newline: {text:?}"
        );
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), track.len());
        for (line, ev) in lines.iter().zip(track.events()) {
            assert_eq!(*line, crate::smf::record_line(ev));
        }

        let back = ControlTrack::load(&path).expect("load");
        assert_eq!(back, track);
        assert_eq!(back.events(), track.events());

        // Blank lines are skipped, and the sort is applied on load.
        std::fs::write(&path, format!("{}\n\n   \n{}\n", lines[2], lines[0]))
            .expect("write blanks");
        let relaxed = ControlTrack::load(&path).expect("load with blanks");
        assert_eq!(relaxed.len(), 2);
        assert_eq!(
            relaxed.events(),
            &[track.events()[0].clone(), track.events()[2].clone()]
        );
    }

    #[test]
    fn track_load_errors_name_line_number() {
        let dir = TempDir::new("malformed");
        let path = dir.path().join("broken.jsonl");
        let good = crate::smf::record_line(&param(0, "cc1", 0.25));
        std::fs::write(&path, format!("{good}\nnot a recorded event\n{good}\n"))
            .expect("write malformed track");

        let err = ControlTrack::load(&path).expect_err("malformed line must fail");
        assert!(err.contains("line 2"), "error must name line 2: {err}");

        // An empty file (and a file of only blank lines) is an empty track.
        std::fs::write(&path, "").expect("write empty");
        assert_eq!(
            ControlTrack::load(&path).expect("load empty"),
            ControlTrack::new()
        );
        std::fs::write(&path, "\n \n\n").expect("write blanks only");
        assert_eq!(
            ControlTrack::load(&path).expect("load blanks only"),
            ControlTrack::new()
        );

        // A missing file is an error, not a silent empty track.
        assert!(ControlTrack::load(&dir.path().join("absent.jsonl")).is_err());
    }

    // ---- ControlTrack: replay -------------------------------------------------

    #[test]
    fn track_replay_to_advances_by_sample() {
        let mut track = ControlTrack::new();
        track.record(cue(10, "a"));
        track.record(cue(20, "b"));
        track.record(cue(30, "c"));

        let queue = EventQueue::new(16);
        let mut cursor = 0usize;

        // `up_to_sample` is inclusive.
        assert_eq!(track.replay_to(&queue, 10, &mut cursor), 1);
        assert_eq!(cursor, 1);
        assert_eq!(track.replay_to(&queue, 15, &mut cursor), 0);
        assert_eq!(cursor, 1);

        assert_eq!(track.replay_to(&queue, 25, &mut cursor), 1);
        assert_eq!(cursor, 2);
        assert_eq!(track.replay_to(&queue, 30, &mut cursor), 1);
        assert_eq!(cursor, 3);

        // Past the end: nothing left to push, and a second call pushes nothing.
        assert_eq!(track.replay_to(&queue, 1_000, &mut cursor), 0);
        assert_eq!(cursor, 3);
        assert_eq!(track.replay_to(&queue, 1_000, &mut cursor), 0);
        assert_eq!(cursor, 3);

        let samples: Vec<u64> = std::iter::from_fn(|| queue.pop())
            .map(|ev| ev.sample)
            .collect();
        assert_eq!(samples, vec![10, 20, 30]);

        // A track whose events share a sample pushes all of them at the boundary.
        let mut same = ControlTrack::new();
        same.record(scene(10, "one"));
        same.record(scene(10, "two"));
        let mut same_cursor = 0usize;
        assert_eq!(same.replay_to(&queue, 10, &mut same_cursor), 2);
        assert_eq!(same_cursor, 2);

        // An empty track never pushes.
        let empty = ControlTrack::new();
        let mut empty_cursor = 0usize;
        assert_eq!(empty.replay_to(&queue, u64::MAX, &mut empty_cursor), 0);
        assert_eq!(empty_cursor, 0);
    }

    #[test]
    fn track_replay_to_stops_on_full_queue() {
        let mut track = ControlTrack::new();
        track.record(scene(5, "one"));
        track.record(scene(6, "two"));
        track.record(scene(7, "three"));

        let queue = EventQueue::new(2); // exactly two slots
        let mut cursor = 0usize;

        assert_eq!(track.replay_to(&queue, 100, &mut cursor), 2);
        assert_eq!(cursor, 2, "the third event stays pending");
        assert_eq!(queue.len(), 2);

        // Drain one slot: the next call retries the pending event, not a later one.
        assert_eq!(queue.pop(), Some(scene(5, "one")));
        assert_eq!(queue.pop(), Some(scene(6, "two")));
        assert_eq!(track.replay_to(&queue, 100, &mut cursor), 1);
        assert_eq!(cursor, 3);
        assert_eq!(queue.pop(), Some(scene(7, "three")));
        assert_eq!(queue.pop(), None);

        // A cursor at the end pushes nothing even into an empty queue.
        assert_eq!(track.replay_to(&queue, 100, &mut cursor), 0);
        assert_eq!(cursor, 3);
    }

    // ---- CueSheet -------------------------------------------------------------

    #[test]
    fn track_cue_sheet_parse_and_bind() {
        let sheet = CueSheet::parse("cue n1 -> ring\n# c\ncue n2 -> spiral\n").expect("parse");
        assert_eq!(sheet.cues.len(), 2, "{sheet:?}");
        assert_eq!(sheet.scene_for("n1"), Some("ring"));
        assert_eq!(sheet.scene_for("n2"), Some("spiral"));
        assert_eq!(sheet.scene_for("n3"), None);

        // Whitespace tolerant, comments after a binding, blank lines, no newline at EOF.
        let spaced = CueSheet::parse("\n  cue    n3   ->   spiral   # note\n\n\tcue n4\t->\tring")
            .expect("parse");
        assert_eq!(spaced.scene_for("n3"), Some("spiral"));
        assert_eq!(spaced.scene_for("n4"), Some("ring"));
        assert_eq!(spaced.cues.len(), 2);

        // An empty (or comment-only) sheet has no bindings.
        assert_eq!(CueSheet::parse("").expect("empty"), CueSheet::new());
        assert_eq!(
            CueSheet::parse("# only a comment\n\n").expect("comments"),
            CueSheet::new()
        );

        // bind replaces an existing mapping instead of appending a second one.
        let mut sheet = CueSheet::new();
        sheet.bind("n1", "ring");
        sheet.bind("n1", "spiral");
        assert_eq!(sheet.cues.len(), 1);
        assert_eq!(sheet.scene_for("n1"), Some("spiral"));
        sheet.bind("n2", "ring");
        assert_eq!(sheet.scene_for("n2"), Some("ring"));
        assert_eq!(sheet.cues.len(), 2);
    }

    #[test]
    fn track_cue_sheet_parse_rejects_bad_line() {
        let err = CueSheet::parse("cue n1 -> ring\nnot a cue\n").expect_err("bad line");
        assert!(err.contains("line 2"), "error must name line 2: {err}");

        // Right keyword, missing arrow.
        let err = CueSheet::parse("cue n1 ring\n").expect_err("missing arrow");
        assert!(err.contains("line 1"), "{err}");

        // Missing target on either side of the arrow.
        for bad in ["cue -> ring\n", "cue n1 ->\n", "cue  ->  \n"] {
            let err = CueSheet::parse(bad).expect_err(bad);
            assert!(err.contains("line 1"), "{bad:?}: {err}");
        }

        // `cue` must be a whole keyword and names are single tokens.
        for bad in [
            "cueball -> ring\n",
            "cue n1 -> ri ng\n",
            "cue n 1 -> ring\n",
        ] {
            assert!(CueSheet::parse(bad).is_err(), "{bad:?} must not parse");
        }

        // A comment can never hide a bad line: the comment is stripped first.
        assert!(CueSheet::parse("# cue n1 -> ring\n")
            .expect("comment")
            .cues
            .is_empty());
    }

    // ---- CuePlayer ------------------------------------------------------------

    #[test]
    fn track_cue_player_applies_cue_and_scene() {
        let mut sheet = CueSheet::new();
        sheet.bind("n1", "ring");
        let mut player = CuePlayer::new(sheet);
        assert_eq!(player.generation(), 0);
        assert_eq!(player.applied(), 0);

        // A failing applier is irrelevant here; use a recorder that accepts everything.
        let queue = EventQueue::new(8);
        assert!(queue.push(cue(0, "n1")));
        assert!(queue.push(scene(1, "spiral")));
        assert!(queue.push(cue(2, "unbound")));
        assert!(queue.push(param(3, "cc7", 0.5)));
        assert!(queue.push(transport(4, true)));

        let mut recorder = Recorder::new();
        assert_eq!(
            player.step(&queue, &mut recorder),
            5,
            "every event is consumed"
        );
        assert_eq!(
            recorder.calls,
            vec![("ring".to_string(), 1), ("spiral".to_string(), 2)]
        );
        assert_eq!(player.generation(), 2);
        assert_eq!(player.applied(), 2);
        assert!(queue.is_empty());

        // An empty queue consumes nothing and changes nothing.
        assert_eq!(player.step(&queue, &mut recorder), 0);
        assert_eq!(player.generation(), 2);
        assert_eq!(player.applied(), 2);

        // The player owns the sheet it was built with: scene_for is consulted per event.
        let mut unbound = CuePlayer::new(CueSheet::new());
        assert!(queue.push(cue(5, "n1")));
        assert!(queue.push(scene(6, "direct")));
        let mut recorder = Recorder::new();
        assert_eq!(unbound.step(&queue, &mut recorder), 2);
        assert_eq!(recorder.calls, vec![("direct".to_string(), 1)]);
        assert_eq!(unbound.generation(), 1);
        assert_eq!(unbound.applied(), 1);
    }

    #[test]
    fn track_cue_player_failed_apply_keeps_generation() {
        let mut sheet = CueSheet::new();
        sheet.bind("n1", "ring");
        sheet.bind("n2", "spiral");

        // Only the failing event: nothing applied, generation unchanged.
        let mut player = CuePlayer::new(sheet.clone());
        let queue = EventQueue::new(8);
        assert!(queue.push(cue(0, "n1")));
        let mut failing = Recorder::failing("ring");
        assert_eq!(player.step(&queue, &mut failing), 1);
        assert_eq!(
            player.generation(),
            0,
            "a failed apply must not bump generation"
        );
        assert_eq!(player.applied(), 0);
        assert!(failing.calls.is_empty());

        // Failure then success: the generation numbers applied switches only, so the
        // success is generation 1 and the failed event does not leave a gap or advance.
        assert!(queue.push(cue(1, "n1")));
        assert!(queue.push(cue(2, "n2")));
        let mut failing = Recorder::failing("ring");
        assert_eq!(player.step(&queue, &mut failing), 2);
        assert_eq!(failing.calls, vec![("spiral".to_string(), 1)]);
        assert_eq!(player.generation(), 1);
        assert_eq!(player.applied(), 1);
    }

    #[test]
    fn track_cue_player_end_to_end_control_map() {
        // Note 60 on the wire -> ControlMap -> Cue "n1" -> queued -> stepped -> applied.
        let mut map = ControlMap::new();
        map.bind_note(
            60,
            Target::Cue {
                name: "n1".to_string(),
            },
        );
        let queue = EventQueue::new(8);
        let messages = parse_bytes(&[0x90, 60, 100, 0xF8]);
        let mut pushed = 0;
        for msg in &messages {
            if let Some(kind) = map.translate(msg) {
                assert!(queue.push(Event { sample: 0, kind }));
                pushed += 1;
            }
        }
        assert_eq!(pushed, 1, "only the note-on is a cue: {messages:?}");

        let sheet = CueSheet::parse("cue n1 -> ring\n").expect("sheet");
        let mut player = CuePlayer::new(sheet);
        let mut recorder = Recorder::new();
        assert_eq!(player.step(&queue, &mut recorder), 1);
        assert_eq!(recorder.calls, vec![("ring".to_string(), 1)]);
        assert_eq!(player.generation(), 1);
        assert_eq!(player.applied(), 1);
    }

    // ---- scene_of -------------------------------------------------------------

    #[test]
    fn track_scene_of_returns_scene_names() {
        assert_eq!(
            scene_of(&EventKind::Scene {
                name: "ring".into()
            }),
            Some("ring")
        );
        assert_eq!(scene_of(&cue(0, "n1").kind), None);
        assert_eq!(scene_of(&param(0, "cc7", 0.5).kind), None);
        assert_eq!(scene_of(&transport(0, true).kind), None);
    }
}
