//! The audio-thread side of the mixer.
//!
//! The host beat is the timeline's key: frame `k` covers beats `[k·bpf, (k+1)·bpf)` with
//! `bpf = n / fs · bpm / 60`, which is exactly `n` samples of the host stream — so inside a
//! block the cursor is just a sample counter and the timeline is sample-true. Each block
//! starts by re-reading the host position and snapping the (frame, sample) cursor to it
//! (a DAW seek, a tempo change or a stop all arrive as a different frame index), and the
//! producer is told the next index (`want`) so it renders ahead of the beat.
//!
//! Per sample the output is the mixer: `X = shape_x·shape[0] + music_l·music[0]`,
//! `Y = shape_y·shape[1] + music_r·music[1]`, with the gains ramped per sample
//! ([`RampedGains`]) — the same [`owb_dsp::mix::mix_into`] arithmetic the offline render
//! runs, so a live run and `owb project render --music` agree sample for sample. Every
//! output sample is also pushed to the post-mix tap ring (the preview's feed: what the
//! scope draws is what the tap carries).
//!
//! Correctness does not depend on the producer's timing: when the ring has no entry for the
//! grid index the cursor needs — activation, a seek, or an offline bounce (`freewheel`) that
//! outruns the producer — the frame is rendered inline from the document through the
//! [`FrameSource`] the plugin supplies. The frame the source returns is `frame_at` of the
//! frame centre (`(k + 0.5)·bpf`), the same pure function the producer's ring carries, so the
//! frame *source* can never change a sample — only the cost. Starvation (no document: no
//! source, no ring entry) still repeats the last valid frame and bumps the underrun counter.

use std::sync::atomic::Ordering;

use owb_core::frame::Frame;
use owb_dsp::mix::{MixGains, RampedGains};

use crate::shared::Shared;

/// Centre beat of grid frame `k`: `(k + 0.5)·bpf`, with `bpf = n / fs · bpm / 60` — the rule
/// `owb project render` uses and the producer renders at. `n` = samples per frame, `fs` = the
/// stream sample rate, `bpm` = the transport tempo.
///
/// Keep the statement order: `bpf` first, then `(k + 0.5) * bpf`, exactly like the producer,
/// so both paths produce the same `f64` beat bit for bit.
pub fn grid_beat(k: u64, n: u32, fs: f64, bpm: f64) -> f64 {
    let bpf = n as f64 / fs * (bpm / 60.0);
    (k as f64 + 0.5) * bpf
}

/// The deterministic frame source: the document's timeline frame for grid index `k`, or
/// `None` when no document is loaded. Must be a pure function of `k` (same document, same
/// transport) — the ring and this path have to return bit-identical frames.
pub type FrameSource<'a> = &'a mut dyn FnMut(u64) -> Option<Frame>;

/// The block's transport, resolved by the plugin from the host (or defaults).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlockView {
    /// Host transport playing.
    pub playing: bool,
    /// Tempo in bpm: the host's when usable, else the project's, else 120.
    pub bpm: f64,
    /// Beat at the first sample of the block.
    pub pos_beats: f64,
    /// Sample rate in Hz: the host's when usable, else the plugin's stored rate.
    pub fs: f64,
}

/// One ring entry: the timeline frame index `k` beside the frame the engine rendered for
/// the middle of its span. The engine's own `Frame::index` is local to the oscillation's
/// scan, so the grid index travels with the frame instead.
pub type RingEntry = (u64, Frame);

/// The audio-side mixer state: the frame cursor, the ring consumer, the gain ramp and the
/// post-mix tap.
pub struct MixRt {
    /// Frames rendered ahead by the producer thread.
    consumer: rtrb::Consumer<RingEntry>,
    /// The frame being played (`None` before the first one arrives).
    frame: Option<Frame>,
    /// Index of `frame` (`-1` = none).
    k: i64,
    /// Sample index inside `frame` for the next output sample.
    pos: usize,
    /// Samples per frame of the loaded project (0 = no document).
    n: u32,
    /// Per-sample smoothed gains.
    gains: RampedGains,
    /// Post-mix tap: every output sample is copied here for the visual side.
    tap: Option<rtrb::Producer<f32>>,
    /// Frames taken on a jump (seek / tempo change / start) — diagnostics.
    pub jumps: u64,
}

