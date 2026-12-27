//! MIDI clock follower.
//!
//! [`MidiClockFollower`] turns the 24-ppqn tick stream parsed by [`crate::midi`] into a smooth
//! transport estimate — `bpm`, `beat`, `playing`, `valid` — for the project timeline.
//!
//! The follower is a **pure function of the `(message, timestamp)` stream**: it owns no
//! thread, no clock and no randomness, so the same stream always yields the same estimates.
//! The caller passes its own monotonic time to [`MidiClockFollower::on_message`] and asks for
//! the transport at any later instant with [`MidiClockFollower::estimate`].
//!
//! # Model
//!
//! * A `Clock` byte is one tick: while playing, the beat advances by `1/24` (a quarter note
//! is 24 ticks), exactly as [`crate::time::TempoMap`] counts beats.
//! * `Start` → beat 0, playing, tick history cleared. `Stop` → playing off, beat frozen where
//! it stands. `Continue` → playing on, beat kept.
//! * `estimate(now)` extrapolates the beat from the last tick at the estimated tempo, so the
//! beat is smooth *between* ticks and does not jump when the next tick arrives.
//!
//! # Tempo estimation
//!
//! The tick period is the **least-squares slope of tick time against tick index** over the
//! last [`WINDOW_TICKS`] ticks (a 64-tick, ~1.3 s window at 120 bpm). A per-tick 1-pole EMA
//! cannot meet the brief's own accuracy target: with ±5 ms arrival jitter the *interval*
//! jitter is ±10 ms, i.e. ~20 % of the period, and an EMA's steady-state error is
//! `σ·sqrt(α/(2−α))` — about 4.5 % at α = 0.1. Averaging over a window instead shrinks the
//! slope's noise by `1/N^1.5` (~0.1 % at N = 64) while still following a tempo change: the
//! 120 → 128 bpm step is inside the window's 0.5 % band after 53 ticks.
//!
//! Outliers are rejected before they reach the window:
//!
//! * An interval **shorter than half a tick** cannot be a new tick — that is a doubled clock
//! byte. It is dropped outright (no beat, no tick count, no sample), which keeps the window's
//! tick spacing uniform; after [`RELOCK_AFTER`] such clocks in a row the stream really is
//! faster, so the period re-locks on the observed interval.
//! * An interval **longer than [`GAP_RATIO`] ticks** is a dropped tick: the gap is filled with
//! interpolated samples so the fit sees the missing ticks, and a *second* one in a row is a
//! tempo drop, which re-locks on the new interval.
//! * A non-finite or non-monotonic timestamp carries no timing information and is ignored.
//!
//! Every reported tempo is clamped to `20..=300` bpm, and `valid` only turns true after
//! [`LOCK_TICKS`] ticks, by which point the window holds enough samples for the fit to be
//! accurate.

use std::collections::VecDeque;

use crate::midi::MidiMsg;

/// MIDI System Real-Time Clock resolution: 24 ticks per quarter note (MIDI 1.0).
pub const TICKS_PER_BEAT: f64 = 24.0;

/// Slowest tempo the follower reports.
pub const MIN_BPM: f64 = 20.0;

/// Fastest tempo the follower reports.
pub const MAX_BPM: f64 = 300.0;

/// Tempo assumed before the first tick is measured (and after `Start`, which resets the
/// history) — the same fallback [`crate::time`] uses for a missing tempo.
const DEFAULT_BPM: f64 = 120.0;

/// Seconds per minute — the bridge between BPM and ticks/second.
const SECONDS_PER_MINUTE: f64 = 60.0;

/// Shortest representable tick period (the [`MAX_BPM`] end of the clamp).
const MIN_PERIOD_SECS: f64 = SECONDS_PER_MINUTE / (MAX_BPM * TICKS_PER_BEAT);

/// Longest representable tick period (the [`MIN_BPM`] end of the clamp).
const MAX_PERIOD_SECS: f64 = SECONDS_PER_MINUTE / (MIN_BPM * TICKS_PER_BEAT);

/// Tick period assumed before any interval has been measured.
const DEFAULT_PERIOD_SECS: f64 = SECONDS_PER_MINUTE / (DEFAULT_BPM * TICKS_PER_BEAT);

/// Ticks that must arrive before the estimate is reported as `valid`.
pub const LOCK_TICKS: u64 = 24;

/// Number of tick times the tempo fit keeps (64 ticks ≈ 1.33 s at 120 bpm, 2.67 beats).
const WINDOW_TICKS: usize = 64;

/// Samples needed before the window overrides the running period estimate.
///
/// Below this the fit is a two- or three-point slope, whose ±5 ms jitter noise would be tens
/// of percent; keeping the last good period is far quieter. `LOCK_TICKS` is well past it, so
/// a `valid` estimate always rests on a real fit.
const MIN_FIT_SAMPLES: usize = 8;

