//! The frame producer: renders the timeline ahead of the host transport into the ring the
//! audio thread drains.
//!
//! The audio side publishes the block's transport and `want` (the next frame index it
//! needs) into [`Shared`]; this thread wakes every [`PASS_INTERVAL`], reads them, and
//! pushes every frame whose start beat is within [`LOOKAHEAD_FRAMES`] frames of the host
//! beat — the same `beat → frame` map the offline render uses: frame `k` is rendered at
//! the middle of its span, `beat = (k + 0.5) · bpf` with `bpf = n / fs · bpm / 60`.
//!
//! A seek (`epoch` changed) re-lines the producer up on `want`; a frame the producer is
//! behind on is produced immediately, a frame already pushed is never produced twice
//! unless the cursor was reset. The thread only ever holds the document lock it shares
//! with the host-thread state load; the audio callback takes the same lock only when the
//! ring has no entry for the frame it needs (see `rt.rs::FrameSource`). This thread is an
//! optimisation: correctness never depends on it being on time.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::doc::DocState;
use crate::rt::RingEntry;
use crate::shared::Shared;

/// Frames of lookahead kept ahead of the host beat.
pub const LOOKAHEAD_FRAMES: f64 = 3.0;
/// The pause between producer passes.
pub const PASS_INTERVAL: Duration = Duration::from_millis(2);
/// Frames one pass may push (a burst after a seek stays bounded; the next pass continues).
pub const PASS_BUDGET: usize = 4;

/// The producer state: shared atomics, the ring's producer end, the document.
pub struct Producer {
    shared: Arc<Shared>,
    ring: rtrb::Producer<RingEntry>,
    doc: Arc<Mutex<DocState>>,
    next_k: u64,
    last_epoch: u64,
}

impl Producer {
    pub fn new(
        shared: Arc<Shared>,
        ring: rtrb::Producer<RingEntry>,
        doc: Arc<Mutex<DocState>>,
    ) -> Self {
        Self {
            shared,
            ring,
            doc,
            next_k: 0,
            last_epoch: 0,
        }
    }

    /// Next frame index this producer will render (tests / diagnostics).
    pub fn next_k(&self) -> u64 {
        self.next_k
    }

    /// One pass: push every frame the lookahead allows right now. Returns how many frames
    /// were pushed. Never blocks on a full ring (it stops early; the next pass retries).
    pub fn pump(&mut self) -> usize {
        let shared = &self.shared;
        if !shared.playing() {
            return 0;
        }
        let (fs, bpm, n) = (shared.fs(), shared.bpm(), shared.n());
        if !(fs > 0.0) || !(bpm > 0.0) || n == 0 {
            return 0;
        }
        let epoch = shared.epoch();
        if epoch != self.last_epoch {
            // A seek: line up on the frame the audio side asked for.
            self.last_epoch = epoch;
            self.next_k = shared.want();
        }
        let want = shared.want();
        if self.next_k < want {
            self.next_k = want;
        }
        let bpf = f64::from(n) / fs * (bpm / 60.0);
        if !(bpf > 0.0) {
            return 0;
        }
        let beat = shared.beat();

        let mut guard = self
            .doc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(timeline) = guard.timeline.as_mut() else {
            return 0;
        };

        let mut pushed = 0usize;
        let mut budget = PASS_BUDGET;
        while budget > 0 && (self.next_k as f64) * bpf <= beat + LOOKAHEAD_FRAMES * bpf {
            // The one grid rule: `rt::grid_beat` — the audio-thread render-on-miss path
            // calls the same function, so ring frames and inline frames are bit-identical.
            let centre = crate::rt::grid_beat(self.next_k, n, fs, bpm);
            match timeline.engine.frame_at(centre) {
                Ok(frame) => {
                    if self.ring.push((self.next_k, frame)).is_err() {
                        // Ring full: stop this pass; the frame is re-rendered next pass.
                        break;
                    }
                    self.next_k += 1;
                    shared.produced.fetch_add(1, Ordering::Relaxed);
                    pushed += 1;
                    budget -= 1;
                }
                Err(_) => {
                    // A beat the engine cannot render: skip it so the cursor moves on.
                    self.next_k += 1;
                    budget -= 1;
                }
            }
        }
        pushed
    }

    /// Run until `stop` is set: [`Producer::pump`] every [`PASS_INTERVAL`].
    pub fn run(mut self, stop: Arc<AtomicBool>) {
        while !stop.load(Ordering::Relaxed) {
            self.pump();
            thread::sleep(PASS_INTERVAL);
        }
    }
}
