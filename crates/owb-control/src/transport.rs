//! Shared-tempo transport clock.
//!
//! A beat/phase/tempo transport with the shape of an Ableton Link session: a local
//! deterministic clock plus (behind the optional `link` feature) a Link peer. See
//! `tasks/link-transport.md`.
//!
//! The deterministic [`LocalTransport`] is the authoritative clock: it moves only when a
//! caller hands it a time delta ([`LocalTransport::advance`]), so it needs no wall clock,
//! no threads and no allocation, and every step is reproducible. [`SharedClock`] is the
//! seam: a peer — loopback in tests, or a real Link session once a backend builds — is
//! just another implementor, and a transport can follow one by copying its beat.
//!
//! CONTRACT (frozen signatures — replace the `todo!()` bodies and add tests in this file).

/// Tempo assumed when a caller supplies a non-finite, non-positive or unrepresentable
/// BPM (same fallback as `crate::time`).
const DEFAULT_BPM: f64 = 120.0;

/// Seconds per minute — the bridge between BPM and beats/seconds.
const SECONDS_PER_MINUTE: f64 = 60.0;

/// How close to a grid line (in quanta) a beat must be to count as *on* it.
///
/// Quantising divides first and rounds second, so a beat that is mathematically on the
/// bar can land a few ULPs either side of it; this tolerance keeps
/// [`LocalTransport::quantised_start`] from jumping a whole quantum in that case.
const BOUNDARY_EPS: f64 = 1e-9;

/// Coerce a caller-supplied tempo into a finite, positive BPM whose period and rate are
/// themselves representable.
///
/// This mirrors the (private) `crate::time::sanitize_bpm` rather than widening the frozen
/// `time` contract: `0`, negatives and `NaN` are obviously unusable, but so is a denormal
/// BPM such as `1e-320`, whose period `60 / bpm` overflows to infinity. All of them fall
/// back to [`DEFAULT_BPM`], so a transport never reports a position it cannot advance.
fn sanitize_bpm(bpm: f64) -> f64 {
    let period_finite = (SECONDS_PER_MINUTE / bpm).is_finite();
    let rate_finite = (bpm / SECONDS_PER_MINUTE).is_finite();
    if bpm.is_finite() && bpm > 0.0 && period_finite && rate_finite {
        bpm
    } else {
        DEFAULT_BPM
    }
}

/// Beats per second for a sanitized tempo.
#[inline]
fn beats_per_second(bpm: f64) -> f64 {
    bpm / SECONDS_PER_MINUTE
}

/// A shared clock any transport can follow or drive.
pub trait SharedClock {
    /// Current tempo in beats per minute (always finite and > 0).
    fn tempo(&self) -> f64;
    /// Current beat position (monotonic while playing — except for a networked peer,
    /// which wraps at its quantum, like the Link beat inside a bar).
    fn beat(&self) -> f64;
    /// Change the tempo; the beat position stays continuous.
    fn set_tempo(&mut self, bpm: f64);
    /// Advance the clock by `dt_s` seconds (no effect while stopped).
    fn advance(&mut self, dt_s: f64);
}

/// A deterministic local transport (internal clock; loopback tests; fallback when no
/// Link peer exists).
///
/// A fresh transport is *playing* at beat 0, matching [`crate::time::InternalClock::new`];
/// call [`LocalTransport::stop`] for a transport that waits for
/// [`LocalTransport::quantised_start`].
#[derive(Debug, Clone, PartialEq)]
pub struct LocalTransport {
    pub(crate) bpm: f64,
    pub(crate) beat: f64,
    pub(crate) playing: bool,
}

impl LocalTransport {
    /// Tempo in bpm (clamped to a sane finite range, default 120 on garbage).
    pub fn new(bpm: f64) -> Self {
        Self {
            bpm: sanitize_bpm(bpm),
            beat: 0.0,
            playing: true,
        }
    }

    pub fn tempo(&self) -> f64 {
        self.bpm
    }

    /// Beat position in [0, ∞).
    pub fn beat(&self) -> f64 {
        self.beat
    }