/// A clock arriving sooner than this fraction of a tick after the previous one is not a new
/// tick. The 0.5 % guard band over one half covers the period estimate's own error: ±5 ms
/// arrival jitter at 120 bpm can never produce an interval below 0.52 ticks, and a doubled
/// byte sits at 0.50.
const HALF_TICK_RATIO: f64 = 0.505;

/// An interval longer than this many ticks is a gap in the stream, not a tick spacing.
const GAP_RATIO: f64 = 1.75;

/// Consecutive short intervals (or consecutive long ones) that mean the tempo really changed
/// rather than a byte being duplicated (or lost).
const RELOCK_AFTER: u32 = 3;

/// Consecutive long intervals after which the spacing itself is the new tempo: one dropped
/// tick is a gap to be filled, two in a row are a slower stream.
const GAP_RELOCK_AFTER: u32 = 2;

/// Longest gap that is filled with interpolated samples; longer gaps are treated as a jump.
const MAX_FILLED_TICKS: f64 = 8.0;

/// Transport state estimated from a MIDI clock stream.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockEstimate {
    /// Tempo in beats per minute, always finite and inside `20..=300`.
    pub bpm: f64,
    /// Timeline position in beats, extrapolated from the last tick.
    pub beat: f64,
    /// `true` between `Start`/`Continue` and `Stop`.
    pub playing: bool,
    /// `false` until at least [`LOCK_TICKS`] ticks have been seen since `Start`.
    pub valid: bool,
}

impl Default for ClockEstimate {
    fn default() -> Self {
        Self {
            bpm: DEFAULT_BPM,
            beat: 0.0,
            playing: false,
            valid: false,
        }
    }
}

/// Coerce a measured period into the representable band (`20..=300` bpm).
fn clamp_period(period_secs: f64) -> f64 {
    if !period_secs.is_finite() || period_secs <= 0.0 {
        return DEFAULT_PERIOD_SECS;
    }
    period_secs.clamp(MIN_PERIOD_SECS, MAX_PERIOD_SECS)
}

/// Follows a MIDI clock stream into a transport estimate.
///
/// ```
/// use owb_control::{clock::MidiClockFollower, midi::MidiMsg};
///
/// let mut follower = MidiClockFollower::new();
/// follower.on_message(&MidiMsg::Start, 0.0);
/// let tick = 60.0 / (120.0 * 24.0); // 120 bpm, 24 ppqn
/// for k in 1..=48 {
/// follower.on_message(&MidiMsg::Clock, k as f64 * tick);
/// }
/// let estimate = follower.estimate(48.0 * tick);
/// assert!(estimate.valid);
/// assert!((estimate.bpm - 120.0).abs() < 1e-9);
/// assert!((estimate.beat - 2.0).abs() < 1e-9);
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct MidiClockFollower {
    /// Transport is running (`Start`/`Continue` seen, no `Stop` since).
    playing: bool,
    /// Beat position at `anchor_secs`.
    beat: f64,
    /// Time the current `beat` refers to: the fitted time of the newest tick, or the
    /// `Start`/`Stop`/`Continue` instant when the tick history was cut.
    anchor_secs: f64,
    /// Tick period in seconds, always finite and inside the 20..=300 bpm band.
    period_secs: f64,
    /// Ticks seen since `Start` (drives `valid`).
    ticks: u64,
    /// Arrival time of the previous clock byte, accepted or not — the reference for deciding
    /// whether the next byte is a tick at all.
    prev_clock: Option<f64>,
    /// Arrival time of the newest sampled tick.
    last_tick: Option<f64>,
    /// Arrival time of the most recent rejected (too-early) clock.
    last_short: Option<f64>,
    /// Consecutive too-early clocks currently pending.
    dropped: u32,
    /// Consecutive long intervals currently pending.
    gap_run: u32,
    /// Tick times the tempo fit is computed over, oldest first.
    samples: VecDeque<f64>,
}

impl Default for MidiClockFollower {
    fn default() -> Self {
        Self::new()
    }
}

impl MidiClockFollower {
    /// A follower that has seen nothing: stopped, beat 0, tempo 120, not valid.
    pub fn new() -> Self {
        Self {
            playing: false,
            beat: 0.0,
            anchor_secs: 0.0,
            period_secs: DEFAULT_PERIOD_SECS,
            ticks: 0,
            prev_clock: None,
            last_tick: None,
            last_short: None,
            dropped: 0,
            gap_run: 0,
            samples: VecDeque::with_capacity(WINDOW_TICKS),
        }
    }

