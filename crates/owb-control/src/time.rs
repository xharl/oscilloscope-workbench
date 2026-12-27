//! Transport time: tempo map, snapshot, internal clock.
//!
//! The sample clock owns *frames* (every frame is exactly `n` samples); the
//! timeline is **beats**, produced by a tempo map. `snapshot(frame_index, n, fs)`
//! is a pure function of the frame start time `frame_index * n / fs`, so a frame
//! boundary is sample-exact, with no drift and no wall clock.

/// Tempo assumed when a caller supplies a non-finite or non-positive BPM.
const DEFAULT_BPM: f64 = 120.0;

/// Seconds per minute — the bridge between BPM and beats/seconds.
const SECONDS_PER_MINUTE: f64 = 60.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransportSnapshot {
    pub playing: bool,
    /// Timeline position in beats.
    pub beat: f64,
    pub tempo_bpm: f64,
    /// false when the sync source is lost / not locked.
    pub valid: bool,
}

/// One constant-tempo span of the map.
///
/// `seconds` is the absolute time at which the span starts; the pair
/// (`beat`, `seconds`) is the anchor the linear conversion is measured from,
/// so piecewise maps never accumulate rounding beyond one multiply/add.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Segment {
    /// Beat at which this segment starts.
    beat: f64,
    /// Seconds at which this segment starts.
    seconds: f64,
    /// Tempo of the segment, always finite and > 0.
    bpm: f64,
}

impl Segment {
    #[inline]
    fn seconds_per_beat(&self) -> f64 {
        SECONDS_PER_MINUTE / self.bpm
    }

    #[inline]
    fn beats_per_second(&self) -> f64 {
        self.bpm / SECONDS_PER_MINUTE
    }
}

/// The segment used when a map somehow has none (never user-reachable: the
/// constructors always produce at least one). Keeps the accessors panic-free.
const FALLBACK_SEGMENT: Segment = Segment {
    beat: 0.0,
    seconds: 0.0,
    bpm: DEFAULT_BPM,
};

/// Coerce a caller-supplied tempo into a finite, positive BPM whose period and
/// rate are themselves representable.
///
/// `0`, negative values and `NaN` are obviously unusable, but so is a denormal
/// BPM such as `1e-320`: `60 / bpm` overflows to infinity, which would make every
/// `seconds_at` infinite and break inverting beat -> seconds -> beat. All of them
/// fall back to [`DEFAULT_BPM`], keeping [`Segment::bpm`] finite and positive.
fn sanitize_bpm(bpm: f64) -> f64 {
    let period_finite = (SECONDS_PER_MINUTE / bpm).is_finite();
    let rate_finite = (bpm / SECONDS_PER_MINUTE).is_finite();
    if bpm.is_finite() && bpm > 0.0 && period_finite && rate_finite {
        bpm
    } else {
        DEFAULT_BPM
    }
}

/// Piecewise-constant tempo map (segments of (beat, bpm)).
pub struct TempoMap {
    /// Non-empty, strictly increasing in `beat`, first segment at beat 0.
    segments: Vec<Segment>,
}

impl TempoMap {
    /// Constant-tempo map; an invalid or unrepresentable `bpm` falls back to
    /// [`DEFAULT_BPM`] (see [`sanitize_bpm`]).
    pub fn constant(bpm: f64) -> Self {
        Self::piecewise(&[(0.0, bpm)])
    }

    /// Build a piecewise map from `(beat, bpm)` change points.
    ///
    /// The earliest point defines the tempo at beat 0 (its own beat is taken as
    /// 0 — the map's origin is beat 0, so the timeline cannot start later than
    /// that). Later points are sorted by beat; points with a non-finite beat are
    /// dropped, points at or before the previous change are ignored, and invalid
    /// tempos fall back to [`DEFAULT_BPM`]. An empty list yields a constant
    /// [`DEFAULT_BPM`] map.
    fn piecewise(points: &[(f64, f64)]) -> Self {
        let mut points: Vec<(f64, f64)> = points
            .iter()
            .filter(|(beat, _)| beat.is_finite())
            .map(|&(beat, bpm)| (beat, sanitize_bpm(bpm)))
            .collect();
        // Stable sort: for duplicate beats the earlier entry wins (see below).
        points.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

        let mut segments: Vec<Segment> = Vec::with_capacity(points.len().max(1));
        for (beat, bpm) in points {
            match segments.last().copied() {
                None => segments.push(Segment {
                    beat: 0.0,
                    seconds: 0.0,
                    bpm,
                }),
                Some(prev) => {
                    if beat > prev.beat {
                        let seconds = prev.seconds + (beat - prev.beat) * prev.seconds_per_beat();
                        segments.push(Segment { beat, seconds, bpm });
                    }
                }
            }
        }
        if segments.is_empty() {
            segments.push(FALLBACK_SEGMENT);
        }
        Self { segments }
    }

