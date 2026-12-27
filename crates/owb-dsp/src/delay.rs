//! Frame delay line.
//!
//! A `Delay` holds `frames_delay` whole frames in a ring. The ring starts filled
//! with zeros, so the first `frames_delay` output frames are silent (warm-up)
//! and a pushed frame comes out exactly `frames_delay` calls later. `frames_delay
//! == 0` is a pass-through.
//!
//! Frame data is copied into a slot of the configured size `n`, so an input frame
//! with a different length is truncated or zero-padded rather than trusted; the
//! output always carries `n` samples. The output's `index` and `generation` are
//! taken from the *incoming* frame (the transport clock keeps running while the
//! audio is delayed), while `xy`/`z` come from the slot.
use owb_core::frame::Frame;

pub struct Delay {
    /// Delay length in frames: the number of slots in the ring.
    frames_delay: usize,
    /// Samples per frame; the output always has exactly this many samples.
    n: u32,
    /// Ring of stored frames, oldest at `pos`. Empty when `frames_delay == 0`.
    slots: Vec<Frame>,
    /// Write (and oldest-frame read) cursor into `slots`.
    pos: usize,
}

impl Delay {
    /// `frames_delay` frames of delay; `n` samples per frame.
    pub fn new(frames_delay: usize, n: u32) -> Self {
        Self {
            frames_delay,
            n,
            slots: vec![Frame::new(0, n); frames_delay],
            pos: 0,
        }
    }

    /// Push `frame`, return the frame delayed by `frames_delay`.
    pub fn process(&mut self, frame: &Frame) -> Frame {
        // Zero delay has no slot to read from: the input is the output, still
        // trimmed/padded to the configured `n` like every stored slot.
        if self.frames_delay == 0 {
            let mut out = self.padded_copy(frame);
            out.index = frame.index;
            out.generation = frame.generation;
            return out;
        }

        // The oldest slot is what the line emits now; the input takes its place.
        let mut out = self.slots[self.pos].clone();
        out.index = frame.index;
        out.generation = frame.generation;

        self.slots[self.pos] = self.padded_copy(frame);
        self.pos = (self.pos + 1) % self.frames_delay;
        out
    }

