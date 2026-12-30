//! One frame bus: the audio thread publishes the post-mix block it feeds the DAC, and
//! every picture consumer reads that same block instead of re-evaluating the graph
//! (issue #36, `docs/architecture.md` §3).
//!
//! # The contract
//!
//! * The **producer** is the runtime that owns the sound card: the Rack play thread
//!   (`rack_play::RackRunner`) or the live show thread (`LiveRunner` in the app). It
//!   renders frame `k`, mixes channel B into it and publishes the post-mix block — `xy`,
//!   `n`, the frame index, the gains echo and the timeline beat — with [`FrameBus::publish`].
//!   The **same** sample slice goes to the audio sink, which is the exact consumer: it
//!   blocks for ring room ([`FrameBus`] never blocks a producer on a consumer).
//! * The **preview** is the latest-wins consumer: [`FrameBus::latest`] returns the newest
//!   block and older unread ones are allowed to disappear — a preview that cannot keep up
//!   with the audio thread drops frames instead of delaying the sound.
//! * A **recorder** (append consumer) reads every block exactly once, in order, with
//!   [`FrameBus::next_after`] / [`FrameBus::wait_next`]. The bus keeps the last
//!   [`BUS_HISTORY`] blocks: a reader slower than that skips ahead to the oldest retained
//!   block, which it can detect from the `seq` gap it sees.
//!
//! `seq` is assigned by the bus on publish and is monotonic for the life of the bus —
//! [`FrameBus::clear`] drops the blocks (a run ended) but never recycles a number, so a
//! stale cursor can never mistake a new run's first block for one it already consumed.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// How many published blocks the sequential reader keeps before the oldest is dropped.
/// Sixteen frames is ~340 ms at 96 kHz with 2048-sample frames: a recorder that falls
/// further behind than that is not keeping up with the sound and reads the gap off `seq`.
pub const BUS_HISTORY: usize = 16;

/// One post-mix frame block: exactly what the audio thread handed the device for frame
/// `frame`, plus the echo the picture and the readouts report.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameBlock {
    /// Publish counter assigned by the bus (1-based, monotonic per bus).
    pub seq: u64,
    /// The producer's frame index (`k`).
    pub frame: u64,
    /// Samples per frame (`xy.len() == 2 * n` for a whole block).
    pub n: u32,
    /// Sample rate of `xy`, Hz: the rate the producer built and wrote the frame at (the
    /// play thread's negotiated device rate, or the show's 96 kHz), so a consumer that
    /// rasterises the block runs its tube at the frame's own rate.
    pub fs: f64,
    /// Post-mix interleaved X/Y samples: the slice the DAC was fed.
    pub xy: Vec<f32>,
    /// Mixer gains in force for the frame: `[shape_x, shape_y, music_l, music_r]`.
    pub gains: [f32; 4],
    /// Timeline beat of the frame (the Rack's frame-derived beat; the show's playhead).
    pub beat: f64,
}

impl FrameBlock {
    /// A block for frame `frame` at rate `fs`: `xy` is the post-mix output, `gains` the
    /// echo. `seq` is assigned when the block is published.
    pub fn new(frame: u64, n: u32, fs: f64, xy: Vec<f32>, gains: [f32; 4], beat: f64) -> Self {
        Self {
            seq: 0,
            frame,
            n,
            fs,
            xy,
            gains,
            beat,
        }
    }

    /// The interleaved sample count a complete block carries (`2 · n`).
    pub fn samples(&self) -> usize {
        self.n as usize * 2
    }

    /// Whether `xy` holds a whole frame (`n > 0` and at least `2 · n` samples).
    pub fn is_complete(&self) -> bool {
        self.n > 0 && self.xy.len() >= self.samples()
    }
}

struct BusState {
    latest: Option<Arc<FrameBlock>>,
    history: VecDeque<Arc<FrameBlock>>,
    seq: u64,
}

impl BusState {
    fn new() -> Self {
        Self {
            latest: None,
            history: VecDeque::with_capacity(BUS_HISTORY),
            seq: 0,
        }
    }
}

fn lock_state(mutex: &Mutex<BusState>) -> MutexGuard<'_, BusState> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// A cloneable handle to one frame bus: the producer and every consumer share it.
#[derive(Clone)]
pub struct FrameBus {
    inner: Arc<(Mutex<BusState>, Condvar)>,
}