impl MixRt {
    /// Build the audio side around the consumer end of the frame ring and the producer end
    /// of the post-mix tap (both created once, never reallocated).
    pub fn new(consumer: rtrb::Consumer<RingEntry>, tap: Option<rtrb::Producer<f32>>) -> Self {
        Self {
            consumer,
            frame: None,
            k: -1,
            pos: 0,
            n: 0,
            // The four parameter defaults (shape 1,1 · music 1,1): no ramp on the first block.
            gains: RampedGains::new(MixGains::SUM, 0),
            tap,
            jumps: 0,
        }
    }

    /// Length of the per-sample gain ramp (samples; 0 = every gain change is a step).
    pub fn set_ramp_len(&mut self, samples: u32) {
        let current = self.gains.target();
        self.gains = RampedGains::new(current, samples);
    }

    /// Aim the mixer gains at `target` (ramped over the ramp length).
    pub fn set_gains(&mut self, target: MixGains) {
        self.gains.set(target);
    }

    /// Process one block in place: `channels[0]` = left (X), `channels[1]` = right (Y).
    /// Returns how many samples were pushed to the post-mix tap.
    ///
    /// `render` is the deterministic frame source for a grid index the ring has no entry
    /// for (see [`FrameSource`]); `None` when no document is loaded, which falls back to
    /// the repeat-the-last-frame starvation rule.
    pub fn process(
        &mut self,
        channels: &mut [&mut [f32]],
        view: &BlockView,
        shared: &Shared,
        render: FrameSource<'_>,
    ) -> usize {
        shared.set_transport(view.playing, view.bpm, view.pos_beats);
        shared.set_fs(view.fs);
        self.n = shared.n();
        if channels.len() < 2 {
            return 0;
        }
        let (l, r) = {
            let (head, tail) = channels.split_at_mut(1);
            let l: &mut [f32] = &mut *head[0];
            let r: &mut [f32] = &mut *tail[0];
            (l, r)
        };
        let len = l.len().min(r.len());
        if len == 0 {
            return 0;
        }
        let n = self.n as usize;

        // Snap the cursor to where the host beat says this block starts.
        if self.n > 0 && view.fs > 0.0 && view.bpm > 0.0 {
            let bpf = self.n as f64 / view.fs * (view.bpm / 60.0);
            if bpf > 0.0 {
                let frac = (view.pos_beats.max(0.0) / bpf).max(0.0);
                let k0 = frac.floor() as i64;
                let pos0 = (((frac - k0 as f64) * self.n as f64).round() as i64)
                    .clamp(0, self.n as i64 - 1) as usize;
                if k0 != self.k {
                    self.jump(k0, pos0, shared, render);
                } else if view.playing {
                    self.pos = pos0;
                }
                // Stopped on the same frame: leave the cursor alone — the frame keeps
                // looping (a held picture) while the music runs on.
            }
        }

        let mut tapped = 0usize;
        for i in 0..len {
            let g = self.gains.next();
            let (sx, sy) = match &self.frame {
                Some(f) if self.pos < f.n as usize && 2 * (self.pos + 1) <= f.xy.len() => {
                    (f.xy[2 * self.pos], f.xy[2 * self.pos + 1])
                }
                _ => (0.0, 0.0),
            };
            let il = if l[i].is_finite() { l[i] } else { 0.0 };
            let ir = if r[i].is_finite() { r[i] } else { 0.0 };
            let ol = sx * g.shape[0] + il * g.music[0];
            let or = sy * g.shape[1] + ir * g.music[1];
            l[i] = ol;
            r[i] = or;
            if let Some(tap) = self.tap.as_mut() {
                if tap.slots() >= 2 {
                    let _ = tap.push(ol);
                    let _ = tap.push(or);
                    tapped += 2;
                }
            }
            if n > 0 {
                self.pos += 1;
                if self.pos >= n {
                    self.pos = 0;
                    if view.playing {
                        self.advance(shared, render);
                    }
                }
            }
        }
        tapped
    }