    /// Phase inside the current beat, in [0, 1).
    pub fn phase(&self) -> f64 {
        if !self.beat.is_finite() {
            return 0.0;
        }
        // `fract` is negative for negative input; the transport only moves forward, so
        // this is belt-and-braces rather than a reachable branch.
        let frac = self.beat.fract();
        if (0.0..1.0).contains(&frac) {
            frac
        } else if frac < 0.0 {
            frac + 1.0
        } else {
            0.0
        }
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn start(&mut self) {
        self.playing = true;
    }

    pub fn stop(&mut self) {
        self.playing = false;
    }

    /// Tempo change preserving the beat (piecewise-linear beats).
    pub fn set_tempo(&mut self, bpm: f64) {
        // The beat is the anchor: replacing the rate leaves the position untouched, so
        // the beat timeline stays continuous across the change.
        self.bpm = sanitize_bpm(bpm);
    }

    /// Advance by `dt_s` seconds while playing.
    pub fn advance(&mut self, dt_s: f64) {
        if !self.playing || !dt_s.is_finite() || dt_s <= 0.0 {
            return;
        }
        let next = self.beat + dt_s * beats_per_second(self.bpm);
        // An increment too large to represent is dropped rather than allowed to turn the
        // position into infinity (which would make `phase` and `beat_to_sample` useless).
        if next.is_finite() {
            self.beat = next;
        }
    }

    /// Start quantised: snap the beat up to the next multiple of `quantum` (a quantum of
    /// 4 = one bar in 4/4), start playing, and return the snapped beat. If already on a
    /// boundary, stay there.
    ///
    /// A non-finite or non-positive `quantum` cannot define a grid: the beat is left
    /// alone and the transport still starts. The snap is monotonic bar
    /// [`BOUNDARY_EPS`]: a beat within that tolerance of a grid line is *on* it and is
    /// normalised onto it.
    pub fn quantised_start(&mut self, quantum: f64) -> f64 {
        if quantum.is_finite() && quantum > 0.0 && self.beat.is_finite() {
            let ratio = self.beat / quantum;
            let below = ratio.floor();
            // On the line (within rounding error) -> stay; otherwise the next one up.
            let index = if ratio - below <= BOUNDARY_EPS {
                below
            } else {
                below + 1.0
            };
            let snapped = index * quantum;
            if snapped.is_finite() {
                self.beat = snapped;
            }
        }
        self.playing = true;
        self.beat
    }

    /// Sample index of `beat` at `fs` Hz assuming the current tempo holds from beat 0
    /// (used to map the transport to frame boundaries).
    ///
    /// The mapping is [`crate::time::TempoMap::seconds_at`] composed with `fs`, rounded to
    /// the nearest sample so a beat that falls between two samples lands on the closer
    /// one. Out-of-range arguments saturate: a beat at or below zero, or an unusable `fs`,
    /// maps to sample 0, and an index past `u64::MAX` clamps to `u64::MAX`.
    pub fn beat_to_sample(&self, beat: f64, fs: f64) -> u64 {
        if !beat.is_finite() || beat <= 0.0 || !fs.is_finite() || fs <= 0.0 {
            return 0;
        }
        let seconds_per_beat = SECONDS_PER_MINUTE / self.bpm;
        let samples = beat * seconds_per_beat * fs;
        if !samples.is_finite() {
            // Both factors are finite and positive, so a non-finite product is an
            // overflow, not a sign error.
            return u64::MAX;
        }
        if samples >= u64::MAX as f64 {
            return u64::MAX;
        }
        if samples <= 0.0 {
            return 0;
        }
        samples.round() as u64
    }
}

impl SharedClock for LocalTransport {
    fn tempo(&self) -> f64 {
        LocalTransport::tempo(self)
    }
    fn beat(&self) -> f64 {
        LocalTransport::beat(self)
    }
    fn set_tempo(&mut self, bpm: f64) {
        LocalTransport::set_tempo(self, bpm)
    }
    fn advance(&mut self, dt_s: f64) {
        LocalTransport::advance(self, dt_s)
    }
}

/// A peer in an Ableton Link session (the `link` cargo feature, issue #40).
///
/// Backed by [`ablink`] — an unofficial, independent, pure-Rust implementation of the
/// Ableton Link protocol (MIT licence, two small dependencies: `if-addrs`, `socket2`) —
/// so it builds on every target the workspace supports without the GPL C++ SDK and
/// keeps the workspace's MIT OR Apache-2.0 licence.
///
/// A Link clock runs on real host time with its own network threads: once
/// [`LinkPeer::open`] returns, the peer announces itself on the UDP multicast group
/// (224.76.78.75:20808), adopts the session of any peer it meets (tempo, beat grid,
/// transport state) and follows it. Nothing has to be called to make time pass, so
/// [`LinkPeer::advance`] is a no-op. Tempo and beat are the *session's* (whatever a peer
/// last set), not ours.
///
/// Beat and phase are phase-encoded, as in Link: [`LinkPeer::beat`] is the beat
/// position inside the current quantum ([`LinkPeer::quantum`], 4 beats by default — a
/// 4/4 bar), in `[0, quantum)`, and it wraps at the quantum (it is not monotonic like
/// [`LocalTransport::beat`]). Two peers using the same quantum see the same phase at
/// the same instant.
#[cfg(feature = "link")]
pub struct LinkPeer {
    link: ablink::Link,
    quantum: f64,
}

#[cfg(feature = "link")]
impl LinkPeer {
    /// The default quantum, in beats: 4 (one bar of 4/4).
    pub const DEFAULT_QUANTUM: f64 = 4.0;