    /// Feed one parsed message with its arrival time in seconds (the caller's monotonic
    /// clock).
    ///
    /// Messages other than `Clock`/`Start`/`Continue`/`Stop` are ignored, as is any message
    /// whose timestamp is not finite.
    pub fn on_message(&mut self, msg: &MidiMsg, at_secs: f64) {
        if !at_secs.is_finite() {
            return;
        }
        match msg {
            MidiMsg::Clock => self.on_clock(at_secs),
            MidiMsg::Start => self.on_start(at_secs),
            MidiMsg::Continue => self.on_continue(at_secs),
            MidiMsg::Stop => self.on_stop(at_secs),
            _ => {}
        }
    }

    /// Best estimate of the transport at `now_secs`.
    ///
    /// The beat is extrapolated from the last tick at the estimated tempo while playing, so
    /// frames between two ticks see a smooth position. A non-finite `now_secs`, or one before
    /// the anchor, cannot extrapolate and returns the anchored beat.
    pub fn estimate(&self, now_secs: f64) -> ClockEstimate {
        let bpm = self.bpm();
        let mut beat = self.beat;
        if self.playing && now_secs.is_finite() && now_secs > self.anchor_secs {
            let advanced = (now_secs - self.anchor_secs) * bpm / SECONDS_PER_MINUTE;
            let next = beat + advanced;
            if next.is_finite() {
                beat = next;
            }
        }
        ClockEstimate {
            bpm,
            beat,
            playing: self.playing,
            valid: self.ticks >= LOCK_TICKS,
        }
    }

    /// Forget everything: back to [`MidiClockFollower::new`].
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Current tempo in bpm (finite, `20..=300`).
    pub fn bpm(&self) -> f64 {
        (SECONDS_PER_MINUTE / (TICKS_PER_BEAT * self.period_secs)).clamp(MIN_BPM, MAX_BPM)
    }

    /// `true` once at least [`LOCK_TICKS`] ticks have been seen since `Start`.
    pub fn valid(&self) -> bool {
        self.ticks >= LOCK_TICKS
    }

    // ---- message handlers ---------------------------------------------------------------

    /// `Start`: beat 0, playing, and the tick history dropped — a new song, possibly at a new
    /// tempo, so the estimate re-locks from scratch.
    fn on_start(&mut self, at_secs: f64) {
        self.playing = true;
        self.beat = 0.0;
        self.anchor_secs = at_secs;
        self.period_secs = DEFAULT_PERIOD_SECS;
        self.ticks = 0;
        self.cut_time_base();
    }

    /// `Stop`: freeze the beat where it stands. The tempo estimate and the tick count are
    /// kept, but the tick history's time base is cut so a pause can never be read as a tempo.
    fn on_stop(&mut self, at_secs: f64) {
        self.advance_beat_to(at_secs);
        self.playing = false;
        self.cut_time_base();
    }

    /// `Continue`: resume from the frozen beat, keeping the tempo estimate.
    fn on_continue(&mut self, at_secs: f64) {
        self.playing = true;
        self.anchor_secs = at_secs;
        self.cut_time_base();
    }

    /// Drop the tick history's time base: no interval may span a transport event.
    fn cut_time_base(&mut self) {
        self.prev_clock = None;
        self.last_tick = None;
        self.last_short = None;
        self.dropped = 0;
        self.gap_run = 0;
        self.samples.clear();
    }

    /// One clock byte: a tick for the beat, and — unless it is a doubled byte — a timing
    /// sample for the tempo fit.
    fn on_clock(&mut self, at_secs: f64) {
        let Some(prev) = self.prev_clock else {
            self.prev_clock = Some(at_secs);
            self.accept_tick(at_secs);
            return;
        };
        let dt = at_secs - prev;
        if !(dt.is_finite() && dt > 0.0) {
            // A backwards or degenerate timestamp says nothing about the tick spacing; the
            // byte is dropped rather than allowed to poison the history.
            return;
        }
        self.prev_clock = Some(at_secs);

        let ratio = dt / self.period_secs;
        if ratio < HALF_TICK_RATIO {
            self.dropped += 1;
            self.last_short = Some(at_secs);
            if self.dropped < RELOCK_AFTER {
                // A doubled clock byte: not a tick at all.
                return;
            }
            // Three short intervals in a row are not three doubled bytes — the stream really
            // is faster than the estimate. Re-lock on the interval we just measured, and give
            // the beat the ticks the run represented.
            self.samples.clear();
            self.period_secs = clamp_period(dt);
            self.add_ticks(self.dropped);
            self.dropped = 0;
            self.last_short = None;
            self.accept_tick(at_secs);
            return;
        }

        if self.dropped > 0 {
            // The run of short intervals ended. Its newest clock was almost certainly the
            // real tick that followed a duplicated byte, so it is kept (the duplicate is not):
            // that way the sample spacing stays exactly one tick per sample.
            if let Some(short) = self.last_short.take() {
                if self.last_tick.map_or(true, |last| short > last) {
                    self.accept_tick(short);
                }
            }
            self.dropped = 0;
        }

        if ratio > GAP_RATIO {
            self.gap_run += 1;
            let missing = ratio.round();
            if self.gap_run >= GAP_RELOCK_AFTER
                || self.samples.len() < MIN_FIT_SAMPLES
                || missing > MAX_FILLED_TICKS
            {
                // Repeated long intervals (or no fit yet) mean the spacing itself is the new
                // tempo; a single huge one is a jump in the stream, not a spacing.
                self.samples.clear();
                self.period_secs = clamp_period(dt);
                self.gap_run = 0;
            } else {
                // A dropped tick (or two): fill the gap so the fit keeps a uniform tick grid.
                let step = dt / missing;
                let base = self.last_tick.unwrap_or(prev);
                for k in 1..missing as usize {
                    self.push_sample(base + step * k as f64);
                }
            }
        } else {
            self.gap_run = 0;
        }

        self.accept_tick(at_secs);
    }