    /// A block starts on a different frame than the one being played: drop stale frames,
    /// take frame `k0` from the ring if the producer has it, else render it from the
    /// document through `render`; failing both, repeat the last valid frame. Line the
    /// producer up on `k0 + 1`.
    fn jump(&mut self, k0: i64, pos0: usize, shared: &Shared, render: FrameSource<'_>) {
        let k = k0.max(0) as u64;
        self.drop_before(k);
        let head = self.consumer.peek().ok().map(|entry| entry.0);
        if head == Some(k) {
            if let Ok((_, frame)) = self.consumer.pop() {
                self.frame = Some(frame);
                self.k = k0;
            }
            self.pos = pos0;
            self.jumps += 1;
            shared.set_want(k + 1);
        } else if let Some(frame) = render(k) {
            // The ring has no entry for `k`: render the frame from the document instead of
            // repeating a stale one. The frame is `frame_at` of the same centre beat the
            // producer rendered at, so the output is the offline rule whatever the producer
            // is doing. Any entries ahead of the target are out of order for this position:
            // clear them so the producer's stream restarts at `k + 1`.
            while self.consumer.pop().is_ok() {}
            self.frame = Some(frame);
            self.k = k0;
            self.pos = pos0;
            self.jumps += 1;
            shared.set_want(k + 1);
        } else {
            if head.is_some() {
                // Entries for beats ahead of the seek target: the ring is out of order
                // for this position (the producer rendered past the old cursor). Clear it
                // so the producer's stream restarts in order at `k`.
                while self.consumer.pop().is_ok() {}
            }
            // Not there yet: repeat the last valid frame and ask for the same index again.
            self.pos = pos0;
            shared.underruns.fetch_add(1, Ordering::Relaxed);
            shared.set_want(k);
        }
        shared.bump_epoch();
    }

    /// The current frame is used up: take the next one (`k + 1`) from the ring or render
    /// it; with neither, repeat the last valid frame on starvation.
    fn advance(&mut self, shared: &Shared, render: FrameSource<'_>) {
        let want = (self.k + 1).max(0) as u64;
        self.drop_before(want);
        let head = self.consumer.peek().ok().map(|entry| entry.0);
        if head == Some(want) {
            if let Ok((_, frame)) = self.consumer.pop() {
                self.frame = Some(frame);
                self.k = want as i64;
            }
            shared.set_want(want + 1);
        } else if let Some(frame) = render(want) {
            // Offline / fast hosts: the ring has not caught up — render the frame inline.
            if head.is_some() {
                // A future frame where `want` should be: the ordering was broken by a
                // seek. Clear the ring and have the producer restart at `want + 1`.
                while self.consumer.pop().is_ok() {}
                shared.bump_epoch();
            }
            self.frame = Some(frame);
            self.k = want as i64;
            shared.set_want(want + 1);
        } else {
            if head.is_some() {
                // A future frame where `want` should be: the ordering was broken by a
                // seek. Clear the ring and have the producer restart at `want`.
                while self.consumer.pop().is_ok() {}
                shared.bump_epoch();
            }
            shared.underruns.fetch_add(1, Ordering::Relaxed);
            shared.set_want(want);
        }
    }

    /// Pop frames the cursor has already passed.
    fn drop_before(&mut self, k: u64) {
        while self.consumer.peek().ok().is_some_and(|entry| entry.0 < k) {
            let _ = self.consumer.pop();
        }
    }
}