    /// Join the local network's Link session — or start one — at `bpm`.
    ///
    /// `Err` only when no IPv4 interface could open the multicast gateway (a machine
    /// with no usable network); the local transport is then the fallback.
    pub fn open(bpm: f64) -> Result<Self, String> {
        Self::open_with_quantum(bpm, Self::DEFAULT_QUANTUM)
    }

    /// [`LinkPeer::open`] with an explicit quantum in beats (e.g. 16 for a 4-bar loop).
    pub fn open_with_quantum(bpm: f64, quantum: f64) -> Result<Self, String> {
        let link = ablink::Link::new(sanitize_bpm(bpm));
        link.enable();
        // The interface scan runs on ablink's housekeeping thread: a gateway appears
        // within a tick or two, not synchronously.
        let mut opened = false;
        for _ in 0..40 {
            if !link.debug_snapshot().gateways.is_empty() {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        if !opened {
            link.disable();
            return Err(
                "link: no IPv4 interface could open the UDP multicast gateway \
                 (224.76.78.75:20808); the local transport is the fallback"
                    .to_string(),
            );
        }
        let quantum = if quantum.is_finite() && quantum > 0.0 {
            quantum
        } else {
            Self::DEFAULT_QUANTUM
        };
        Ok(Self { link, quantum })
    }

    /// The quantum, in beats, that [`LinkPeer::beat`] and [`LinkPeer::phase`] are
    /// measured in.
    pub fn quantum(&self) -> f64 {
        self.quantum
    }

    fn quantum_beats(&self) -> ablink::Beats {
        ablink::Beats::from_f64(self.quantum)
    }

    /// Session tempo in bpm (what the session last set — ours or a peer's).
    pub fn tempo(&self) -> f64 {
        self.link.tempo()
    }

    /// Session beat at this instant, inside the current quantum: `[0, quantum)`.
    pub fn beat(&self) -> f64 {
        let now = self.link.now();
        self.link
            .capture_session_state()
            .beat_at_time(now, self.quantum_beats())
            .to_f64()
    }

    /// The phase inside the quantum at this instant, in `[0, quantum)` beats (the same
    /// value as [`LinkPeer::beat`]; named for the [`SharedClock`] surface).
    pub fn phase(&self) -> f64 {
        self.beat()
    }

    /// Whether the shared transport is playing (a peer's start/stop is the session's).
    pub fn is_playing(&self) -> bool {
        self.link.is_playing()
    }

    /// Start (`true`) or stop (`false`) the shared transport, effective now.
    pub fn set_playing(&mut self, playing: bool) {
        self.link.set_is_playing(playing);
    }

    /// Number of other peers in the session (excluding us).
    pub fn num_peers(&self) -> usize {
        self.link.num_peers()
    }

    /// Ask the session for a new tempo (bpm): garbage falls back to [`DEFAULT_BPM`],
    /// the change is anchored at the current beat so the beat timeline stays continuous.
    pub fn set_tempo(&mut self, bpm: f64) {
        self.link.set_tempo(sanitize_bpm(bpm));
    }

    /// No-op: a Link clock runs on the host clock and moves on its own ([`LinkPeer::beat`]
    /// reads the session at `now`). Kept so [`LinkPeer`] fits [`SharedClock`].
    pub fn advance(&mut self, _dt_s: f64) {}
}

#[cfg(feature = "link")]
impl SharedClock for LinkPeer {
    fn tempo(&self) -> f64 {
        LinkPeer::tempo(self)
    }
    fn beat(&self) -> f64 {
        LinkPeer::beat(self)
    }
    fn set_tempo(&mut self, bpm: f64) {
        LinkPeer::set_tempo(self, bpm)
    }
    fn advance(&mut self, dt_s: f64) {
        LinkPeer::advance(self, dt_s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::{TempoMap, TransportSnapshot};

    /// Drive any [`SharedClock`] and read its beat back — the loopback path a peer uses.
    fn tick(clock: &mut dyn SharedClock, dt_s: f64) -> f64 {
        clock.advance(dt_s);
        clock.beat()
    }

    #[test]
    fn transport_new_plays_at_beat_zero() {
        let t = LocalTransport::new(120.0);
        assert_eq!(t.tempo(), 120.0);
        assert_eq!(t.beat(), 0.0);
        assert_eq!(t.phase(), 0.0);
        assert!(t.is_playing());
    }

    #[test]
    fn transport_advance_half_second_at_120_is_one_beat() {
        // 120 BPM = 2 beats per second.
        let mut t = LocalTransport::new(120.0);
        t.advance(0.5);
        assert_eq!(t.beat(), 1.0);
        t.advance(0.5);
        assert_eq!(t.beat(), 2.0);
        t.advance(0.25);
        assert_eq!(t.beat(), 2.5);
    }

    #[test]
    fn transport_phase_stays_inside_unit_interval() {
        let mut t = LocalTransport::new(120.0);
        // 0.125 s at 120 BPM is exactly a quarter beat.
        for step in 0..40 {
            t.advance(0.125);
            let phase = t.phase();
            assert!(
                (0.0..1.0).contains(&phase),
                "step {step}: phase {phase} at beat {}",
                t.beat()
            );
            assert!(
                (phase - t.beat().fract()).abs() < 1e-12,
                "step {step}: phase {phase} != fract of beat {}",
                t.beat()
            );
        }
        // Quarter-beat steps land on the half-beat and on the bar exactly.
        let mut t = LocalTransport::new(120.0);
        t.advance(0.25); // 0.5 beats
        assert_eq!(t.phase(), 0.5);
        t.advance(0.25); // 1.0 beats -> wrapped to 0
        assert_eq!(t.phase(), 0.0);
    }

    #[test]
    fn transport_advance_while_stopped_does_nothing() {
        let mut t = LocalTransport::new(120.0);
        t.stop();
        assert!(!t.is_playing());
        t.advance(10.0);
        assert_eq!(t.beat(), 0.0);
        assert_eq!(t.phase(), 0.0);
    }

    #[test]
    fn transport_stop_freezes_beat_and_start_resumes() {
        let mut t = LocalTransport::new(120.0);
        t.advance(0.5); // beat 1.0
        t.advance(0.25); // beat 1.5
        assert_eq!(t.beat(), 1.5);
        t.stop();
        let frozen = t.beat();
        t.advance(5.0);
        assert_eq!(t.beat(), frozen);
        assert_eq!(t.phase(), 0.5);
        // Restart continues from the frozen position, not from zero.
        t.start();
        assert!(t.is_playing());
        t.advance(0.25);
        assert_eq!(t.beat(), 2.0);
        // start/stop are idempotent.
        t.start();
        t.start();
        assert!(t.is_playing());
        t.stop();
        t.stop();
        assert!(!t.is_playing());
    }

    #[test]
    fn transport_set_tempo_keeps_beat_continuous() {
        let mut t = LocalTransport::new(120.0);
        t.advance(0.5); // beat 1.0 at 120 BPM
        let before = t.beat();
        t.set_tempo(60.0);
        assert_eq!(t.tempo(), 60.0);
        assert_eq!(t.beat(), before);
        // 60 BPM = 1 beat per second.
        t.advance(1.0);
        assert_eq!(t.beat(), 2.0);
        // A change while stopped is also position-preserving.
        t.stop();
        t.set_tempo(240.0);
        assert_eq!(t.beat(), 2.0);
        assert_eq!(t.tempo(), 240.0);
    }

    #[test]
    fn transport_tempo_change_is_piecewise_linear_like_tempo_map() {
        let mut t = LocalTransport::new(120.0);
        t.advance(2.0); // 2 s at 120 BPM = beat 4 (the change point)
        assert_eq!(t.beat(), 4.0);
        t.set_tempo(60.0);
        t.advance(1.0); // 1 s at 60 BPM = 1 beat
        assert_eq!(t.beat(), 5.0);

        // The same tempo history expressed as a `TempoMap`: the public API only exposes
        // constant maps, so the two spans are composed the way the piecewise map anchors
        // them — segment 1 owns [beat 0, beat 4] / [0 s, 2 s], segment 2 starts there.
        let first = TempoMap::constant(120.0);
        let second = TempoMap::constant(60.0);
        let anchor_beat = 4.0;
        let anchor_seconds = 2.0;
        assert_eq!(first.beat_at(anchor_seconds), anchor_beat);
        assert_eq!(first.seconds_at(anchor_beat), anchor_seconds);

        let piecewise_beat_at = |seconds: f64| {
            if seconds <= anchor_seconds {
                first.beat_at(seconds)
            } else {
                anchor_beat + second.beat_at(seconds - anchor_seconds)
            }
        };
        let piecewise_seconds_at = |beat: f64| {
            if beat <= anchor_beat {
                first.seconds_at(beat)
            } else {
                anchor_seconds + second.seconds_at(beat - anchor_beat)
            }
        };

        // Total elapsed was 2 s + 1 s = 3 s; the transport and the map agree both ways.
        assert_eq!(piecewise_beat_at(3.0), t.beat());
        assert_eq!(piecewise_seconds_at(t.beat()), 3.0);
        // And across the whole span, not just at the end.
        for &beat in &[0.0, 1.0, 2.5, 4.0, 4.5, 5.0] {
            let seconds = piecewise_seconds_at(beat);
            assert!(
                (piecewise_beat_at(seconds) - beat).abs() <= 1e-9,
                "beat {beat} -> {seconds} s -> beat {}",
                piecewise_beat_at(seconds)
            );
        }
        // Tempo is flat either side of the change: beats scale linearly within a segment.
        assert_eq!(piecewise_beat_at(1.0), 2.0);
        assert_eq!(piecewise_beat_at(2.0), 4.0);
        assert_eq!(piecewise_beat_at(2.5), 4.5);
    }

    #[test]
    fn transport_agrees_with_tempo_map_seconds_and_beats() {
        for &bpm in &[30.0, 60.0, 90.0, 120.0, 174.0, 300.0] {
            let map = TempoMap::constant(bpm);
            let mut t = LocalTransport::new(bpm);
            let mut elapsed = 0.0;
            for step in 0..8 {
                t.advance(0.5);
                elapsed += 0.5;
                let expected = map.beat_at(elapsed);
                assert!(
                    (t.beat() - expected).abs() <= 1e-12,
                    "{bpm} BPM step {step}: beat {} != map beat {expected}",
                    t.beat()
                );
                let back = map.seconds_at(t.beat());
                assert!(
                    (back - elapsed).abs() <= 1e-9,
                    "{bpm} BPM step {step}: {} s != {elapsed} s",
                    back
                );
            }
        }
    }

    #[test]
    fn transport_quantised_start_snaps_up_to_next_quantum() {
        let mut t = LocalTransport::new(120.0);
        t.advance(0.75); // beat 1.5, mid-bar
        assert_eq!(t.beat(), 1.5);
        let snapped = t.quantised_start(4.0);
        assert_eq!(snapped, 4.0);
        assert_eq!(t.beat(), 4.0);
        assert!(t.is_playing());
        // A one-beat quantum snaps to the next whole beat.
        let mut t = LocalTransport::new(120.0);
        t.advance(0.75);
        assert_eq!(t.quantised_start(1.0), 2.0);
        // A sub-beat quantum snaps up by less than a beat.
        let mut t = LocalTransport::new(120.0);
        t.advance(0.25); // beat 0.5
        assert_eq!(t.quantised_start(0.25), 0.5); // already on a 16th grid line
        t.advance(0.05); // beat 0.6
        assert_eq!(t.quantised_start(0.25), 0.75);
    }

    #[test]
    fn transport_quantised_start_stays_when_already_on_boundary() {
        let mut t = LocalTransport::new(120.0);
        t.advance(2.0); // exactly beat 4.0 = one bar
        assert_eq!(t.beat(), 4.0);
        assert_eq!(t.quantised_start(4.0), 4.0);
        assert_eq!(t.beat(), 4.0);
        // Beat 0 is on every grid line.
        let mut z = LocalTransport::new(120.0);
        assert_eq!(z.quantised_start(4.0), 0.0);
        assert_eq!(z.beat(), 0.0);
    }

    #[test]
    fn transport_quantised_start_starts_a_stopped_transport() {
        let mut t = LocalTransport::new(120.0);
        t.stop();
        assert!(!t.is_playing());
        assert_eq!(t.quantised_start(4.0), 0.0);
        assert!(t.is_playing());
        // And it keeps running from the snapped position.
        t.advance(0.5);
        assert_eq!(t.beat(), 1.0);
    }

    #[test]
    fn transport_quantised_start_guards_bad_quantum() {
        for &q in &[0.0, -1.0, -4.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut t = LocalTransport::new(120.0);
            t.advance(0.75); // beat 1.5
            let beat = t.quantised_start(q);
            assert_eq!(beat, 1.5, "quantum {q}");
            assert_eq!(t.beat(), 1.5, "quantum {q}");
            assert!(t.is_playing(), "quantum {q}");
        }
    }

    #[test]
    fn transport_garbage_bpm_falls_back_to_120() {
        for &bpm in &[
            0.0,
            -1.0,
            -120.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1e-320,
            f64::MIN_POSITIVE,
        ] {
            let mut t = LocalTransport::new(bpm);
            assert_eq!(t.tempo(), DEFAULT_BPM, "new({bpm})");
            t.advance(0.5);
            assert_eq!(t.beat(), 1.0, "new({bpm}) advance");
            // set_tempo shares the guard and never disturbs the beat.
            t.set_tempo(bpm);
            assert_eq!(t.tempo(), DEFAULT_BPM, "set_tempo({bpm})");
            assert_eq!(t.beat(), 1.0, "set_tempo({bpm}) beat");
        }
        // Merely extreme, but representable, tempos are honoured.
        let slow = LocalTransport::new(1e-300);
        assert_eq!(slow.tempo(), 1e-300);
        let fast = LocalTransport::new(1e300);
        assert_eq!(fast.tempo(), 1e300);
    }

    #[test]
    fn transport_beat_to_sample_maps_beats_to_frames() {
        let t = LocalTransport::new(120.0);
        assert_eq!(t.beat_to_sample(0.0, 96_000.0), 0);
        assert_eq!(t.beat_to_sample(1.0, 96_000.0), 48_000); // 0.5 s
        assert_eq!(t.beat_to_sample(4.0, 96_000.0), 192_000); // one bar at 120
        assert_eq!(t.beat_to_sample(2.0, 44_100.0), 44_100);
        // 60 BPM: one beat is one second.
        let slow = LocalTransport::new(60.0);
        assert_eq!(slow.beat_to_sample(1.0, 48_000.0), 48_000);
        assert_eq!(slow.beat_to_sample(2.5, 48_000.0), 120_000);
        // 240 BPM: four beats is one second.
        let fast = LocalTransport::new(240.0);
        assert_eq!(fast.beat_to_sample(4.0, 48_000.0), 48_000);
        // The mapping is independent of where the transport currently is.
        let mut moved = LocalTransport::new(120.0);
        moved.advance(3.0);
        assert_eq!(moved.beat_to_sample(1.0, 96_000.0), 48_000);
    }

    #[test]
    fn transport_beat_to_sample_guards_garbage_and_saturates() {
        let t = LocalTransport::new(137.0);
        for &bad in &[f64::NAN, f64::NEG_INFINITY, f64::INFINITY, -1.0, -0.5] {
            assert_eq!(t.beat_to_sample(bad, 48_000.0), 0, "beat {bad}");
        }
        for &fs in &[0.0, -48_000.0, f64::NAN, f64::NEG_INFINITY, f64::INFINITY] {
            assert_eq!(t.beat_to_sample(4.0, fs), 0, "fs {fs}");
        }
        // Overflow saturates instead of wrapping, truncating to 0 or panicking.
        assert_eq!(t.beat_to_sample(1e300, 96_000.0), u64::MAX);
        assert_eq!(t.beat_to_sample(f64::MAX, 96_000.0), u64::MAX);
    }

    #[test]
    fn transport_advance_ignores_garbage_dt() {
        let mut t = LocalTransport::new(120.0);
        for &bad in &[f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, -0.5, 0.0] {
            t.advance(bad);
            assert_eq!(t.beat(), 0.0, "dt {bad}");
        }
        t.advance(0.5);
        assert_eq!(t.beat(), 1.0);
        // An increment too large to represent cannot poison the position.
        t.advance(f64::MAX);
        assert_eq!(t.beat(), 1.0);
        assert!(t.phase().is_finite());
    }

    #[test]
    fn transport_two_peers_sharing_a_clock_agree() {
        // Two transports driven through the same `SharedClock` surface stay bit-identical.
        let mut a = LocalTransport::new(120.0);
        let mut b = LocalTransport::new(120.0);
        for &dt in &[0.5, 0.25, 0.125, 1.0, 0.0625] {
            assert_eq!(tick(&mut a, dt), tick(&mut b, dt));
        }
        assert_eq!(a.beat(), b.beat());
        assert_eq!(a, b);

        // A leader behind a trait object and a local follower advance in lockstep.
        let mut leader: Box<dyn SharedClock> = Box::new(LocalTransport::new(90.0));
        let mut follower = LocalTransport::new(leader.tempo());
        leader.advance(0.5);
        follower.advance(0.5);
        assert_eq!(leader.beat(), follower.beat());
        assert_eq!(leader.tempo(), follower.tempo());
        // Tempo changes made through the trait are visible immediately.
        leader.set_tempo(180.0);
        assert_eq!(leader.tempo(), 180.0);
        assert_eq!(leader.beat(), 0.75); // 90 BPM * 0.5 s = 0.75 beats
    }

    #[test]
    fn transport_feeds_transport_snapshot_and_tempo_map() {
        let mut t = LocalTransport::new(120.0);
        t.advance(0.5); // beat 1.0 = 0.5 s
        let map = TempoMap::constant(t.tempo());
        let snap = TransportSnapshot {
            playing: t.is_playing(),
            beat: t.beat(),
            tempo_bpm: t.tempo(),
            // The local clock is its own source of truth: never "lost".
            valid: true,
        };
        assert!(snap.playing);
        assert!(snap.valid);
        assert_eq!(snap.tempo_bpm, 120.0);
        assert_eq!(snap.beat, 1.0);
        // The snapshot's beat and the tempo map agree from both directions...
        assert_eq!(map.seconds_at(snap.beat), 0.5);
        assert_eq!(map.beat_at(0.5), snap.beat);
        // ...and the frame mapping agrees with the same 0.5 s.
        assert_eq!(t.beat_to_sample(snap.beat, 96_000.0), 48_000);
    }

    #[test]
    fn transport_is_deterministic_and_cloneable() {
        let mut a = LocalTransport::new(137.0);
        let mut b = a.clone();
        for _ in 0..16 {
            a.advance(0.125);
            b.advance(0.125);
            assert_eq!(a.beat(), b.beat());
        }
        assert_eq!(a, b);
        assert!(a.beat().is_finite());
        assert!(a.tempo().is_finite());
        assert!(b.phase().is_finite());
    }

    #[cfg(feature = "link")]
    #[test]
    fn transport_link_peer_opens_with_session_tempo_and_transport() {
        let mut peer = LinkPeer::open(120.0).expect("a Link peer opens on this host");
        assert_eq!(peer.quantum(), LinkPeer::DEFAULT_QUANTUM);
        assert!(
            (peer.tempo() - 120.0).abs() < 0.01,
            "initial tempo {}",
            peer.tempo()
        );
        // A lone peer is its own session: a tempo request takes, the transport starts.
        peer.set_tempo(150.0);
        assert!(
            (peer.tempo() - 150.0).abs() < 0.01,
            "tempo after set_tempo {}",
            peer.tempo()
        );
        peer.set_playing(true);
        assert!(peer.is_playing());
        // The beat is phase-encoded: inside [0, quantum) and moving at the session tempo.
        let a = peer.beat();
        assert!(
            (0.0..peer.quantum()).contains(&a),
            "beat {a} outside the quantum"
        );
        peer.advance(1000.0); // no-op: the clock is the host clock
        std::thread::sleep(std::time::Duration::from_millis(300));
        let b = peer.beat();
        let moved = (b - a).rem_euclid(peer.quantum());
        let expected = 0.3 * 150.0 / 60.0; // 0.3 s at 150 bpm = 0.75 beats
        assert!(
            (moved - expected).abs() < 0.2,
            "moved {moved} beats in 0.3 s at 150 bpm (expected ~{expected})"
        );
        let ph = peer.phase();
        let bt = peer.beat();
        assert!(
            (ph - bt).abs() < 0.01,
            "phase {ph} is the beat inside the quantum: {bt}"
        );
        // SharedClock forwards.
        let clock: &mut dyn SharedClock = &mut peer;
        clock.set_tempo(90.0);
        assert!((clock.tempo() - 90.0).abs() < 0.01);
        assert!((clock.beat() - peer.beat()).abs() < 0.05);
        peer.set_playing(false);
        assert!(!peer.is_playing());
    }

    /// Two Link peers on this host over real UDP multicast (224.76.78.75:20808): discovery,
    /// one session, a peer's tempo change 120 -> 130 followed, transport propagation and
    /// beat-phase alignment (jitter recorded). Needs a network environment that permits
    /// UDP multicast, so it is `#[ignore]`d to keep `cargo test` deterministic:
    ///
    /// `cargo test -p owb-control --features link -- --ignored --nocapture`
    #[cfg(feature = "link")]
    #[test]
    #[ignore = "needs UDP multicast on this host"]
    fn transport_link_peer_two_instances_follow_tempo_and_alignment() {
        use std::time::{Duration, Instant};

        fn wait_for(what: &str, secs: f64, mut cond: impl FnMut() -> bool) -> Result<f64, String> {
            let t0 = Instant::now();
            while t0.elapsed().as_secs_f64() < secs {
                if cond() {
                    return Ok(t0.elapsed().as_secs_f64());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(format!("timed out after {secs} s waiting for {what}"))
        }

        let mut a = LinkPeer::open(120.0).expect("peer a opens");
        let mut b = LinkPeer::open(120.0).expect("peer b opens");
        // Discovery + measurement + one session.
        wait_for("peer discovery", 15.0, || {
            a.num_peers() == 1 && b.num_peers() == 1
        })
        .expect("both peers see each other");
        eprintln!(
            "discovery: a peers {} b peers {} — tempo a {:.2} b {:.2}",
            a.num_peers(),
            b.num_peers(),
            a.tempo(),
            b.tempo()
        );
        wait_for("tempo agreement", 5.0, || {
            (a.tempo() - b.tempo()).abs() < 0.01
        })
        .expect("one session tempo");

        // A peer's tempo change 120 -> 130 reaches the other: how long does it take?
        a.set_tempo(130.0);
        let lag = wait_for("tempo 130 on b", 5.0, || (b.tempo() - 130.0).abs() < 0.01)
            .expect("b follows a's new tempo");
        let lag_beats = lag * 130.0 / 60.0;
        eprintln!("tempo 120 -> 130 followed by b in {lag:.3} s ({lag_beats:.2} beats at 130 bpm)");
        assert!(
            lag_beats < 4.0,
            "tempo change took {lag_beats:.2} beats (> one bar at 130 bpm)"
        );

        // Transport: start on b, a follows.
        b.set_playing(true);
        let start_lag = wait_for("transport start on a", 5.0, || a.is_playing()).expect("a starts");
        eprintln!("transport start on b followed by a in {start_lag:.3} s");

        // The beat moves at the session tempo (mod the quantum).
        let q = a.quantum();
        let (t0, ba0) = (Instant::now(), a.beat());
        std::thread::sleep(Duration::from_millis(500));
        let dt = t0.elapsed().as_secs_f64();
        let moved = (a.beat() - ba0).rem_euclid(q);
        let expected = dt * a.tempo() / 60.0;
        eprintln!(
            "beat moved {moved:.4} in {dt:.3} s at {:.1} bpm -> expected {expected:.4}",
            a.tempo()
        );
        assert!(
            (moved - expected).abs() < 0.25,
            "beat rate off: moved {moved:.4}, expected {expected:.4}"
        );

        // Phase alignment: sample both peers back to back for 2 s; record the phase gap in
        // beats and in milliseconds at the session tempo.
        let mut n = 0usize;
        let mut sum = 0.0f64;
        let mut max = 0.0f64;
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end {
            let d = (a.beat() - b.beat()).rem_euclid(q);
            let gap = d.min(q - d); // circular distance, beats
            sum += gap;
            max = max.max(gap);
            n += 1;
            std::thread::sleep(Duration::from_millis(10));
        }
        let ms_per_beat = 60_000.0 / a.tempo();
        eprintln!(
            "phase gap over {n} samples: mean {:.4} beats ({:.2} ms), max {:.4} beats ({:.2} ms), quantum {q}",
            sum / n as f64,
            sum / n as f64 * ms_per_beat,
            max,
            max * ms_per_beat
        );
        assert!(max < 0.05, "phase gap {max} beats exceeds 0.05 beats");

        drop(b);
        wait_for("bye-bye", 5.0, || a.num_peers() == 0).expect("b's leave is seen by a");
    }
}
