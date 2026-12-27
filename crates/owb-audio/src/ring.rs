//! Frame ring buffer.
use owb_core::frame::Frame;

/// Bounded FIFO of frames, capacity in frames. A real device callback wraps this in
/// an SPSC structure; here it is a plain single-threaded ring.
///
/// The backing storage is allocated once by `new` and slots are reused as the
/// indices wrap, so `push` / `pop` are O(1), nothing allocates on the audio
/// path, and FIFO order survives any number of full/empty turns.
///
/// A capacity of `0` would make the ring useless (every push would fail and
/// `capacity()` would be a lie against `len() <= capacity()`), so `new` raises
/// it to `1` and the ring can always hold one frame.
#[derive(Debug)]
pub struct FrameRing {
    /// Slot storage, fixed at construction; `None` marks a free slot.
    slots: Vec<Option<Frame>>,
    /// Index of the oldest frame (the read position).
    head: usize,
    /// Number of occupied slots, `0..=slots.len()`.
    len: usize,
}

impl FrameRing {
    /// New ring holding at most `capacity` frames; `capacity == 0` is treated
    /// as `1` (see the type docs).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            slots: (0..capacity).map(|_| None).collect(),
            head: 0,
            len: 0,
        }
    }

    /// False when full (the frame is dropped).
    pub fn push(&mut self, frame: Frame) -> bool {
        if self.len == self.slots.len() {
            return false;
        }
        let tail = (self.head + self.len) % self.slots.len();
        self.slots[tail] = Some(frame);
        self.len += 1;
        true
    }

    /// Oldest frame, or `None` when empty.
    pub fn pop(&mut self) -> Option<Frame> {
        if self.len == 0 {
            return None;
        }
        let frame = self.slots[self.head].take();
        self.head = (self.head + 1) % self.slots.len();
        self.len -= 1;
        frame
    }

    /// Number of frames currently queued.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Frames the ring can hold (`>= 1`).
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One-sample frame whose index makes the ordering visible in assertions.
    fn frame(index: u64) -> Frame {
        Frame::from_xy(index, 1, vec![index as f32, -(index as f32)])
    }

    #[test]
    fn ring_push_into_full_capacity_returns_false() {
        let mut ring = FrameRing::new(2);
        assert_eq!(ring.capacity(), 2);
        assert!(ring.is_empty());
        assert_eq!(ring.len(), 0);

        assert!(ring.push(frame(1)), "first frame fits");
        assert!(ring.push(frame(2)), "second frame fits");
        assert!(!ring.push(frame(3)), "third frame must be rejected");
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.capacity(), 2);

        // FIFO: the rejected frame is gone, the accepted ones come out in order.
        assert_eq!(ring.pop().map(|f| f.index), Some(1));
        assert_eq!(ring.pop().map(|f| f.index), Some(2));
        assert_eq!(ring.pop().map(|f| f.index), None);
        assert!(ring.is_empty());
        assert_eq!(ring.len(), 0);
    }

    #[test]
    fn ring_wraps_around_and_keeps_fifo_order() {
        let mut ring = FrameRing::new(3);

        // Ten push/pop pairs through a capacity-3 ring: head and tail wrap
        // three times, and every frame must still come back in order.
        for k in 0..10u64 {
            assert!(ring.push(frame(k)), "push {k} must fit");
            let got = ring.pop().expect("just pushed a frame");
            assert_eq!(got.index, k, "FIFO order broken");
            assert!(ring.is_empty());
        }

        // Fill to the brim, rotate one slot, refill: order must survive the wrap.
        for i in 0..3 {
            assert!(ring.push(frame(i)), "fill slot {i}");
        }
        assert_eq!(ring.pop().map(|f| f.index), Some(0));
        assert!(ring.push(frame(3)), "wrapped slot is free again");
        assert_eq!(ring.len(), 3);
        for i in 1..4 {
            assert_eq!(ring.pop().map(|f| f.index), Some(i), "order after wrap");
        }
        assert_eq!(ring.pop().map(|f| f.index), None);
    }

    #[test]
    fn ring_zero_capacity_is_treated_as_one() {
        let mut ring = FrameRing::new(0);
        assert_eq!(ring.capacity(), 1);
        assert!(ring.is_empty());
        assert!(ring.push(frame(7)), "one frame always fits");
        assert!(!ring.push(frame(8)), "capacity is one");
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.pop().map(|f| f.index), Some(7));
        assert!(ring.pop().is_none());
    }

    #[test]
    fn ring_preserves_frame_payload() {
        let mut ring = FrameRing::new(2);
        let mut f = Frame::from_xy(42, 2, vec![0.25, -0.25, 0.5, -0.5]);
        f.z = Some(vec![0.125, 0.875]);
        f.generation = 7;

        assert!(ring.push(f.clone()));
        assert!(ring.push(Frame::new(43, 1)));
        assert_eq!(ring.pop(), Some(f), "payload must round-trip unchanged");
        assert_eq!(ring.pop().map(|f| f.index), Some(43));
    }
}
