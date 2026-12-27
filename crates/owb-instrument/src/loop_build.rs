//! Document → loop source: compile the embedded `.owb` document's first frame into the
//! closed XY loop the voice engine traces.
//!
//! The loop is beat 0 of the project timeline (`ProjectEngine::frame_at(0.0)`): the first
//! frame the project plays, already scanned into screen-space interleaved XY samples. The
//! compiled frame carries no public stroke count, so [`LoopSource::stroke_count`] is the
//! frame's scan sample count `frame.n as usize` (the number of trace samples in the
//! closed loop). That keeps the voice engine's bank ladder from shortening the loop below
//! the geometry's full scan; it never exceeds `frame.n`.

use crate::voice::LoopSource;
use owb_project::{parse_project, ProjectEngine};

/// Compile the embedded `.owb` document text into a [`LoopSource`].
///
/// The loop is the first frame of the project (`frame_at(0.0)`, beat 0 of the timeline):
/// its interleaved `xy` pairs are traced once and its `stroke_count` is `frame.n` (capped
/// at the point count). Rejects malformed documents, engine compile/evaluation errors,
/// an empty or malformed frame, and any non-finite sample. Deterministic: the same text
/// yields an identical `LoopSource` (the engine is a pure function of the beat).
pub fn loop_source_from_document(text: &str) -> Result<LoopSource, String> {
    let project = parse_project(text)?;
    let mut engine = ProjectEngine::new(&project)?;
    let frame = engine.frame_at(0.0)?;

    let n = frame.n as usize;
    if n == 0 {
        return Err("loop source: frame at beat 0 has no samples".to_string());
    }
    if frame.xy.len() != 2 * n {
        return Err(format!(
            "loop source: frame at beat 0 has {} interleaved samples for n = {} (expected {})",
            frame.xy.len(),
            n,
            2 * n
        ));
    }
    if !frame.xy.iter().all(|value| value.is_finite()) {
        return Err("loop source: frame at beat 0 contains a non-finite sample".to_string());
    }

    let points = frame.xy.len() / 2;
    let stroke_count = n.min(points).max(1);
    Ok(LoopSource {
        xy: frame.xy,
        stroke_count,
    })
}