    /// Segment in effect at `seconds` (the last one starting at or before it;
    /// the first segment extrapolates backwards for negative times).
    fn segment_at_seconds(&self, seconds: f64) -> Segment {
        let mut chosen = self.segments.first().copied().unwrap_or(FALLBACK_SEGMENT);
        for seg in &self.segments {
            if seg.seconds <= seconds {
                chosen = *seg;
            } else {
                break;
            }
        }
        chosen
    }

    /// Segment in effect at `beat` (same convention as [`Self::segment_at_seconds`]).
    fn segment_at_beat(&self, beat: f64) -> Segment {
        let mut chosen = self.segments.first().copied().unwrap_or(FALLBACK_SEGMENT);
        for seg in &self.segments {
            if seg.beat <= beat {
                chosen = *seg;
            } else {
                break;
            }
        }
        chosen
    }

    /// Beat position at `seconds` (0 seconds -> beat 0).
    ///
    /// Non-finite arguments cannot produce a meaningful position; they map to
    /// beat 0 rather than poisoning the timeline with NaN.
    pub fn beat_at(&self, seconds: f64) -> f64 {
        if !seconds.is_finite() {
            return 0.0;
        }
        let seg = self.segment_at_seconds(seconds);
        seg.beat + (seconds - seg.seconds) * seg.beats_per_second()
    }

    /// Seconds at beat `beat`.
    ///
    /// Non-finite arguments map to second 0, mirroring [`Self::beat_at`].
    pub fn seconds_at(&self, beat: f64) -> f64 {
        if !beat.is_finite() {
            return 0.0;
        }
        let seg = self.segment_at_beat(beat);
        seg.seconds + (beat - seg.beat) * seg.seconds_per_beat()
    }

    /// Tempo (BPM) in effect at `beat`.
    fn bpm_at_beat(&self, beat: f64) -> f64 {
        if !beat.is_finite() {
            return self
                .segments
                .first()
                .copied()
                .unwrap_or(FALLBACK_SEGMENT)
                .bpm;
        }
        self.segment_at_beat(beat).bpm
    }
}

pub trait TimeSource {
    /// Transport state at the start of frame `frame_index` (each frame is `n` samples at `fs`).
    fn snapshot(&self, frame_index: u64, n: u32, fs: f64) -> TransportSnapshot;
}

/// Seconds at the start of frame `frame_index`: `frame_index * n / fs`, computed
/// as a product before the division so `k * n == fs` lands exactly on 1.0 s
/// (frame 60 at 1600 samples / 96 kHz is exactly 1.0, not 0.999...).
///
/// Degenerate geometry (`n == 0`, non-finite or non-positive `fs`) cannot define
/// a frame period, so the frame sits at second 0.
fn frame_start_seconds(frame_index: u64, n: u32, fs: f64) -> f64 {
    if n == 0 || !fs.is_finite() || fs <= 0.0 {
        return 0.0;
    }
    frame_index as f64 * n as f64 / fs
}

/// Default source: beat = f(frame index, tempo map).
pub struct InternalClock {
    pub tempo: TempoMap,
    pub playing: bool,
}

impl InternalClock {
    pub fn new(bpm: f64) -> Self {
        Self {
            tempo: TempoMap::constant(bpm),
            playing: true,
        }
    }
}