    /// A frame of exactly `self.n` samples holding `frame`'s data, truncated or
    /// zero-padded: the one place that defines the output geometry.
    fn padded_copy(&self, frame: &Frame) -> Frame {
        let mut out = Frame::new(0, self.n);
        let take = out.xy.len().min(frame.xy.len());
        out.xy[..take].copy_from_slice(&frame.xy[..take]);
        if let Some(z) = &frame.z {
            let n = self.n as usize;
            let mut zs = vec![0.0f32; n];
            let ztake = n.min(z.len());
            zs[..ztake].copy_from_slice(&z[..ztake]);
            out.z = Some(zs);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame whose samples all carry `tag`, so push order is recoverable.
    fn tagged(index: u64, n: u32, tag: f32) -> Frame {
        Frame::from_xy(index, n, vec![tag; 2 * n as usize])
    }

    fn is_silent(f: &Frame) -> bool {
        f.xy.iter().all(|v| *v == 0.0)
    }

    #[test]
    fn delay_two_frames_outputs_zeros_then_the_pushed_frame() {
        let n = 4;
        let mut d = Delay::new(2, n);
        let a = Frame::from_xy(10, n, vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]);

        let first = d.process(&a);
        assert!(is_silent(&first), "first output must be warm-up silence");
        assert_eq!(first.n, n);
        assert_eq!(first.index, 10, "output carries the transport index");

        let second = d.process(&a);
        assert!(is_silent(&second), "second output is still warm-up");

        let third = d.process(&a);
        assert_eq!(third.xy, a.xy, "the pushed frame appears after 2 frames");
        assert_eq!(third.n, n);

        // The line stays exactly 2 pushes behind: B first pushed on call 4
        // cannot appear before call 6.
        let b = tagged(11, n, 0.75);
        assert_eq!(d.process(&b).xy, a.xy, "call 4 still emits A");
        assert_eq!(d.process(&b).xy, a.xy, "call 5 still emits A");
        assert_eq!(d.process(&b).xy, b.xy, "call 6 emits B, 2 pushes late");
    }

    #[test]
    fn delay_one_frame_outputs_one_zero_then_the_frame() {
        let n = 2;
        let mut d = Delay::new(1, n);
        let a = tagged(0, n, 0.5);
        assert!(is_silent(&d.process(&a)));
        assert_eq!(d.process(&a).xy, a.xy);
    }

    #[test]
    fn delay_zero_frames_is_a_pass_through() {
        let n = 3;
        let mut d = Delay::new(0, n);
        let a = Frame::from_xy(5, n, vec![0.1, -0.2, 0.3, -0.4, 0.5, -0.6]);
        for _ in 0..3 {
            let out = d.process(&a);
            assert_eq!(out.xy, a.xy);
            assert_eq!(out.index, a.index);
            assert_eq!(out.n, n);
        }
    }

    #[test]
    fn delay_emits_frames_in_push_order() {
        let n = 2;
        let mut d = Delay::new(3, n);
        let a = tagged(0, n, 1.0);
        let b = tagged(1, n, 2.0);
        let c = tagged(2, n, 3.0);

        let mut out = Vec::new();
        for f in [&a, &b, &c] {
            out.push(d.process(f));
        }
        assert!(out.iter().all(is_silent), "first 3 outputs are zeros");

        out.clear();
        for f in [&a, &b, &c] {
            out.push(d.process(f));
        }
        assert_eq!(out[0].xy, a.xy, "A after 3 frames");
        assert_eq!(out[1].xy, b.xy, "B after 3 frames");
        assert_eq!(out[2].xy, c.xy, "C after 3 frames");
    }

    #[test]
    fn delay_pads_or_truncates_to_the_configured_n() {
        let zero2 = tagged(0, 2, 0.0);
        let zero4 = tagged(0, 4, 0.0);

        // A frame longer than the configured n is truncated when stored, so the
        // call after next emits only the first n samples of it.
        let mut narrow_slot = Delay::new(1, 2);
        narrow_slot.process(&zero2);
        let long = tagged(1, 4, 0.5);
        narrow_slot.process(&long);
        assert_eq!(
            narrow_slot.process(&zero2).xy,
            vec![0.5, 0.5, 0.5, 0.5],
            "long input truncated to n = 2"
        );

        // ... and a short input is zero-padded, never indexed out of bounds.
        let mut wide_slot = Delay::new(1, 4);
        wide_slot.process(&zero4);
        let narrow = tagged(1, 2, 0.25);
        wide_slot.process(&narrow);
        assert_eq!(
            wide_slot.process(&zero4).xy,
            vec![0.25, 0.25, 0.25, 0.25, 0.0, 0.0, 0.0, 0.0],
            "short input zero-padded to n = 4"
        );
    }

    #[test]
    fn delay_carries_z_through_the_ring() {
        let n = 3;
        let mut d = Delay::new(2, n);
        let mut a = tagged(0, n, 0.4);
        a.z = Some(vec![0.1, 0.2, 0.3]);

        d.process(&a);
        d.process(&a);
        let out = d.process(&a);
        assert_eq!(out.xy, a.xy);
        assert_eq!(out.z, a.z, "intensity follows the delayed frame");

        // An input without z still leaves a slot that has none.
        let mut clear = tagged(1, n, 0.0);
        clear.z = None;
        d.process(&clear);
        d.process(&clear);
        assert_eq!(d.process(&clear).z, None);
    }

    #[test]
    fn delay_empty_frame_does_not_panic() {
        let mut d = Delay::new(2, 0);
        let empty = Frame::new(0, 0);
        for _ in 0..4 {
            let out = d.process(&empty);
            assert_eq!(out.n, 0);
            assert!(out.xy.is_empty());
        }

        let mut zero = Delay::new(0, 0);
        assert!(zero.process(&empty).xy.is_empty());
    }

    /// Issue #16: `frames_delay == 0` must trim/pad to the configured `n` like
    /// every other path, instead of returning the input frame untouched.
    #[test]
    fn issue_16_zero_delay_frame_carries_the_configured_length() {
        let short = Frame::from_xy(7, 2, vec![0.1, 0.2, 0.3, 0.4]);

        let zero = Delay::new(0, 4).process(&short);
        assert_eq!(zero.n, 4, "zero-delay output must carry n = 4 samples");
        assert_eq!(zero.xy.len(), 8, "zero-delay xy must be interleaved 2*n");
        assert_eq!(
            zero.xy,
            vec![0.1, 0.2, 0.3, 0.4, 0.0, 0.0, 0.0, 0.0],
            "short input zero-padded to n = 4"
        );
        assert_eq!(zero.index, short.index, "index comes from the input frame");

        // ... and it matches the shape the one-frame path produces for the same
        // input once the ring has warmed up.
        let mut one = Delay::new(1, 4);
        one.process(&short);
        let delayed = one.process(&short);
        assert_eq!(zero.n, delayed.n, "zero delay vs one frame: n differs");
        assert_eq!(zero.xy, delayed.xy, "zero delay vs one frame: xy differs");

        // A long input is truncated, never passed through whole.
        let long = Frame::from_xy(9, 4, vec![0.5; 8]);
        let zero = Delay::new(0, 2).process(&long);
        assert_eq!(zero.n, 2);
        assert_eq!(zero.xy, vec![0.5, 0.5, 0.5, 0.5]);

        // z follows the same trim.
        let mut with_z = Frame::from_xy(11, 2, vec![0.0; 4]);
        with_z.z = Some(vec![0.25, 0.5]);
        let zero = Delay::new(0, 4).process(&with_z);
        assert_eq!(zero.z, Some(vec![0.25, 0.5, 0.0, 0.0]));
    }
}