    // ---- internals ----------------------------------------------------------------------

    /// Count one tick: beat (while playing), tick count, timing sample, re-fit.
    fn accept_tick(&mut self, at_secs: f64) {
        self.add_ticks(1);
        self.last_tick = Some(at_secs);
        self.push_sample(at_secs);
        self.refit();
    }

    /// Advance the beat (and the tick count) by `ticks` ticks.
    fn add_ticks(&mut self, ticks: u32) {
        if self.playing {
            self.beat += f64::from(ticks) / TICKS_PER_BEAT;
        }
        self.ticks = self.ticks.saturating_add(u64::from(ticks));
    }

    /// Move the beat forward to `at_secs` at the current tempo, then anchor there.
    fn advance_beat_to(&mut self, at_secs: f64) {
        if self.playing && at_secs > self.anchor_secs {
            let advanced = (at_secs - self.anchor_secs) * self.bpm() / SECONDS_PER_MINUTE;
            let next = self.beat + advanced;
            if next.is_finite() {
                self.beat = next;
            }
        }
        if at_secs >= self.anchor_secs {
            self.anchor_secs = at_secs;
        }
    }

    /// Append a tick time to the fit window, dropping the oldest when full.
    fn push_sample(&mut self, at_secs: f64) {
        if self.samples.len() == WINDOW_TICKS {
            self.samples.pop_front();
        }
        self.samples.push_back(at_secs);
    }

    /// Recompute the period and the phase anchor from the window.
    ///
    /// The fit is `time ≈ anchor + period * index`; its slope is the tick period and its value
    /// at the newest index is the time that tick happened — a jitter-free phase reference, so
    /// the beat is extrapolated from the fitted grid rather than from one noisy arrival.
    fn refit(&mut self) {
        let n = self.samples.len();
        if n < 2 {
            if let Some(&only) = self.samples.back() {
                self.anchor_secs = only;
            }
            return;
        }
        let (slope, mean_index, mean_time) = match least_squares(&self.samples) {
            Some(fit) => fit,
            None => return,
        };
        if !(slope.is_finite() && slope > 0.0) {
            return;
        }
        if n >= MIN_FIT_SAMPLES {
            self.period_secs = clamp_period(slope);
        }
        // Fitted time of the newest tick: `mean_time + slope * (n - 1 - mean_index)`.
        let f64_count = n as f64;
        let fitted = mean_time + slope * (f64_count - 1.0 - mean_index);
        if fitted.is_finite() {
            self.anchor_secs = fitted;
        }
    }
}

