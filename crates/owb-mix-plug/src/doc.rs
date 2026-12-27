//! The loaded document: the `.owb` text plus its compiled timeline.
//!
//! One [`DocState`] sits behind an `Arc<Mutex<…>>` shared by the plugin (state load, the
//! host-thread doors) and the producer thread (which renders frames from the timeline).
//! The audio callback reads `n` and the fallback tempo from atomics in
//! [`crate::shared::Shared`], published here whenever a document loads; it takes this lock
//! only on a ring miss, to render one frame inline (see `rt.rs::FrameSource`).

use std::path::Path;

use owb_project::{parse_project, ProjectEngine};

/// A compiled `.owb` project, ready to hand out frames by beat.
pub struct Timeline {
    /// The compiled engine: `frame_at(beat)` is the project timeline at that beat.
    pub engine: ProjectEngine,
    /// Samples per frame (the project's one scan budget — `n` in every formula here).
    pub n: u32,
    /// The project's own tempo (the fallback when the host reports none).
    pub bpm: f64,
    /// Length of the set in beats.
    pub total_beats: f64,
    /// The project's name.
    pub name: String,
}

/// Parse `text` as a `.owb` and compile its timeline.
///
/// Errors carry the parser's or the engine's own message (a malformed document, an
/// invalid project, a graph that cannot compile).
pub fn build_timeline(text: &str) -> Result<Timeline, String> {
    let project = parse_project(text)?;
    let engine = ProjectEngine::new(&project)?;
    let n = engine.samples_per_frame();
    if n == 0 {
        return Err("project scans 0 samples per frame".to_string());
    }
    Ok(Timeline {
        engine,
        n,
        bpm: project.bpm,
        total_beats: project.total_beats(),
        name: project.name.clone(),
    })
}

/// The loaded document: its text (for state save) and its compiled timeline.
#[derive(Default)]
pub struct DocState {
    /// The exact `.owb` text last loaded successfully.
    pub text: Option<String>,
    /// The compiled timeline, absent until a document loads.
    pub timeline: Option<Timeline>,
    /// The last load error, for diagnostics (kept when a load is refused).
    pub error: Option<String>,
}

// SAFETY: same reasoning as the show plugin's `ShowHost`: `owb_graph::Plan` stores
// `Box<dyn Module>` without a `Send` bound, so `ProjectEngine` is `!Send` by the letter of
// the type system; every built-in module is plain owned data, and the `Mutex` around this
// value guarantees that at most one thread (the producer, a host-thread state load, or the
// audio callback on a ring miss) touches the timeline at a time.
unsafe impl Send for DocState {}

impl DocState {
    /// Parse and load `text`. A refused document leaves the previous one untouched and
    /// the error is kept in [`DocState::error`].
    pub fn load(&mut self, text: &str) -> Result<(), String> {
        match build_timeline(text) {
            Ok(timeline) => {
                self.text = Some(text.to_string());
                self.timeline = Some(timeline);
                self.error = None;
                Ok(())
            }
            Err(err) => {
                self.error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Read `path` and load it through [`DocState::load`].
    pub fn load_file(&mut self, path: &Path) -> Result<(), String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        self.load(&text)
    }

    /// `(n, bpm)` of the loaded timeline, for the atomics the audio side reads.
    pub fn layout(&self) -> Option<(u32, f64)> {
        self.timeline.as_ref().map(|t| (t.n, t.bpm))
    }
}
