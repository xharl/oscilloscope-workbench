//! Lock-free SPSC ring of audio samples.
//!
//! One producer thread — the audio callback — pushes samples with [`Ring::push_slice`] or
//! [`Ring::push_interleaved`]; one consumer thread — the visual side — pulls them with
//! [`Ring::pop_into`]. Neither needs `&mut Ring`. The ring is a bounded single-producer /
//! single-consumer queue: two monotonic counters, `head` (next slot to read, stored only by
//! the consumer) and `tail` (next slot to write, stored only by the producer), indexing a
//! power-of-two slot array through a mask instead of a modulo.
//!
//! # Memory ordering
//!
//! The producer stores the samples into slots `tail .. tail + n` with `Relaxed` stores and
//! then stores `tail + n` with `Release`. The consumer loads `tail` with `Acquire` before
//! reading any slot, so every sample store is ordered before the index that publishes it and
//! the consumer can only see a slot once its value is visible. Symmetrically, the consumer
//! reads its slots, then stores `head` with `Release`; the producer loads `head` with
//! `Acquire` before reusing those slots, so a slot is never overwritten while the consumer
//! still reads it. Each counter has exactly one writer, so plain loads and stores suffice —
//! no read-modify-write (CAS) loop, no lock.
//!
//! # Why one producer / one consumer is safe
//!
//! The slots are `AtomicU32` holding `f32::to_bits` (so a sample round-trips bit for bit,
//! including NaN payloads and signed zero), which means this module needs no `unsafe`: every
//! slot access is a relaxed atomic and the release/acquire pairs above provide the
//! happens-before edges. The SPSC discipline is still what makes the *stream* correct: with
//! two producers both could compute the same `tail` and overwrite each other's samples — no
//! undefined behaviour (all accesses are atomic), but the audio stream would be corrupt.
//! Use one ring per producer.
//!
//! # Never blocking
//!
//! `push_*` never waits: when the ring is full the samples that do not fit are dropped (the
//! newest samples are the ones lost) and counted in [`Ring::drops`]. `push_interleaved`
//! drops whole pairs, never half a stereo frame. `pop_into` never waits either: it returns
//! as many samples as fit in the caller's slice and leaves the rest queued for the next
//! call. The visual side therefore runs at its own pace; when it falls behind, the ring
//! fills, the producer drops, and the audio thread keeps going.
//!
//! # Allocation
//!
//! The slot vector is allocated once in [`Ring::new`] (a power-of-two length, fixed for the
//! life of the ring) and never resized. `push_*`, `pop_into`, `clear` and the accessors
//! allocate nothing, take no locks and log nothing.