/// Least-squares fit of `time` against `index` over equally spaced indices `0..n`.
///
/// Returns `(slope, mean_index, mean_time)`, or `None` when the fit is degenerate (fewer than
/// two samples, or a non-finite sum).
fn least_squares(samples: &VecDeque<f64>) -> Option<(f64, f64, f64)> {
    let n = samples.len();
    if n < 2 {
        return None;
    }
    let n_f = n as f64;
    let mean_index = (n_f - 1.0) / 2.0;
    let mut sum_time = 0.0;
    for &t in samples {
        if !t.is_finite() {
            return None;
        }
        sum_time += t;
    }
    let mean_time = sum_time / n_f;
    let mut numerator = 0.0;
    let mut denominator = 0.0;
    for (index, &t) in samples.iter().enumerate() {
        let di = index as f64 - mean_index;
        numerator += di * (t - mean_time);
        denominator += di * di;
    }
    if !(denominator > 0.0 && numerator.is_finite()) {
        return None;
    }
    Some((numerator / denominator, mean_index, mean_time))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 120 bpm at 24 ppqn: 20.8333… ms per tick.
    const TICK_120: f64 = SECONDS_PER_MINUTE / (120.0 * TICKS_PER_BEAT);

    /// Ticks per second at 120 bpm (2 beats/s).
    const TICKS_PER_SECOND_120: f64 = 48.0;

    /// Deterministic uniform noise (small LCG, no RNG dependency).
    struct Rng(u32);

    impl Rng {
        fn new(seed: u32) -> Self {
            Self(seed)
        }

        /// Uniform in `[0, 1)`.
        fn unit(&mut self) -> f64 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            f64::from(self.0 >> 8) / f64::from(1u32 << 24)
        }

        /// Uniform in `[-amp, amp)`.
        fn sym(&mut self, amp: f64) -> f64 {
            (self.unit() * 2.0 - 1.0) * amp
        }
    }

    fn period_of(bpm: f64) -> f64 {
        SECONDS_PER_MINUTE / (bpm * TICKS_PER_BEAT)
    }

    // ---- tempo tracking ----------------------------------------------------------------

    #[test]
    fn clock_tracks_120_bpm_with_2ms_jitter() {
        let mut follower = MidiClockFollower::new();
        follower.on_message(&MidiMsg::Start, 0.0);
        let mut rng = Rng::new(0x1234_5678);
        let period = period_of(120.0);
        let mut worst_beat: f64 = 0.0;
        let mut t = 0.0;
        for k in 1..=200usize {
            // Uniform arrival jitter on a fixed grid: every tick lands within ±2 ms of its
            // ideal instant, so the phase error never accumulates.
            t = period * k as f64 + rng.sym(0.002);
            follower.on_message(&MidiMsg::Clock, t);
            if k > 140 {
                // Query half a tick past the ideal position of tick k.
                let estimate = follower.estimate((k as f64 + 0.5) * period);
                assert!(estimate.valid, "tick {k} must be locked");
                worst_beat =
                    worst_beat.max((estimate.beat - (k as f64 + 0.5) / TICKS_PER_BEAT).abs());
            }
        }
        let estimate = follower.estimate(t);
        let bpm_error = (estimate.bpm - 120.0).abs() / 120.0;
        assert!(
            bpm_error < 0.005,
            "±2 ms jitter: bpm {} is {:.3} % off 120",
            estimate.bpm,
            bpm_error * 100.0
        );
        assert!(
            worst_beat < 0.01,
            "±2 ms jitter: beat error {worst_beat} beats"
        );
        println!(
            "jitter ±2 ms: bpm {:.4} ({:.3} %), worst beat error {:.5} beats",
            estimate.bpm,
            bpm_error * 100.0,
            worst_beat
        );
    }

    #[test]
    fn clock_tracks_120_bpm_with_5ms_jitter() {
        let mut follower = MidiClockFollower::new();
        follower.on_message(&MidiMsg::Start, 0.0);
        let mut rng = Rng::new(0x0BAD_F00D);
        let period = period_of(120.0);
        let mut worst_beat: f64 = 0.0;
        let mut t = 0.0;
        for k in 1..=200usize {
            // ±5 ms of uniform arrival jitter: the worst the brief allows, and 20 % of the
            // 20.83 ms tick period.
            t = period * k as f64 + rng.sym(0.005);
            follower.on_message(&MidiMsg::Clock, t);
            if k > 140 {
                let estimate = follower.estimate((k as f64 + 0.5) * period);
                assert!(estimate.valid, "tick {k} must be locked");
                worst_beat =
                    worst_beat.max((estimate.beat - (k as f64 + 0.5) / TICKS_PER_BEAT).abs());
            }
        }
        let estimate = follower.estimate(t);
        let bpm_error = (estimate.bpm - 120.0).abs() / 120.0;
        assert!(
            bpm_error < 0.005,
            "±5 ms jitter: bpm {} is {:.3} % off 120",
            estimate.bpm,
            bpm_error * 100.0
        );
        assert!(
            worst_beat < 0.01,
            "±5 ms jitter: beat error {worst_beat} beats"
        );
        println!(
            "jitter ±5 ms: bpm {:.4} ({:.3} %), worst beat error {:.5} beats",
            estimate.bpm,
            bpm_error * 100.0,
            worst_beat
        );
    }

    #[test]
    fn clock_valid_only_after_24_ticks() {
        let mut follower = MidiClockFollower::new();
        let period = period_of(120.0);
        assert!(
            !follower.estimate(0.0).valid,
            "a fresh follower is not locked"
        );
        assert_eq!(follower.estimate(0.0).bpm, 120.0);
        assert_eq!(follower.estimate(0.0).beat, 0.0);
        assert!(!follower.estimate(0.0).playing);

        follower.on_message(&MidiMsg::Start, 0.0);
        assert!(!follower.estimate(0.0).valid, "Start alone is not locked");
        assert!(follower.estimate(0.0).playing);
        for k in 1..LOCK_TICKS {
            follower.on_message(&MidiMsg::Clock, k as f64 * period);
            assert!(!follower.estimate(k as f64 * period).valid, "tick {k}");
        }
        follower.on_message(&MidiMsg::Clock, LOCK_TICKS as f64 * period);
        assert!(follower.estimate(LOCK_TICKS as f64 * period).valid);
        assert_eq!(follower.estimate(LOCK_TICKS as f64 * period).bpm, 120.0);
    }

    #[test]
    fn clock_tempo_step_120_to_128_converges_monotonically() {
        let mut follower = MidiClockFollower::new();
        follower.on_message(&MidiMsg::Start, 0.0);
        let mut t = 0.0;
        for _ in 0..150 {
            t += period_of(120.0);
            follower.on_message(&MidiMsg::Clock, t);
        }
        assert!((follower.estimate(t).bpm - 120.0).abs() < 1e-9);

        let mut series = Vec::new();
        for _ in 0..96 {
            t += period_of(128.0);
            follower.on_message(&MidiMsg::Clock, t);
            series.push(follower.estimate(t).bpm);
        }
        // Monotonic: the estimate climbs towards the new tempo, never back.
        for pair in series.windows(2) {
            assert!(
                pair[1] >= pair[0] - 1e-9,
                "bpm went backwards: {} then {}",
                pair[0],
                pair[1]
            );
        }
        let locked_at = series
            .iter()
            .position(|&bpm| (bpm - 128.0).abs() / 128.0 <= 0.005)
            .map(|index| index + 1)
            .expect("the 120 -> 128 step must converge inside 96 ticks");
        assert!(locked_at <= 96, "converged only at tick {locked_at}");
        let final_bpm = *series.last().unwrap();
        assert!(
            (final_bpm - 128.0).abs() / 128.0 < 1e-6,
            "final bpm {final_bpm} should be 128"
        );
        println!("120 -> 128 bpm step: within 0.5 % after {locked_at} ticks, final {final_bpm}");
    }

    #[test]
    fn clock_dropped_tick_does_not_spike_the_tempo() {
        let mut follower = MidiClockFollower::new();
        follower.on_message(&MidiMsg::Start, 0.0);
        let period = period_of(120.0);
        let mut t = 0.0;
        let mut worst: f64 = 0.0;
        for k in 1..200usize {
            if k != 100 {
                // Tick 100 never arrives: the next interval is twice as long.
                t += period;
                follower.on_message(&MidiMsg::Clock, t);
            }
            if k > 30 {
                worst = worst.max((follower.estimate(t).bpm - 120.0).abs() / 120.0);
            }
        }
        assert!(
            worst < 0.01,
            "a dropped tick moved the tempo by {:.3} %",
            worst * 100.0
        );
        println!(
            "one dropped tick: worst tempo deviation {:.4} %",
            worst * 100.0
        );
    }

    #[test]
    fn clock_extra_tick_does_not_spike_the_tempo() {
        let mut follower = MidiClockFollower::new();
        follower.on_message(&MidiMsg::Start, 0.0);
        let period = period_of(120.0);
        let mut t = 0.0;
        let mut worst: f64 = 0.0;
        for k in 1..200usize {
            if k == 100 {
                // A doubled clock byte halfway through the interval.
                follower.on_message(&MidiMsg::Clock, t + period * 0.5);
            }
            t += period;
            follower.on_message(&MidiMsg::Clock, t);
            if k > 30 {
                worst = worst.max((follower.estimate(t).bpm - 120.0).abs() / 120.0);
            }
        }
        assert!(
            worst < 0.01,
            "a doubled tick moved the tempo by {:.3} %",
            worst * 100.0
        );
        println!(
            "one doubled tick: worst tempo deviation {:.4} %",
            worst * 100.0
        );
    }

    #[test]
    fn clock_tempo_is_clamped_to_20_300_bpm() {
        for &(bpm, expected) in &[(1000.0, 300.0), (480.0, 300.0), (300.0, 300.0), (5.0, 20.0)] {
            let mut follower = MidiClockFollower::new();
            follower.on_message(&MidiMsg::Start, 0.0);
            let mut t = 0.0;
            for _ in 0..140 {
                t += period_of(bpm);
                follower.on_message(&MidiMsg::Clock, t);
                let estimate = follower.estimate(t);
                assert!(
                    (MIN_BPM..=MAX_BPM).contains(&estimate.bpm),
                    "{bpm} bpm stream reported {}",
                    estimate.bpm
                );
            }
            let estimate = follower.estimate(t);
            assert!(
                (estimate.bpm - expected).abs() < 0.01,
                "{bpm} bpm stream should report {expected}, got {}",
                estimate.bpm
            );
        }
    }

    // ---- transport ---------------------------------------------------------------------

    #[test]
    fn clock_stop_freezes_beat_continue_resumes_start_resets() {
        let mut follower = MidiClockFollower::new();
        let period = period_of(120.0);
        follower.on_message(&MidiMsg::Start, 0.0);
        let mut t = 0.0;
        for _ in 0..48 {
            t += period;
            follower.on_message(&MidiMsg::Clock, t);
        }
        assert!((follower.estimate(t).beat - 2.0).abs() < 1e-9);

        follower.on_message(&MidiMsg::Stop, t);
        let frozen = follower.estimate(t);
        assert!(!frozen.playing);
        assert!(
            (frozen.beat - 2.0).abs() < 1e-9,
            "frozen at {}",
            frozen.beat
        );
        // Frozen means frozen: the beat does not move however far `now` advances.
        assert_eq!(follower.estimate(t + 5.0).beat, frozen.beat);
        assert_eq!(follower.estimate(t + 3600.0).beat, frozen.beat);
        // Clocks that keep arriving while stopped refine the tempo but not the beat.
        for k in 1..=9 {
            follower.on_message(&MidiMsg::Clock, t + k as f64 * period);
        }
        assert_eq!(follower.estimate(t + 9.0 * period).beat, frozen.beat);
        assert!(!follower.estimate(t + 9.0 * period).playing);

        follower.on_message(&MidiMsg::Continue, t + 9.0 * period);
        let resumed = follower.estimate(t + 9.0 * period);
        assert!(resumed.playing);
        assert_eq!(resumed.beat, frozen.beat, "Continue keeps the beat");
        // The next tick is one tick's worth further on.
        follower.on_message(&MidiMsg::Clock, t + 10.0 * period);
        assert!(
            (follower.estimate(t + 10.0 * period).beat - (frozen.beat + 1.0 / 24.0)).abs() < 1e-9,
            "beat {} after one tick",
            follower.estimate(t + 10.0 * period).beat
        );

        // Start rewinds to beat 0, restarts the lock, and forgets the tempo history.
        follower.on_message(&MidiMsg::Start, t + 11.0 * period);
        let restarted = follower.estimate(t + 11.0 * period);
        assert!(restarted.playing);
        assert_eq!(restarted.beat, 0.0);
        assert!(!restarted.valid, "Start clears the tick history");
        assert_eq!(restarted.bpm, 120.0);
    }

    #[test]
    fn clock_between_tick_extrapolation_is_smooth() {
        let mut follower = MidiClockFollower::new();
        let period = period_of(120.0);
        follower.on_message(&MidiMsg::Start, 0.0);
        let mut t = 0.0;
        for _ in 0..120 {
            t += period;
            follower.on_message(&MidiMsg::Clock, t);
        }
        // Across one inter-tick span the beat climbs linearly at 2 beats/s.
        let start = follower.estimate(t).beat;
        let mut previous = start;
        for step in 1..=8 {
            let beat = follower.estimate(t + period * f64::from(step) / 8.0).beat;
            assert!(beat > previous, "step {step}: beat did not advance");
            let expected = start + f64::from(step) / 8.0 / TICKS_PER_BEAT;
            assert!(
                (beat - expected).abs() < 1e-9,
                "step {step}: beat {beat} != {expected}"
            );
            previous = beat;
        }
        // ...and the next tick lands on the same line: no jump.
        let before = follower.estimate(t + period - 1e-9).beat;
        follower.on_message(&MidiMsg::Clock, t + period);
        let after = follower.estimate(t + period).beat;
        assert!(
            (after - before).abs() < 1e-3,
            "beat jumped from {before} to {after} at the tick"
        );
        assert!((after - (start + 1.0 / TICKS_PER_BEAT)).abs() < 1e-9);
    }

    #[test]
    fn clock_beat_counts_24_ticks_per_beat() {
        let mut follower = MidiClockFollower::new();
        follower.on_message(&MidiMsg::Start, 0.0);
        let period = period_of(120.0);
        for k in 1..=24 {
            follower.on_message(&MidiMsg::Clock, f64::from(k) * period);
            assert!(
                (follower.estimate(f64::from(k) * period).beat - f64::from(k) / 24.0).abs() < 1e-12,
                "tick {k}"
            );
        }
        // 24 ticks at 120 bpm are exactly half a second: one beat.
        assert!((follower.estimate(24.0 * period).beat - 1.0).abs() < 1e-12);
        assert!((TICK_120 - 0.020_833_333_333_333_336).abs() < 1e-15);
        assert!((TICKS_PER_SECOND_120 * TICK_120 - 1.0).abs() < 1e-12);
    }

    // ---- robustness --------------------------------------------------------------------

    #[test]
    fn clock_garbage_timestamps_stay_finite() {
        let mut follower = MidiClockFollower::new();
        let period = period_of(120.0);
        // Garbage before any Start.
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -5.0] {
            follower.on_message(&MidiMsg::Clock, bad);
            let estimate = follower.estimate(bad);
            assert!(estimate.bpm.is_finite() && estimate.beat.is_finite());
            assert_eq!(estimate.beat, 0.0);
        }

        follower.on_message(&MidiMsg::Start, 0.0);
        let mut t = 0.0;
        for _ in 0..60 {
            t += period;
            follower.on_message(&MidiMsg::Clock, t);
        }
        let good_bpm = follower.estimate(t).bpm;
        assert!((good_bpm - 120.0).abs() < 1e-9);

        // Non-finite timestamps are ignored outright.
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            follower.on_message(&MidiMsg::Clock, bad);
            let estimate = follower.estimate(t);
            assert!(estimate.bpm.is_finite() && estimate.beat.is_finite());
            assert!(
                (estimate.bpm - good_bpm).abs() < 1e-12,
                "bpm moved on {bad}"
            );
        }
        // Backwards in time, and a huge forward jump.
        follower.on_message(&MidiMsg::Clock, t - 10.0);
        follower.on_message(&MidiMsg::Clock, t + 1.0e6);
        let estimate = follower.estimate(t + 1.0e6);
        assert!(estimate.bpm.is_finite() && estimate.beat.is_finite());
        assert!((MIN_BPM..=MAX_BPM).contains(&estimate.bpm));
        // Non-finite query instants cannot produce NaN either.
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let estimate = follower.estimate(bad);
            assert!(estimate.bpm.is_finite() && estimate.beat.is_finite());
        }
        // The stream recovers: normal ticks re-lock on 120 bpm.
        let mut t2 = t + 1.0e6;
        for _ in 0..120 {
            t2 += period;
            follower.on_message(&MidiMsg::Clock, t2);
        }
        assert!(
            (follower.estimate(t2).bpm - 120.0).abs() < 0.5,
            "after the garbage the tempo should be back near 120, got {}",
            follower.estimate(t2).bpm
        );
        assert!(follower.estimate(t2).beat.is_finite());
    }

    #[test]
    fn clock_ignores_non_transport_messages() {
        let mut follower = MidiClockFollower::new();
        follower.on_message(&MidiMsg::Start, 0.0);
        let period = period_of(120.0);
        let mut t = 0.0;
        for _ in 0..48 {
            t += period;
            follower.on_message(&MidiMsg::Clock, t);
        }
        let before = follower.estimate(t);
        for msg in [
            MidiMsg::NoteOn {
                channel: 0,
                note: 60,
                velocity: 100,
            },
            MidiMsg::NoteOff {
                channel: 0,
                note: 60,
                velocity: 0,
            },
            MidiMsg::ControlChange {
                channel: 9,
                cc: 7,
                value: 64,
            },
            MidiMsg::Other(0xFE),
        ] {
            follower.on_message(&msg, t + 0.5);
        }
        assert_eq!(follower.estimate(t), before);
        assert_eq!(follower.estimate(t + 0.5), follower.estimate(t + 0.5));
        assert!(follower.estimate(t).beat > before.beat - 1e-12);
    }

    #[test]
    fn clock_reset_returns_to_a_fresh_follower() {
        let mut follower = MidiClockFollower::new();
        follower.on_message(&MidiMsg::Start, 0.0);
        let mut t = 0.0;
        for _ in 0..80 {
            t += period_of(174.0);
            follower.on_message(&MidiMsg::Clock, t);
        }
        assert!(follower.estimate(t).valid);
        assert!((follower.estimate(t).bpm - 174.0).abs() < 1e-6);
        follower.reset();
        assert_eq!(follower, MidiClockFollower::new());
        let estimate = follower.estimate(t);
        assert_eq!(estimate, ClockEstimate::default());
        assert!(!estimate.playing && !estimate.valid);
        assert_eq!(estimate.bpm, 120.0);
    }

    #[test]
    fn clock_is_deterministic_and_cloneable() {
        let mut a = MidiClockFollower::new();
        a.on_message(&MidiMsg::Start, 1.5);
        let mut b = a.clone();
        let mut rng = Rng::new(99);
        let mut t = 1.5;
        for _ in 0..150 {
            t += period_of(137.0) + rng.sym(0.003);
            a.on_message(&MidiMsg::Clock, t);
            b.on_message(&MidiMsg::Clock, t);
            assert_eq!(a.estimate(t), b.estimate(t));
        }
        assert_eq!(a, b);
        // Replaying the same stream from scratch gives the same answer.
        let mut c = MidiClockFollower::new();
        c.on_message(&MidiMsg::Start, 1.5);
        let mut rng = Rng::new(99);
        let mut t2 = 1.5;
        for _ in 0..150 {
            t2 += period_of(137.0) + rng.sym(0.003);
            c.on_message(&MidiMsg::Clock, t2);
        }
        assert_eq!(a.estimate(t), c.estimate(t2));
    }
}
