//! Lock-free hand-off between the audio thread and the frame producer.
//!
//! The audio callback publishes the block's transport (playing, tempo, block-start beat,
//! sample rate) and the next frame index it will need (`want`); the producer thread reads
//! them, renders the timeline ahead of the beat and pushes frames into the SPSC ring.
//! A seek (the audio side jumping to a frame that is not the one it was continuing from)
//! bumps `epoch`, which tells the producer to line up on `want` again.
//!
//! Every field is an `AtomicU64` bit-cast of an `f64` or a plain integer: no locks,
//! no allocation, no logging — safe inside `process`.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Transport snapshot + producer hand-off, shared by the audio thread and the producer.
#[derive(Debug)]
pub struct Shared {
    playing: AtomicBool,
    bpm: AtomicU64,
    beat: AtomicU64,
    fs: AtomicU64,
    n: AtomicU32,
    want: AtomicU64,
    epoch: AtomicU64,
    /// Frames the producer pushed into the ring (diagnostics / tests).
    pub produced: AtomicU64,
    /// Frames the audio side asked for and did not find (starvation count).
    pub underruns: AtomicU64,
}

impl Default for Shared {
    fn default() -> Self {
        Self::new()
    }
}

impl Shared {
    pub fn new() -> Self {
        Self {
            playing: AtomicBool::new(false),
            bpm: AtomicU64::new(120.0f64.to_bits()),
            beat: AtomicU64::new(0.0f64.to_bits()),
            fs: AtomicU64::new(48_000.0f64.to_bits()),
            n: AtomicU32::new(0),
            want: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            produced: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
        }
    }

    /// Publish the block's transport (called on the audio thread at block start).
    pub fn set_transport(&self, playing: bool, bpm: f64, beat: f64) {
        self.playing.store(playing, Ordering::Relaxed);
        if bpm.is_finite() && bpm > 0.0 {
            self.bpm.store(bpm.to_bits(), Ordering::Relaxed);
        }
        if beat.is_finite() {
            self.beat.store(beat.max(0.0).to_bits(), Ordering::Relaxed);
        }
    }

    pub fn playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    /// Tempo in bpm (the last valid value; 120 before anything is published).
    pub fn bpm(&self) -> f64 {
        f64::from_bits(self.bpm.load(Ordering::Relaxed))
    }

    /// Block-start beat of the last published block.
    pub fn beat(&self) -> f64 {
        f64::from_bits(self.beat.load(Ordering::Relaxed))
    }

    pub fn set_fs(&self, fs: f64) {
        if fs.is_finite() && fs > 0.0 {
            self.fs.store(fs.to_bits(), Ordering::Relaxed);
        }
    }

    pub fn fs(&self) -> f64 {
        f64::from_bits(self.fs.load(Ordering::Relaxed))
    }

    /// Samples per frame of the loaded project (`0` = no document loaded).
    pub fn set_n(&self, n: u32) {
        self.n.store(n, Ordering::Relaxed);
    }

    pub fn n(&self) -> u32 {
        self.n.load(Ordering::Relaxed)
    }

    /// Tell the producer the next frame index the audio side will need.
    pub fn set_want(&self, want: u64) {
        self.want.store(want, Ordering::Relaxed);
    }

    pub fn want(&self) -> u64 {
        self.want.load(Ordering::Relaxed)
    }

    /// Signal a seek: the producer re-lines up on [`Shared::want`].
    pub fn bump_epoch(&self) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }
}