use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Default ring capacity in stereo frames: `1 << 16` frames (2^17 samples, ~1.37 s at
/// 48 kHz) — a power of two.
pub const DEFAULT_FRAMES: usize = 1 << 16;

/// Default ring capacity in samples: two channels interleaved at [`DEFAULT_FRAMES`] frames,
/// i.e. `1 << 17` samples.
pub const DEFAULT_SAMPLE_CAPACITY: usize = DEFAULT_FRAMES * 2;

/// A bounded lock-free SPSC ring of `f32` samples.
///
/// `Send + Sync` by construction (every field is `Send + Sync`): share it between the audio
/// thread (push) and the visual thread (pop) through an `Arc`. Never blocks on either side.
#[derive(Debug)]
pub struct Ring {
    /// Ring length in samples; always a power of two, at least 2.
    capacity: usize,
    /// `capacity - 1`; maps a monotonic counter to a slot index.
    mask: usize,
    /// Next slot to read. Only the consumer thread stores to it.
    head: AtomicUsize,
    /// Next slot to write. Only the producer thread stores to it.
    tail: AtomicUsize,
    /// Slot storage: the bit pattern of each queued sample. Allocated once in `new`.
    slots: Vec<AtomicU32>,
    /// Samples dropped by `push_*` because the ring was full — cumulative and diagnostic.
    drops: AtomicU64,
}

impl Default for Ring {
    fn default() -> Self {
        Self::new(DEFAULT_SAMPLE_CAPACITY)
    }
}

impl Ring {
    /// Creates a ring holding at least `capacity` samples, rounded up to a power of two
    /// (minimum 2; a one-slot ring would still work with monotonic counters, but two is the
    /// smallest ring that can hold a stereo frame).
    ///
    /// This is the only place the ring allocates: the slot vector is created here and never
    /// resized afterwards.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is larger than the largest power of two that fits in a `usize`
    /// (the allocation would be impossible anyway).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(2).next_power_of_two();
        let slots = (0..capacity).map(|_| AtomicU32::new(0)).collect();
        Self {
            capacity,
            mask: capacity - 1,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            slots,
            drops: AtomicU64::new(0),
        }
    }

    /// Capacity in samples (a power of two, `>= 2`).
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of samples currently queued. Under concurrent use this is a snapshot: the
    /// producer or consumer may change it right after it is read.
    pub fn len(&self) -> usize {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        tail.wrapping_sub(head)
    }

    /// True when no samples are queued (a snapshot, like [`Ring::len`]).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Samples dropped so far because the ring was full. Cumulative for the life of the
    /// ring (`clear` does not reset it); `Relaxed` is enough for a diagnostic counter.
    pub fn drops(&self) -> u64 {
        self.drops.load(Ordering::Relaxed)
    }

    /// Pushes `data` in order. Never blocks: copies as many samples as fit and drops the
    /// rest (this is how frames go missing when the visual side is behind). Returns how
    /// many samples were actually written.
    ///
    /// Producer side only (one thread).
    pub fn push_slice(&self, data: &[f32]) -> usize {
        let tail = self.tail.load(Ordering::Relaxed);
        // Acquire pairs with the consumer's Release store of `head`: it tells us which
        // slots are free again.
        let head = self.head.load(Ordering::Acquire);
        let free = self.capacity.saturating_sub(tail.wrapping_sub(head));
        let written = data.len().min(free);
        let mut idx = tail & self.mask;
        for sample in &data[..written] {
            // Store the bit pattern, not the float: no arithmetic, so the payload is
            // preserved exactly (NaN payloads and `-0.0` included).
            self.slots[idx].store(sample.to_bits(), Ordering::Relaxed);
            idx = (idx + 1) & self.mask;
        }
        if written > 0 {
            // Release: every sample store above must be visible to a consumer that observes
            // this new `tail`.
            self.tail
                .store(tail.wrapping_add(written), Ordering::Release);
        }
        let dropped = data.len() - written;
        if dropped > 0 {
            self.drops.fetch_add(dropped as u64, Ordering::Relaxed);
        }
        written
    }

    /// Pushes two channels interleaved as `[L0, R0, L1, R1, …]` — the stereo tap layout.
    ///
    /// Whole frames only: the number of pairs is limited by the shorter channel and by the
    /// free space divided by two, so a stereo pair is never split and the ring never waits.
    /// Pairs that do not fit are dropped and counted in [`Ring::drops`]. Returns the number
    /// of samples written (always even).
    ///
    /// Producer side only (one thread).
    pub fn push_interleaved(&self, left: &[f32], right: &[f32]) -> usize {
        let tail = self.tail.load(Ordering::Relaxed);
        // Acquire pairs with the consumer's Release store of `head` (see `push_slice`).
        let head = self.head.load(Ordering::Acquire);
        let free = self.capacity.saturating_sub(tail.wrapping_sub(head));
        let pairs = left.len().min(right.len());
        let frames = pairs.min(free / 2);
        let written = frames * 2;
        let mut idx = tail & self.mask;
        for i in 0..frames {
            self.slots[idx].store(left[i].to_bits(), Ordering::Relaxed);
            idx = (idx + 1) & self.mask;
            self.slots[idx].store(right[i].to_bits(), Ordering::Relaxed);
            idx = (idx + 1) & self.mask;
        }
        if written > 0 {
            // Release publishes every slot store above along with the new `tail`.
            self.tail
                .store(tail.wrapping_add(written), Ordering::Release);
        }
        let dropped = pairs * 2 - written;
        if dropped > 0 {
            self.drops.fetch_add(dropped as u64, Ordering::Relaxed);
        }
        written
    }

    /// Pops up to `out.len()` samples, oldest first, into `out`. Never blocks: if fewer
    /// samples are queued, fewer are written and the rest of `out` is left untouched; what
    /// does not fit in `out` stays queued for the next call. Returns the number of samples
    /// written.
    ///
    /// Consumer side only (one thread).
    pub fn pop_into(&self, out: &mut [f32]) -> usize {
        let head = self.head.load(Ordering::Relaxed);
        // Acquire pairs with the producer's Release store of `tail`: the sample stores that
        // happened before it are visible from here on.
        let tail = self.tail.load(Ordering::Acquire);
        let available = tail.wrapping_sub(head);
        let read = available.min(out.len());
        let mut idx = head & self.mask;
        for slot in &mut out[..read] {
            *slot = f32::from_bits(self.slots[idx].load(Ordering::Relaxed));
            idx = (idx + 1) & self.mask;
        }
        if read > 0 {
            // Release: the slots are free again; a producer that observes this `head` may
            // reuse them.
            self.head.store(head.wrapping_add(read), Ordering::Release);
        }
        read
    }

    /// Empties the ring (both counters back to zero), keeping the allocation and the
    /// cumulative [`Ring::drops`] count.
    ///
    /// This is a setup / host-reset operation: call it only when neither the producer nor
    /// the consumer is running (it is not part of the audio path).
    pub fn clear(&self) {
        self.head.store(0, Ordering::Release);
        self.tail.store(0, Ordering::Release);
    }
}