impl Default for FrameBus {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameBus {
    pub fn new() -> Self {
        Self {
            inner: Arc::new((Mutex::new(BusState::new()), Condvar::new())),
        }
    }

    /// Publish one post-mix block as the newest frame: the bus assigns its `seq` and
    /// wakes any blocking reader. Never waits on a consumer — the audio thread must not
    /// block on a slow preview or recorder. Returns the published block (with its `seq`).
    pub fn publish(&self, mut block: FrameBlock) -> Arc<FrameBlock> {
        let (mutex, condvar) = &*self.inner;
        let published = {
            let mut state = lock_state(mutex);
            state.seq += 1;
            block.seq = state.seq;
            let published = Arc::new(block);
            state.latest = Some(Arc::clone(&published));
            state.history.push_back(Arc::clone(&published));
            while state.history.len() > BUS_HISTORY {
                state.history.pop_front();
            }
            published
        };
        condvar.notify_all();
        published
    }

    /// The newest published block — the preview's latest-wins read. `None` until the
    /// producer publishes its first block (or after [`FrameBus::clear`]).
    pub fn latest(&self) -> Option<Arc<FrameBlock>> {
        let (mutex, _) = &*self.inner;
        lock_state(mutex).latest.clone()
    }

    /// The `seq` of the newest published block (`0` before the first publish).
    pub fn latest_seq(&self) -> u64 {
        let (mutex, _) = &*self.inner;
        lock_state(mutex).seq
    }

    /// The append consumer's read: the oldest retained block with `seq > after`, or
    /// `None` when nothing newer has been published. A `seq` gap (`block.seq > after + 1`)
    /// means the reader fell behind the [`BUS_HISTORY`]-block window and skipped blocks.
    pub fn next_after(&self, after: u64) -> Option<Arc<FrameBlock>> {
        let (mutex, _) = &*self.inner;
        let state = lock_state(mutex);
        state
            .history
            .iter()
            .find(|block| block.seq > after)
            .cloned()
    }

