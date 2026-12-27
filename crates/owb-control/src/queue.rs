//! Lock-free SPSC event queue.
//!
//! One producer thread pushes [`Event`]s and one consumer thread pops them;
//! both need only `&self`. The ring is a bounded single-producer /
//! single-consumer queue: two monotonic counters, `head` (next slot to pop,
//! written only by the consumer) and `tail` (next slot to push, written only by
//! the producer), indexing a power-of-two slot array through a mask instead of a
//! modulo.
//!
//! Ordering argument: the producer writes a slot and then stores `tail` with
//! `Release`; the consumer loads `tail` with `Acquire` before touching that slot,
//! so the payload is visible before the index that publishes it. Symmetrically,
//! the consumer clears a slot and then stores `head` with `Release`, which the
//! producer loads with `Acquire` before reusing the slot. No locks, no CAS: each
//! counter has exactly one writer, so plain loads/stores suffice.
//!
//! Capacity is rounded up to a power of two, with a minimum of 2 (a ring of 1
//! cannot distinguish full from empty). `push` never blocks and returns `false`
//! when the ring is full; `pop` never blocks and returns `None` when it is empty.
//!
//! Soundness discipline: `EventQueue` is `Sync` only because the API contract is
//! SPSC — at most one thread calls `push` and at most one (other) thread calls
//! `pop`. Calling `push` from two threads at once would let both write the same
//! slot (a data race, i.e. UB), so misuse is a logic error, not something the
//! type system catches. Use one queue per producer.
//!
//! `Drop` is not implemented by hand: the only owning field is a `Box<[...]>`,
//! and dropping it happens only once `EventQueue` itself is dropped, which
//! requires ownership (hence no outstanding `&self`), so leftover `Event`s in
//! the ring are dropped with exclusive access and no aliasing.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::event::Event;

pub struct EventQueue {
    /// Ring length in slots; always a power of two, at least 2.
    capacity: usize,
    /// `capacity - 1`; maps a monotonic counter to a slot index.
    mask: usize,
    /// Next slot to pop. Only the consumer thread stores to it.
    head: AtomicUsize,
    /// Next slot to push. Only the producer thread stores to it.
    tail: AtomicUsize,
    /// Slot storage; a slot holds `Some` exactly between `push` and `pop`.
    slots: Box<[UnsafeCell<Option<Event>>]>,
}

// SAFETY: `&EventQueue` may be shared between threads (that is the whole point:
// the producer and consumer each hold a `&EventQueue`). Under the documented
// SPSC discipline there is exactly one writer of `tail` and one of `head`, and
// each thread only touches a slot it exclusively owns at that moment:
// * the producer touches slot `tail & mask` only while `tail - head < capacity`,
// i.e. after the consumer has cleared it and published `head` with `Release`;
// * the consumer touches slot `head & mask` only while `head != tail`, i.e.
// after the producer wrote it and published `tail` with `Release`.
// Every access is ordered by those Release/Acquire pairs, so no slot is ever
// written and read concurrently, and no two threads write the same slot.
unsafe impl Sync for EventQueue {}