impl TimeSource for InternalClock {
    fn snapshot(&self, frame_index: u64, n: u32, fs: f64) -> TransportSnapshot {
        let seconds = frame_start_seconds(frame_index, n, fs);
        let beat = self.tempo.beat_at(seconds);
        TransportSnapshot {
            playing: self.playing,
            beat,
            tempo_bpm: self.tempo.bpm_at_beat(beat),
            // The internal clock is the source: it is never "lost".
            valid: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS_96K: f64 = 96_000.0;
    const N_96K: u32 = 1600;

    #[test]
    fn time_constant_120_bpm_beats_and_seconds() {
        let map = TempoMap::constant(120.0);
        assert_eq!(map.beat_at(0.0), 0.0);
        assert_eq!(map.beat_at(1.0), 2.0);
        assert_eq!(map.seconds_at(0.0), 0.0);
        assert_eq!(map.seconds_at(1.0), 0.5);
        assert_eq!(map.seconds_at(4.0), 2.0);
        assert_eq!(map.beat_at(4.0), 8.0);
    }

    #[test]
    fn time_beat_seconds_round_trip_constant() {
        let map = TempoMap::constant(120.0);
        for &b in &[0.0, 0.25, 1.0, 3.5, 17.0, 64.0, 999.0, 12_345.678] {
            let s = map.seconds_at(b);
            let back = map.beat_at(s);
            assert!((back - b).abs() <= 1e-9, "beat {b} -> {s} s -> beat {back}");
            assert!((map.seconds_at(back) - s).abs() <= 1e-12);
        }
    }

    #[test]
    fn time_beat_seconds_round_trip_across_tempos() {
        for &bpm in &[30.0, 60.0, 90.0, 120.0, 174.0, 300.0] {
            let map = TempoMap::constant(bpm);
            for &b in &[0.0, 0.5, 1.0, 7.25, 256.0, 1_000.0] {
                let back = map.beat_at(map.seconds_at(b));
                assert!(
                    (back - b).abs() <= 1e-9,
                    "{bpm} BPM: beat {b} -> beat {back}"
                );
            }
        }
    }

    #[test]
    fn time_tempo_map_preserves_arbitrary_bpm() {
        // 90 BPM -> 1.5 beats per second, 2/3 s per beat.
        let map = TempoMap::constant(90.0);
        assert!((map.beat_at(1.0) - 1.5).abs() < 1e-15);
        assert!((map.seconds_at(1.0) - 2.0 / 3.0).abs() < 1e-15);
        assert_eq!(TempoMap::constant(60.0).beat_at(2.0), 2.0);
        assert_eq!(TempoMap::constant(240.0).beat_at(1.0), 4.0);
    }

    #[test]
    fn time_snapshot_at_frame_zero_is_beat_zero() {
        let clock = InternalClock::new(120.0);
        let snap = clock.snapshot(0, N_96K, FS_96K);
        assert_eq!(snap.beat, 0.0);
        assert_eq!(snap.tempo_bpm, 120.0);
        assert!(snap.playing);
        assert!(snap.valid);
    }

    #[test]
    fn time_snapshot_frame_60_at_96k_is_beat_two() {
        let clock = InternalClock::new(120.0);
        // 60 frames * 1600 samples / 96 kHz == exactly 1 s == 2 beats.
        let snap = clock.snapshot(60, N_96K, FS_96K);
        assert_eq!(snap.beat, 2.0);
        assert_eq!(snap.tempo_bpm, 120.0);
        assert!(snap.playing);
        assert!(snap.valid);
    }

    #[test]
    fn time_snapshot_is_sample_exact_per_frame() {
        let clock = InternalClock::new(120.0);
        for k in [0u64, 1, 2, 59, 60, 61, 1000, 10_000] {
            let expected_seconds = k as f64 * N_96K as f64 / FS_96K;
            let expected_beat = expected_seconds * 2.0;
            let snap = clock.snapshot(k, N_96K, FS_96K);
            assert!(
                (snap.beat - expected_beat).abs() < 1e-12,
                "frame {k}: {} != {expected_beat}",
                snap.beat
            );
        }
        // Frame 120 is exactly 2 s -> beat 4.0, bit-exact.
        assert_eq!(clock.snapshot(120, N_96K, FS_96K).beat, 4.0);

        // 44.1 kHz / 735 samples per frame is still exactly 1/60 s per frame.
        let n = 735u32;
        let fs = 44_100.0;
        for k in [1u64, 7, 60, 600] {
            let expected = (k as f64 * n as f64 / fs) * 2.0;
            let snap = clock.snapshot(k, n, fs);
            assert!(
                (snap.beat - expected).abs() < 1e-12,
                "44.1k frame {k}: {} != {expected}",
                snap.beat
            );
        }
    }

    #[test]
    fn time_snapshot_beat_is_monotonic_and_not_drifting() {
        let clock = InternalClock::new(120.0);
        let per_frame = (N_96K as f64 / FS_96K) * 2.0; // beats per frame at 120 BPM
        let mut prev = clock.snapshot(0, N_96K, FS_96K).beat;
        for k in 1..=600u64 {
            let beat = clock.snapshot(k, N_96K, FS_96K).beat;
            assert!(beat > prev, "frame {k} did not advance");
            // Exact division keeps every frame within float epsilon of k*period.
            assert!((beat - k as f64 * per_frame).abs() < 1e-12);
            prev = beat;
        }
    }

    #[test]
    fn time_snapshot_guards_degenerate_frame_geometry() {
        let clock = InternalClock::new(120.0);
        for &(n, fs) in &[
            (0u32, FS_96K),
            (N_96K, 0.0),
            (N_96K, -44_100.0),
            (N_96K, f64::NAN),
            (N_96K, f64::INFINITY),
        ] {
            let snap = clock.snapshot(90, n, fs);
            assert!(snap.beat.is_finite(), "n={n} fs={fs} gave {}", snap.beat);
            assert_eq!(snap.beat, 0.0);
            assert_eq!(snap.tempo_bpm, 120.0);
            assert!(snap.valid);
        }
    }

    #[test]
    fn time_tempo_map_guards_bad_bpm() {
        for &bpm in &[
            0.0,
            -1.0,
            -120.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let map = TempoMap::constant(bpm);
            let beat = map.beat_at(1.0);
            let seconds = map.seconds_at(1.0);
            assert!(beat.is_finite() && beat > 0.0, "bpm {bpm} -> beat {beat}");
            assert!(
                seconds.is_finite() && seconds > 0.0,
                "bpm {bpm} -> seconds {seconds}"
            );
            // Fallback is 120 BPM: 1 s -> 2 beats, 1 beat -> 0.5 s.
            assert_eq!(beat, 2.0);
            assert_eq!(seconds, 0.5);
            let clock = InternalClock::new(bpm);
            assert_eq!(clock.snapshot(0, N_96K, FS_96K).beat, 0.0);
            assert_eq!(clock.snapshot(60, N_96K, FS_96K).beat, 2.0);
        }
    }

    #[test]
    fn time_non_finite_queries_stay_finite() {
        let map = TempoMap::constant(120.0);
        for &bad in &[f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(map.beat_at(bad), 0.0);
            assert_eq!(map.seconds_at(bad), 0.0);
        }
        // Negative time extrapolates the first segment; still finite.
        assert_eq!(map.beat_at(-1.0), -2.0);
        assert_eq!(map.seconds_at(-1.0), -0.5);
    }

    #[test]
    fn time_piecewise_tempo_map_anchors_each_segment() {
        // 120 BPM up to beat 4 (= 2 s), then 60 BPM.
        let map = TempoMap::piecewise(&[(0.0, 120.0), (4.0, 60.0)]);
        assert_eq!(map.seconds_at(0.0), 0.0);
        assert_eq!(map.beat_at(0.0), 0.0);
        assert_eq!(map.beat_at(1.0), 2.0);
        assert_eq!(map.seconds_at(2.0), 1.0);
        // The change point agrees from both directions.
        assert_eq!(map.seconds_at(4.0), 2.0);
        assert_eq!(map.beat_at(2.0), 4.0);
        // After the change: 1 beat per second.
        assert_eq!(map.seconds_at(6.0), 4.0);
        assert_eq!(map.beat_at(4.0), 6.0);
        assert_eq!(map.beat_at(3.0), 5.0);
        // Round trip across the boundary.
        for &b in &[0.0, 1.5, 4.0, 5.25, 100.0] {
            let back = map.beat_at(map.seconds_at(b));
            assert!((back - b).abs() <= 1e-9, "beat {b} -> beat {back}");
        }
    }

    #[test]
    fn time_piecewise_tempo_map_normalises_changes() {
        // Empty -> constant fallback tempo.
        let empty = TempoMap::piecewise(&[]);
        assert_eq!(empty.beat_at(1.0), 2.0);

        // Out-of-order points are sorted; the earliest tempo owns beat 0.
        let map = TempoMap::piecewise(&[(3.0, 90.0), (1.0, 60.0)]);
        assert_eq!(map.beat_at(1.0), 1.0); // 60 BPM, 1 beat/s
        assert_eq!(map.seconds_at(3.0), 3.0);
        assert_eq!(map.beat_at(4.0), 4.5); // 3 beats + 1 s at 90 BPM (1.5 b/s)
        assert_eq!(map.seconds_at(4.5), 4.0);

        // Duplicate beats keep the first tempo; invalid tempo falls back.
        let dup = TempoMap::piecewise(&[(0.0, 120.0), (0.0, 60.0)]);
        assert_eq!(dup.beat_at(1.0), 2.0);
        let bad = TempoMap::piecewise(&[(0.0, 0.0), (2.0, f64::NAN)]);
        assert_eq!(bad.beat_at(1.0), 2.0);
        assert!(bad.seconds_at(10.0).is_finite());
    }

    #[test]
    fn time_piecewise_clock_reports_segment_tempo() {
        let clock = InternalClock {
            tempo: TempoMap::piecewise(&[(0.0, 120.0), (4.0, 60.0)]),
            playing: true,
        };
        // 1 s is still inside the 120 BPM segment.
        let a = clock.snapshot(60, N_96K, FS_96K);
        assert_eq!(a.beat, 2.0);
        assert_eq!(a.tempo_bpm, 120.0);
        // 3 s: beat 4 + 1 s at 60 BPM = beat 5, tempo reported is 60.
        let b = clock.snapshot(180, N_96K, FS_96K);
        assert_eq!(b.beat, 5.0);
        assert_eq!(b.tempo_bpm, 60.0);
        assert!(b.valid);
    }

    #[test]
    fn time_clock_reports_playing_flag() {
        let mut clock = InternalClock::new(120.0);
        assert!(clock.playing);
        assert!(clock.snapshot(0, N_96K, FS_96K).playing);
        clock.playing = false;
        let snap = clock.snapshot(0, N_96K, FS_96K);
        assert!(!snap.playing);
        // The internal clock never reports an unlocked source.
        assert!(snap.valid);
        assert_eq!(snap.beat, 0.0);
    }

    #[test]
    fn time_snapshot_is_pure_and_repeatable() {
        let clock = InternalClock::new(137.0);
        for &k in &[0u64, 3, 42, 4242] {
            let a = clock.snapshot(k, N_96K, FS_96K);
            let b = clock.snapshot(k, N_96K, FS_96K);
            assert_eq!(a, b);
            assert!(a.beat.is_finite());
            assert!(a.tempo_bpm.is_finite());
        }
    }

    #[test]
    fn issue_24_tempo_map_rejects_bpm_with_unrepresentable_period() {
        // 60 / bpm overflows to infinity for a BPM below ~3.3e-307, which turns
        // every beat into an infinite number of seconds and breaks inverting
        // beat -> seconds -> beat. Such a tempo is as invalid as 0 or NaN.
        for &bpm in &[1e-320, f64::MIN_POSITIVE, 5e-324] {
            let map = TempoMap::constant(bpm);
            let seconds = map.seconds_at(1.0);
            assert!(
                seconds.is_finite(),
                "bpm {bpm}: seconds_at(1.0) = {seconds}"
            );
            assert_eq!(seconds, 0.5, "bpm {bpm} must fall back to {DEFAULT_BPM}");
            let back = map.beat_at(seconds);
            assert!(
                (back - 1.0).abs() <= 1e-9,
                "bpm {bpm}: beat 1 -> {seconds} s -> beat {back}"
            );
            assert_eq!(map.beat_at(1.0), 2.0);
            // The piecewise constructor shares the guard.
            let piecewise = TempoMap::piecewise(&[(0.0, bpm), (4.0, 120.0)]);
            assert!(
                piecewise.seconds_at(1.0).is_finite(),
                "piecewise bpm {bpm}: seconds_at(1.0)"
            );
        }
        // Tempos that are merely small, but representable, are still honoured.
        let slow = TempoMap::constant(1e-300);
        let slow_seconds = slow.seconds_at(1.0);
        assert!(slow_seconds.is_finite());
        assert!(
            (slow.beat_at(slow_seconds) - 1.0).abs() <= 1e-9,
            "1e-300 BPM: 1 beat -> {slow_seconds} s -> {} beats",
            slow.beat_at(slow_seconds)
        );
    }
}