    /// The append consumer's blocking read: the next block after `after`, waiting up to
    /// `timeout` for the producer to publish it. Returns `None` on timeout (or after a
    /// [`FrameBus::clear`] with nothing newer published).
    pub fn wait_next(&self, after: u64, timeout: Duration) -> Option<Arc<FrameBlock>> {
        let (mutex, condvar) = &*self.inner;
        let mut state = lock_state(mutex);
        let read = |state: &BusState| {
            state
                .history
                .iter()
                .find(|block| block.seq > after)
                .cloned()
        };
        if let Some(block) = read(&state) {
            return Some(block);
        }
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return read(&state);
            }
            let (guard, _) = match condvar.wait_timeout(state, remaining) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            state = guard;
            if let Some(block) = read(&state) {
                return Some(block);
            }
        }
    }

    /// End the run: drop the latest block and the history. `seq` keeps counting so a
    /// stale cursor cannot see a recycled number.
    pub fn clear(&self) {
        let (mutex, _) = &*self.inner;
        let mut state = lock_state(mutex);
        state.latest = None;
        state.history.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    fn block(frame: u64, n: u32, value: f32) -> FrameBlock {
        FrameBlock::new(
            frame,
            n,
            96_000.0,
            vec![value; 2 * n as usize],
            [1.0, 1.0, 0.0, 0.0],
            0.5,
        )
    }

    /// The preview's read is latest-wins: the newest block replaces the slot and older
    /// unread blocks are allowed to disappear from it.
    #[test]
    fn latest_is_the_newest_block() {
        let bus = FrameBus::new();
        assert!(bus.latest().is_none());
        assert_eq!(bus.latest_seq(), 0);
        bus.publish(block(0, 2, 0.1));
        bus.publish(block(1, 2, 0.25));
        bus.publish(block(2, 2, 0.5));
        let latest = bus.latest().expect("a published block");
        assert_eq!(latest.seq, 3);
        assert_eq!(latest.frame, 2);
        assert_eq!(latest.n, 2);
        assert_eq!(latest.xy, vec![0.5, 0.5, 0.5, 0.5]);
    }

    /// The gains echo and beat ride the block: the consumer reads the gains the producer
    /// applied, not a value it re-derives from its own snapshot.
    #[test]
    fn the_block_carries_the_gains_echo_and_beat() {
        let bus = FrameBus::new();
        let mut b = FrameBlock::new(7, 2, 48_000.0, vec![0.0; 4], [0.5, 0.75, 0.25, 0.125], 3.5);
        b.seq = 99; // the bus assigns the seq, never the producer
        let published = bus.publish(b);
        assert_eq!(published.seq, 1);
        let latest = bus.latest().expect("a published block");
        assert_eq!(latest.frame, 7);
        assert_eq!(latest.gains, [0.5, 0.75, 0.25, 0.125]);
        assert_eq!(latest.beat, 3.5);
        assert_eq!(latest.fs, 48_000.0, "the block carries the frame's rate");
    }

    /// The append consumer sees every block once, in publish order.
    #[test]
    fn sequential_reader_sees_every_block_once_in_order() {
        let bus = FrameBus::new();
        for k in 0..5u64 {
            bus.publish(block(k, 2, k as f32));
        }
        let mut cursor = 0u64;
        let mut seen = Vec::new();
        while let Some(next) = bus.next_after(cursor) {
            assert_eq!(next.seq, cursor + 1, "in order, no gaps");
            cursor = next.seq;
            seen.push(next.frame);
        }
        assert_eq!(seen, vec![0, 1, 2, 3, 4]);
        assert!(bus.next_after(cursor).is_none(), "each block once");
    }

    /// A reader that fell behind the history window skips to the oldest retained block,
    /// and the `seq` gap tells it how many it missed.
    #[test]
    fn the_ring_keeps_the_newest_blocks_and_exposes_the_gap() {
        let bus = FrameBus::new();
        let total = BUS_HISTORY as u64 + 3;
        for k in 0..total {
            bus.publish(block(k, 2, k as f32));
        }
        let oldest = bus.next_after(0).expect("a retained block");
        assert_eq!(
            oldest.seq, 4,
            "the first three were dropped from the window"
        );
        assert_eq!(oldest.seq - 1, 3, "the consumer reads a 3-block gap");
        let mut count = 0u64;
        let mut cursor = 0;
        while let Some(next) = bus.next_after(cursor) {
            cursor = next.seq;
            count += 1;
        }
        assert_eq!(
            count, BUS_HISTORY as u64,
            "the window holds BUS_HISTORY blocks"
        );
        assert_eq!(cursor, total, "and ends at the newest block");
    }

    /// A blocking reader wakes when the producer publishes, and times out on an idle bus.
    #[test]
    fn wait_next_blocks_until_a_block_is_published() {
        let bus = FrameBus::new();
        assert!(bus.wait_next(0, Duration::from_millis(5)).is_none());
        let published = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&published);
        let producer = bus.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            producer.publish(block(0, 2, 0.5));
            flag.store(true, Ordering::SeqCst);
        });
        let next = bus
            .wait_next(0, Duration::from_secs(2))
            .expect("the reader wakes on the publish");
        assert_eq!(next.frame, 0);
        handle.join().expect("producer joins");
        assert!(published.load(Ordering::SeqCst));
    }

    /// Publishing never waits on a reader: a publish after a full window returns promptly
    /// and the slot holds the newest block.
    #[test]
    fn publish_never_waits_on_a_slow_reader() {
        let bus = FrameBus::new();
        for k in 0..(BUS_HISTORY as u64 * 4) {
            bus.publish(block(k, 2, k as f32));
        }
        assert_eq!(
            bus.latest().expect("newest").frame,
            BUS_HISTORY as u64 * 4 - 1
        );
        assert_eq!(bus.latest_seq(), BUS_HISTORY as u64 * 4);
    }

    /// `clear` ends a run without recycling a seq: a new run's first block is newer than
    /// anything a stale cursor saw, and the latest slot is empty until then.
    #[test]
    fn clear_drops_the_blocks_and_keeps_seq_monotonic() {
        let bus = FrameBus::new();
        bus.publish(block(0, 2, 0.1));
        bus.publish(block(1, 2, 0.2));
        bus.clear();
        assert!(bus.latest().is_none());
        assert!(bus.next_after(0).is_none());
        assert_eq!(bus.latest_seq(), 2, "seq is not recycled");
        let next = bus.publish(block(0, 2, 0.3));
        assert_eq!(next.seq, 3, "the new run starts after the old cursor");
        assert_eq!(bus.latest().expect("the new block").frame, 0);
    }
}