impl EventQueue {
    /// Creates a queue holding at least `capacity` events (rounded up to a power
    /// of two, minimum 2).
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is larger than the largest power of two that fits in
    /// `usize` (allocation would be impossible anyway).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(2).next_power_of_two();
        let slots = (0..capacity)
            .map(|_| UnsafeCell::new(None))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            capacity,
            mask: capacity - 1,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            slots,
        }
    }

    /// Non-blocking; false when full.
    pub fn push(&self, ev: Event) -> bool {
        let tail = self.tail.load(Ordering::Relaxed);
        // Acquire pairs with the consumer's Release store of `head`: it tells us
        // which slots are free again.
        let head = self.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= self.capacity {
            return false;
        }
        let idx = tail & self.mask;
        debug_assert!(idx < self.capacity);
        // SAFETY: this thread is the only producer, so it is the only writer of
        // slot `idx`; the occupancy check above proves the consumer no longer
        // considers that slot live (`tail - head < capacity`), and the Acquire
        // load of `head` ordered its `take()` before this write. The slot was
        // initialised to `None` by `new` and `write` does not drop the stale
        // `None` in place, so no aliasing read or double drop can occur.
        unsafe {
            self.slots[idx].get().write(Some(ev));
        }
        // Release: the payload above must be visible to a consumer that observes
        // this new `tail`.
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        true
    }

    /// Non-blocking; None when empty.
    pub fn pop(&self) -> Option<Event> {
        let head = self.head.load(Ordering::Relaxed);
        // Acquire pairs with the producer's Release store of `tail`: it publishes
        // the slot payload written before it.
        let tail = self.tail.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let idx = head & self.mask;
        debug_assert!(idx < self.capacity);
        // SAFETY: this thread is the only consumer, so it is the only reader and
        // the only `take()`r of slot `idx`; `head != tail` plus the Acquire load
        // of `tail` proves the producer's write to this slot happened before us
        // and that the producer will not touch it again until we publish `head`.
        let ev = unsafe { (*self.slots[idx].get()).take() };
        // Release: the slot is empty again; a producer that observes this `head`
        // may reuse it.
        self.head.store(head.wrapping_add(1), Ordering::Release);
        ev
    }

    /// Number of queued events. Under concurrent use this is a snapshot: the
    /// producer or consumer may change it right after it is read.
    pub fn len(&self) -> usize {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        tail.wrapping_sub(head)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::EventKind;
    use std::thread;

    fn ev(sample: u64) -> Event {
        Event {
            sample,
            kind: EventKind::Transport {
                playing: true,
                beat: None,
            },
        }
    }

    fn param(sample: u64) -> Event {
        Event {
            sample,
            kind: EventKind::Param {
                path: format!("param/{sample}"),
                value: sample as f64 * 0.5,
            },
        }
    }

    #[test]
    fn queue_capacity_rounds_up_to_power_of_two() {
        // A one-slot ring cannot distinguish full from empty, so 0 and 1 map to 2.
        let q = EventQueue::new(0);
        assert_eq!(q.capacity, 2);
        assert!(q.push(ev(0)));
        assert!(q.push(ev(1)));
        assert!(!q.push(ev(2)), "ring of 2 must be full");

        assert_eq!(EventQueue::new(1).capacity, 2);
        assert_eq!(EventQueue::new(2).capacity, 2);
        assert_eq!(EventQueue::new(3).capacity, 4);
        assert_eq!(EventQueue::new(4).capacity, 4);
        assert_eq!(EventQueue::new(5).capacity, 8);
        assert_eq!(EventQueue::new(100).capacity, 128);
    }

    #[test]
    fn queue_empty_pop_returns_none() {
        let q = EventQueue::new(4);
        assert_eq!(q.len(), 0);
        assert!(q.is_empty());
        assert_eq!(q.pop(), None);
        assert_eq!(q.pop(), None);
        assert!(q.is_empty());
    }

    #[test]
    fn queue_full_push_returns_false_then_recovers() {
        let q = EventQueue::new(4);
        for i in 0..4 {
            assert!(q.push(ev(i)), "push {i} into a fresh 4-slot ring");
        }
        assert_eq!(q.len(), 4);
        assert!(!q.is_empty());
        assert!(!q.push(ev(4)), "push into a full ring must return false");
        // A failed push must not corrupt the ring: contents are still the four
        // originals, in order.
        assert_eq!(q.len(), 4);

        assert_eq!(q.pop(), Some(ev(0)));
        assert_eq!(q.len(), 3);
        assert!(q.push(ev(4)), "space freed by pop must be reusable");
        assert!(!q.push(ev(5)), "ring is full again");

        let got: Vec<u64> = std::iter::from_fn(|| q.pop()).map(|e| e.sample).collect();
        assert_eq!(got, vec![1, 2, 3, 4]);
        assert!(q.is_empty());
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn queue_single_thread_fifo_wraps_around() {
        // Capacity 4, 5 rounds x 4 events = 20 pushes over the same 4 slots, so
        // the counters pass the slot array's end four times.
        let q = EventQueue::new(4);
        let mut next = 0u64;
        for round in 0..5 {
            for _ in 0..4 {
                assert!(q.push(param(next)), "round {round}: push {next}");
                next += 1;
            }
            assert_eq!(q.len(), 4);
            assert!(!q.push(param(next)));
            for _ in 0..4 {
                let e = q.pop().expect("event must be present");
                let expected = e.sample;
                assert_eq!(
                    e,
                    param(expected),
                    "round {round}: FIFO order broken at sample {expected}"
                );
            }
            assert!(q.is_empty(), "round {round}: queue must be drained");
            assert_eq!(q.pop(), None);
        }
        assert_eq!(next, 20);
    }

    #[test]
    fn queue_interleaved_push_pop_preserves_fifo() {
        // Fill to capacity, then drain a varying amount each round so head and
        // tail slide around the ring together and it wraps many times.
        let q = EventQueue::new(4);
        let mut pushed = 0u64;
        let mut popped = 0u64;
        for step in 0..50u64 {
            while q.push(ev(pushed)) {
                pushed += 1;
            }
            assert_eq!(q.len(), 4, "step {step}: ring must be exactly full");
            assert!(!q.push(ev(pushed)), "step {step}: full ring must reject");

            let to_pop = 1 + (step % 3) as usize;
            for _ in 0..to_pop {
                assert_eq!(q.pop(), Some(ev(popped)), "step {step}: FIFO order");
                popped += 1;
            }
            assert_eq!(q.len(), 4 - to_pop);
        }
        while let Some(e) = q.pop() {
            assert_eq!(e, ev(popped));
            popped += 1;
        }
        assert_eq!(popped, pushed);
        assert!(q.is_empty());
    }

    #[test]
    fn queue_two_threads_10k_ordered() {
        const N: u64 = 10_000;
        // Small ring: the producer must stall and the slots must be reused many
        // times, which is where ordering bugs would show up.
        let q = EventQueue::new(16);

        thread::scope(|s| {
            let producer = s.spawn(|| {
                let mut i = 0u64;
                while i < N {
                    if q.push(param(i)) {
                        i += 1;
                    } else {
                        thread::yield_now();
                    }
                }
                i
            });

            let mut expected = 0u64;
            while expected < N {
                match q.pop() {
                    Some(e) => {
                        assert_eq!(
                            e,
                            param(expected),
                            "event {expected} arrived out of order or corrupted"
                        );
                        expected += 1;
                    }
                    None => thread::yield_now(),
                }
            }
            assert_eq!(expected, N, "consumer must see every event exactly once");
            assert_eq!(producer.join().expect("producer panicked"), N);
        });

        assert!(q.is_empty(), "queue must be drained after the run");
        assert_eq!(q.len(), 0);
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn queue_holds_mixed_event_kinds() {
        let q = EventQueue::new(4);
        let events = [
            Event {
                sample: 0,
                kind: EventKind::Scene {
                    name: "intro".to_string(),
                },
            },
            Event {
                sample: 1,
                kind: EventKind::Cue {
                    name: "drop".to_string(),
                },
            },
            Event {
                sample: 2,
                kind: EventKind::Transport {
                    playing: false,
                    beat: Some(4.0),
                },
            },
            Event {
                sample: 3,
                kind: EventKind::Param {
                    path: "fx/drive".to_string(),
                    value: 0.75,
                },
            },
        ];
        for e in &events {
            assert!(q.push(e.clone()));
        }
        let got: Vec<Event> = std::iter::from_fn(|| q.pop()).collect();
        assert_eq!(got, events);
    }
}
