//! The audio tap: one [`TapFrame`] per video frame from a stream of mono-mixed samples.
//!
//! [`Tap`] is a streaming state machine: feed it interleaved `f32` samples in blocks of any
//! size with [`Tap::push_samples`] and it returns the [`TapFrame`]s that were completed by
//! that call. The frame grid (`round(sample_rate / frame_rate)` samples per frame), the
//! filter state and the feature history carry across calls, so block boundaries never change
//! a frame; only the trailing samples of a partial frame wait for the next push. It runs on
//! the visual thread (never in the audio callback) and allocates only the history rings (the
//! returned `Vec` plus the bounded flux/interval histories) — no threads, no RNG, no clock,
//! no `unsafe`, deterministic `f64` arithmetic.
//!
//! # Signal path and exact formulas
//!
//! Per push, each interleaved group of `channels` samples is mixed to mono in `f64`:
//!
//! ```text
//! m[n] = (1 / channels) * Σ_c x_c[n]          (a non-finite result becomes 0.0)
//! ```
//!
//! **Band split** — two stateful one-pole low-pass filters (`LP`, the usual exponential
//! smoothing form) at the low/mid and mid/high cutoffs, split by differencing:
//!
//! ```text
//! a(c)       = 1 - exp(-2π c / fs)                     one-pole coefficient for cutoff c
//! y_low[n]   = y_low[n-1] + a(c_low) * (m[n] - y_low[n-1])
//! y_mid[n]   = y_mid[n-1] + a(c_mid) * (m[n] - y_mid[n-1])
//! low[n]     = y_low[n]                                low-pass at c_low  (6 dB/oct roll-off)
//! mid[n]     = y_mid[n] - y_low[n]                     band between c_low and c_mid
//! high[n]    = m[n] - y_mid[n]                         > c_mid (high-pass at c_mid)
//! ```
//!
//! `c_low = band_edges_hz[1]` and `c_mid = band_edges_hz[2]`. [`TapSettings::band_edges_hz`]
//! is `[0, low, mid, high_top]`: index 0 is DC and index 3 is the nominal top of the high
//! band — both are carried for settings/UI and not used by the recursion (the one-pole
//! high-pass has no upper corner). Defaults are `[0.0, 300.0, 1500.0, 20_000.0]` Hz, chosen
//! so a 60 Hz tone lands in `low` and a 6 kHz tone in `high`, each with the other two bands
//! under 0.2 (see `band_split_separates_a_low_and_a_high_tone`); the split is coarse by
//! design (one-pole = 6 dB/oct), so a 6 kHz tone still leaves ~0.14 in `mid`.
//!
//! **Per-frame features** (`N = frame_len` samples, one frame per `fs / frame_rate` samples):
//!
//! ```text
//! level  = clamp(sqrt((1/N) Σ m[n]^2),      0, 1)       RMS of the mono mix
//! peak   = clamp(max |m[n]|,                0, 1)
//! low    = clamp(sqrt((1/N) Σ low[n]^2),    0, 1)       band RMS (same clamp for mid, high)
//! mid    = clamp(sqrt((1/N) Σ mid[n]^2),    0, 1)
//! high   = clamp(sqrt((1/N) Σ high[n]^2),   0, 1)
//! ```
//!
//! **Flux** — positive band-energy flux per band: for each band `b` in `low`, `mid`, `high`
//! (`e_b` the emitted band RMS, `e_prev_b` the previous frame's value, `0` before the first
//! frame):
//!
//! ```text
//! low_flux  = max(0, low  - prev_low)                  in 0..1, same units as the RMS values
//! mid_flux  = max(0, mid  - prev_mid)                  in 0..1
//! high_flux = max(0, high - prev_high)                 in 0..1
//! flux      = low_flux + mid_flux + high_flux          in 0..3 (the full-band sum)
//! ```
//!
//! The per-band values are what the audio bridge turns into band-scoped onset events
//! (`owb_react::bridge`); `flux` is their sum, kept as the full-band onset reading.
//!
//! **Running mean** — the mean of the last `K = min(window_frames, frames seen)` flux
//! values, *including the current frame's flux*:
//!
//! ```text
//! mean = (1/K) Σ_{k=0..K-1} flux[k]
//! ```
//!
//! Including the current frame means the first frame can never be an onset (`flux > 1.8 *
//! flux` is false), so a stream that starts mid-tone does not fire a spurious trigger on
//! frame 0.
//!
//! **Onset** — flux above the adaptive threshold, with a sensitivity floor and a 2-frame
//! refractory:
//!
//! ```text
//! onset = flux > onset_ratio * mean  &&  flux > ONSET_FLOOR        (while refractory == 0)
//! refractory = 2 after every onset: the next two frames cannot be onsets
//! ```
//!
//! The floor ([`ONSET_FLOOR`] = 0.03) is a documented addition to the brief's ratio rule: a
//! steady non-frame-aligned tone has a small frame-rate RMS beat (mean square varies by
//! ~1% with the phase of the tone against the frame grid), which can exceed `1.8 × mean` even
//! though nothing resembles an attack (measured: a 5 kHz or 10 kHz sine at 48 kHz / 60 fps
//! fires ~13 onsets per second through the ratio rule alone). A flux jump of 0.03 in summed
//! band RMS corresponds to roughly a 2–3% full-scale RMS step inside one frame, so real
//! attacks pass easily (the 2 kHz click in the tests lands at flux ≈ 0.30).
//!
//! **Tempo** — inter-onset intervals measured in frames between consecutive onsets (the
//! last `window_frames` intervals are kept). Recomputed at every onset:
//!
//! ```text
//! bpm(i)  = 60 / (interval_frames(i) * frame_secs)     frame_secs = frame_len / fs
//! keep intervals with tempo_min_bpm <= bpm(i) <= tempo_max_bpm
//! tempo   = 60 / (median(kept intervals) * frame_secs)  when onsets >= 3 and kept is non-empty
//! tempo   = None                                        otherwise (fewer than 3 onsets, or none in range)
//! ```
//!
//! The median of an even count is the mean of the two middle values. Once estimated the last
//! value is held until the next onset recomputes it, so `tempo_bpm` is `None` on every frame
//! before the third onset and then `Some(last estimate)` (stable between beats).
//!
//! **Phase** — position inside the estimated beat period:
//!
//! ```text
//! period_frames = 60 / tempo / frame_secs
//! phase_01      = clamp((index - last_onset_index) / period_frames, 0, 1)
//! ```
//!
//! `0.0` on an onset frame, `1/period` per following frame, clamped at `1.0` if no further
//! onset arrives, and `0.0` while no tempo is known yet (before the third onset).
//!
//! # Sanitisation (total constructors, never a panic)
//!
//! [`Tap::new`] clamps every setting instead of failing: a non-positive / non-finite
//! `sample_rate` setting falls back to the `sample_rate` argument (and that to 48 kHz); a
//! non-positive / non-finite `frame_rate` falls back to 60 fps; the frame length
//! `round(fs / frame_rate)` is clamped to `1..=1e9` samples; the two band cutoffs fall back
//! to 300 / 1500 Hz when unusable, are clamped to `0.45 * fs` and re-ordered to
//! `c_low < c_mid`; a non-positive / non-finite `onset_ratio` falls back to 1.8; the tempo
//! range falls back to 60..180 bpm per endpoint and is swapped if reversed; `window_frames`
//! is at least 1. `push_samples` with `channels == 0` returns an empty vector, and trailing
//! samples that do not fill a whole interleaved group are ignored.
//!
//! # Determinism and tolerance
//!
//! The tap is a pure function of the sample stream: no threads, clock, RNG or I/O, only `f64`
//! arithmetic in a fixed order. Replaying the same PCM (or the same WAV bytes) twice yields
//! the identical [`TapFrame`] vector bit for bit, and chunking the stream differently through
//! [`Tap::push_samples`] cannot change a frame: the frame grid, the filter state and the
//! histories carry across calls. Chunk boundaries must fall on whole interleaved groups
//! (multiples of `channels` samples; a mono stream can be split at any sample). Mono and stereo
//! encodings of the same signal (the same value on each channel) give the same frames,
//! because the two-channel average is exact in `f64`. Non-finite input samples (NaN / ±inf)
//! make the mono mix `0.0` for that sample and never enter the filter or feature state, so
//! they cannot poison later frames.
//!
//! **Onset timing tolerance.** The onset decision is made per emitted frame from the emitted
//! band-RMS flux, so an attack is quantised to the frame grid `frame_len = round(fs /
//! frame_rate)` (800 samples = 16.7 ms at 48 kHz / 60 fps). For a single click at sample
//! offset `s` the onset lands on `floor(s / frame_len)` — the frame containing the flux peak
//! — or on `floor(s / frame_len) + 1` when almost all of the attack falls in the next frame
//! (e.g. it starts on the last sample of a frame, leaving that frame's flux under
//! [`ONSET_FLOOR`]). That ±1 frame is the documented onset tolerance; repeated replays of
//! the same input always give the same frame index (no jitter).
//!
//! **Tempo tolerance.** The tempo estimate is exact for a clean click train whose
//! inter-onset interval is a whole number of frames (a 0.5 s click train at 48 kHz / 60 fps
//! gives exactly `120.0` bpm from the third onset); otherwise it is within ±4 bpm of the
//! true tempo.

use std::collections::VecDeque;
use std::f64::consts::PI;

/// Sample rate used when neither `Tap::new`'s argument nor [`TapSettings::sample_rate`] is
/// usable.
pub const DEFAULT_SAMPLE_RATE: f64 = 48_000.0;
/// Default frame rate: one [`TapFrame`] per `round(sample_rate / frame_rate)` samples.
pub const DEFAULT_FRAME_RATE: f64 = 60.0;
/// Default band edges `[0, low, mid, high_top]` in Hz: the cutoffs actually used are 300 Hz
/// (`low`/`mid`) and 1500 Hz (`mid`/`high`); 0 and 20 000 Hz are nominal bounds.
pub const DEFAULT_BAND_EDGES_HZ: [f64; 4] = [0.0, 300.0, 1_500.0, 20_000.0];
/// Default onset ratio: flux must exceed `1.8 ×` the running mean.
pub const DEFAULT_ONSET_RATIO: f64 = 1.8;
/// Default lower tempo bound in bpm.
pub const DEFAULT_TEMPO_MIN_BPM: f64 = 60.0;
/// Default upper tempo bound in bpm.
pub const DEFAULT_TEMPO_MAX_BPM: f64 = 180.0;
/// Default onset/tempo history length in frames.
pub const DEFAULT_WINDOW_FRAMES: usize = 64;
/// Frames blocked after an onset: the two frames after an onset cannot be onsets.
pub const ONSET_REFRACTORY_FRAMES: u32 = 2;
/// Absolute flux floor: an onset also needs `flux > ONSET_FLOOR` (see the module docs).
pub const ONSET_FLOOR: f64 = 0.03;

/// Highest accepted band cutoff, as a fraction of the sample rate (same convention as
/// `owb-dsp`'s filters).
const MAX_CUTOFF_RATIO: f64 = 0.45;
/// Upper bound on `round(fs / frame_rate)`, so absurd settings cannot overflow the counter.
const MAX_FRAME_SAMPLES: usize = 1_000_000_000;

/// Settings of a [`Tap`]. Construct with `..TapSettings::default()` to change one field.
///
/// The default is 60 frames per second, 48 kHz (or the source's rate: `sample_rate == 0.0`),
/// band edges `[0, 300, 1500, 20_000]` Hz, onset ratio 1.8, tempo range 60..180 bpm and a
/// 64-frame history window. Unusable values are sanitised by [`Tap::new`] (see the module
/// docs).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TapSettings {
    /// Frames per second (one [`TapFrame`] per `round(sample_rate / frame_rate)` samples);
    /// e.g. 60.0. Non-positive / non-finite falls back to 60.0.
    pub frame_rate: f64,
    /// Analysis sample rate, set from the source. A positive value overrides the
    /// `sample_rate` argument of [`Tap::new`]; `0.0` (the default) means "keep the argument"
    /// (which itself falls back to 48 kHz). `replay_wav` always sets it from the WAV header.
    pub sample_rate: f64,
    /// Band edges `[0, low, mid, high_top]` in Hz: index 1 is the low/mid cutoff and index 2
    /// the mid/high cutoff of the two one-pole filters; index 0 (DC) and index 3 (nominal
    /// high-band top) are not used by the recursion. Default `[0, 300, 1500, 20_000]`.
    pub band_edges_hz: [f64; 4],
    /// Flux must exceed `onset_ratio ×` the running mean for an onset (default 1.8; an
    /// onset also needs `flux > ONSET_FLOOR`).
    pub onset_ratio: f64,
    /// Lower tempo bound in bpm for the inter-onset intervals used by the estimate
    /// (default 60.0).
    pub tempo_min_bpm: f64,
    /// Upper tempo bound in bpm for the inter-onset intervals used by the estimate
    /// (default 180.0).
    pub tempo_max_bpm: f64,
    /// Onset/tempo history length in frames (default 64): the flux running mean covers the
    /// last `window_frames` frames and the tempo estimate keeps the last `window_frames`
    /// inter-onset intervals. Clamped to at least 1 by [`Tap::new`].
    pub window_frames: usize,
}

impl Default for TapSettings {
    fn default() -> Self {
        Self {
            frame_rate: DEFAULT_FRAME_RATE,
            sample_rate: 0.0,
            band_edges_hz: DEFAULT_BAND_EDGES_HZ,
            onset_ratio: DEFAULT_ONSET_RATIO,
            tempo_min_bpm: DEFAULT_TEMPO_MIN_BPM,
            tempo_max_bpm: DEFAULT_TEMPO_MAX_BPM,
            window_frames: DEFAULT_WINDOW_FRAMES,
        }
    }
}

/// One analysed video frame — the tap's output, and the modulator sources /read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TapFrame {
    /// Frame number since the tap was created, starting at 0, incremented by one per frame
    /// (continuous across `push_samples` calls).
    pub index: u64,
    /// RMS of the mono mix over the frame, clamped to `0..1` (1.0 = full scale sine RMS is
    /// 0.707).
    pub level: f64,
    /// Largest `|mono sample|` in the frame, clamped to `0..1`.
    pub peak: f64,
    /// Low band RMS (one-pole low-pass at `band_edges_hz[1]`), clamped `0..1`.
    pub low: f64,
    /// Mid band RMS (low-pass at `band_edges_hz[2]` minus the low band), clamped `0..1`.
    pub mid: f64,
    /// High band RMS (mono mix minus the low-pass at `band_edges_hz[2]`), clamped `0..1`.
    pub high: f64,
    /// Positive band-RMS flux: `Σ max(0, band - band_prev)` over the three bands, `0..3`
    /// (`low_flux + mid_flux + high_flux`).
    pub flux: f64,
    /// Low-band positive flux `max(0, low - prev_low)`, `0..1`.
    pub low_flux: f64,
    /// Mid-band positive flux `max(0, mid - prev_mid)`, `0..1`.
    pub mid_flux: f64,
    /// High-band positive flux `max(0, high - prev_high)`, `0..1`.
    pub high_flux: f64,
    /// True when the flux beat the adaptive threshold (`flux > onset_ratio × mean` and
    /// `flux > ONSET_FLOOR`) outside the 2-frame refractory. Quantised to the frame grid:
    /// the event lands on the frame containing the attack's flux peak, i.e. within ±1 frame
    /// of the true attack position (see the module docs).
    pub onset: bool,
    /// Onset-period estimate in bpm from the median in-range inter-onset interval, once at
    /// least 3 onsets have been seen (and an interval fell inside `tempo_min..tempo_max`);
    /// `None` before that. Held at the last estimate between onsets.
    pub tempo_bpm: Option<f64>,
    /// Position in the estimated beat period: frames since the last onset divided by the
    /// period in frames, clamped `0..1`; `0.0` on an onset frame and while no tempo is known.
    pub phase_01: f64,
}

/// The streaming tap: filter state, the open frame's accumulator and the feature history.
///
/// Created with [`Tap::new`], fed with [`Tap::push_samples`]. Deterministic and `Send` (all
/// fields are plain data); owned by the visual thread.
#[derive(Debug)]
pub struct Tap {
    /// Effective analysis sample rate in Hz (always finite and positive).
    sample_rate: f64,
    /// Seconds per analysis frame: `samples_per_frame / sample_rate`.
    frame_secs: f64,
    /// Samples per analysis frame: `round(sample_rate / frame_rate)`, clamped `1..=1e9`.
    samples_per_frame: usize,
    /// Low/mid cutoff in Hz (effective, sanitised).
    low_cut_hz: f64,
    /// Mid/high cutoff in Hz (effective, sanitised).
    mid_cut_hz: f64,
    /// One-pole coefficient for `low_cut_hz`: `1 - exp(-2π c / fs)`.
    a_low: f64,
    /// One-pole coefficient for `mid_cut_hz`: `1 - exp(-2π c / fs)`.
    a_mid: f64,
    /// Onset ratio (finite, positive).
    onset_ratio: f64,
    /// Tempo range in bpm, ordered so `tempo_min_bpm <= tempo_max_bpm`.
    tempo_min_bpm: f64,
    tempo_max_bpm: f64,
    /// History length in frames (at least 1).
    window_frames: usize,
    /// State of the low-band one-pole low-pass.
    lp_low: f64,
    /// State of the mid-cutoff one-pole low-pass.
    lp_mid: f64,
    /// Sum of `m^2` over the open frame.
    acc_level: f64,
    /// Sum of `low^2` over the open frame.
    acc_low: f64,
    /// Sum of `mid^2` over the open frame.
    acc_mid: f64,
    /// Sum of `high^2` over the open frame.
    acc_high: f64,
    /// Max `|m|` over the open frame.
    acc_peak: f64,
    /// Samples accumulated in the open frame, `0..samples_per_frame`.
    acc_count: usize,
    /// Index of the next frame to emit.
    next_index: u64,
    /// Previous frame's band RMS values (0 before the first frame) for the flux.
    prev_low: f64,
    prev_mid: f64,
    prev_high: f64,
    /// Flux of the last `window_frames` frames, oldest first, current last.
    flux_history: VecDeque<f64>,
    /// Inter-onset intervals in frames, last `window_frames` onsets, oldest first.
    interval_history: VecDeque<f64>,
    /// Onsets seen since creation.
    onset_count: u64,
    /// Frame index of the most recent onset.
    last_onset_index: Option<u64>,
    /// Frames left in the refractory period (blocked); 2 right after an onset.
    refractory: u32,
    /// Last tempo estimate in bpm (`None` until the third onset).
    tempo_bpm: Option<f64>,
    /// Beat period in frames derived from `tempo_bpm`: `60 / bpm / frame_secs`.
    period_frames: Option<f64>,
}

impl Tap {
    /// Creates a tap analysing at `sample_rate` Hz with `settings`.
    ///
    /// `settings.sample_rate`, when finite and positive, overrides `sample_rate` (the
    /// source's rate wins); `settings.sample_rate == 0.0` keeps the `sample_rate` argument.
    /// If that is unusable too, 48 kHz is assumed. Every other field is sanitised as
    /// described in the module docs. Allocates only the (empty) bounded histories.
    pub fn new(sample_rate: f64, settings: TapSettings) -> Self {
        let from_argument = positive_or(sample_rate, DEFAULT_SAMPLE_RATE);
        let fs = positive_or(settings.sample_rate, from_argument);
        let frame_rate = positive_or(settings.frame_rate, DEFAULT_FRAME_RATE);
        let raw_frame_len = (fs / frame_rate).round();
        let frame_len = if !raw_frame_len.is_finite() || raw_frame_len < 1.0 {
            1
        } else if raw_frame_len > MAX_FRAME_SAMPLES as f64 {
            MAX_FRAME_SAMPLES
        } else {
            raw_frame_len as usize
        };
        let frame_secs = frame_len as f64 / fs;

        let ceiling = MAX_CUTOFF_RATIO * fs;
        let mut low_cut =
            positive_or(settings.band_edges_hz[1], DEFAULT_BAND_EDGES_HZ[1]).min(ceiling);
        let mut mid_cut =
            positive_or(settings.band_edges_hz[2], DEFAULT_BAND_EDGES_HZ[2]).min(ceiling);
        if mid_cut <= low_cut {
            mid_cut = (low_cut * 2.0).min(ceiling);
            if mid_cut <= low_cut {
                low_cut = 0.5 * mid_cut;
            }
        }
        let a_low = 1.0 - (-2.0 * PI * low_cut / fs).exp();
        let a_mid = 1.0 - (-2.0 * PI * mid_cut / fs).exp();

        let onset_ratio = positive_or(settings.onset_ratio, DEFAULT_ONSET_RATIO);
        let mut tempo_min_bpm = positive_or(settings.tempo_min_bpm, DEFAULT_TEMPO_MIN_BPM);
        let mut tempo_max_bpm = positive_or(settings.tempo_max_bpm, DEFAULT_TEMPO_MAX_BPM);
        if tempo_min_bpm > tempo_max_bpm {
            std::mem::swap(&mut tempo_min_bpm, &mut tempo_max_bpm);
        }
        let window_frames = settings.window_frames.max(1);

        Self {
            sample_rate: fs,
            frame_secs,
            samples_per_frame: frame_len,
            low_cut_hz: low_cut,
            mid_cut_hz: mid_cut,
            a_low,
            a_mid,
            onset_ratio,
            tempo_min_bpm,
            tempo_max_bpm,
            window_frames,
            lp_low: 0.0,
            lp_mid: 0.0,
            acc_level: 0.0,
            acc_low: 0.0,
            acc_mid: 0.0,
            acc_high: 0.0,
            acc_peak: 0.0,
            acc_count: 0,
            next_index: 0,
            prev_low: 0.0,
            prev_mid: 0.0,
            prev_high: 0.0,
            flux_history: VecDeque::new(),
            interval_history: VecDeque::new(),
            onset_count: 0,
            last_onset_index: None,
            refractory: 0,
            tempo_bpm: None,
            period_frames: None,
        }
    }

    /// Effective analysis sample rate in Hz.
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Samples per emitted [`TapFrame`]: `round(sample_rate / frame_rate)`, at least 1.
    pub fn samples_per_frame(&self) -> usize {
        self.samples_per_frame
    }

    /// Effective band cutoffs `(low/mid, mid/high)` in Hz after sanitisation.
    pub fn band_cutoffs_hz(&self) -> (f64, f64) {
        (self.low_cut_hz, self.mid_cut_hz)
    }

    /// Effective onset ratio after sanitisation.
    pub fn onset_ratio(&self) -> f64 {
        self.onset_ratio
    }

    /// Feeds interleaved `f32` samples (`channels` = 1 for mono, 2 for stereo, …), mono-mixes
    /// them and returns the [`TapFrame`]s completed by this call — whole frames only.
    ///
    /// Every group of `channels` samples averages to one mono sample in `f64`; a trailing
    /// partial group (fewer than `channels` samples) is ignored. Samples left over from a
    /// previous call are kept, so a frame split across calls is emitted once its last sample
    /// arrives; the trailing partial frame of a stream is never emitted. `channels == 0`
    /// returns an empty vector and changes nothing. No thread, clock or RNG: the same samples
    /// in the same order always produce the same frames, and different call boundaries (at
    /// whole interleaved groups) produce the identical frame sequence.
    pub fn push_samples(&mut self, interleaved: &[f32], channels: usize) -> Vec<TapFrame> {
        if channels == 0 {
            return Vec::new();
        }
        let mut frames = Vec::new();
        for group in interleaved.chunks_exact(channels) {
            let mut sum = 0.0f64;
            for &sample in group {
                sum += sample as f64;
            }
            let mono = sum / channels as f64;
            // A NaN / infinity in the input must not poison the history: treat it as silence.
            let mono = if mono.is_finite() { mono } else { 0.0 };
            self.push_mono(mono, &mut frames);
        }
        frames
    }

    /// Pushes one mono sample through the band split, accumulating into the open frame; emits
    /// a frame when the frame is full.
    fn push_mono(&mut self, x: f64, out: &mut Vec<TapFrame>) {
        self.lp_low += self.a_low * (x - self.lp_low);
        self.lp_mid += self.a_mid * (x - self.lp_mid);
        let low = self.lp_low;
        let mid = self.lp_mid - self.lp_low;
        let high = x - self.lp_mid;

        self.acc_level += x * x;
        self.acc_low += low * low;
        self.acc_mid += mid * mid;
        self.acc_high += high * high;
        let magnitude = x.abs();
        if magnitude > self.acc_peak {
            self.acc_peak = magnitude;
        }
        self.acc_count += 1;
        if self.acc_count >= self.samples_per_frame {
            let frame = self.finish_frame();
            out.push(frame);
        }
    }

    /// Closes the open frame: RMS values, flux, running mean, onset, tempo, phase; resets the
    /// accumulators and advances the frame index.
    fn finish_frame(&mut self) -> TapFrame {
        let n = self.acc_count.max(1) as f64;
        let level = (self.acc_level / n).sqrt().clamp(0.0, 1.0);
        let low = (self.acc_low / n).sqrt().clamp(0.0, 1.0);
        let mid = (self.acc_mid / n).sqrt().clamp(0.0, 1.0);
        let high = (self.acc_high / n).sqrt().clamp(0.0, 1.0);
        let peak = self.acc_peak.clamp(0.0, 1.0);
        self.acc_level = 0.0;
        self.acc_low = 0.0;
        self.acc_mid = 0.0;
        self.acc_high = 0.0;
        self.acc_peak = 0.0;
        self.acc_count = 0;

        // Positive band-RMS flux per band against the previous frame (0 before the first
        // frame); the full-band flux is their sum.
        let low_flux = (low - self.prev_low).max(0.0);
        let mid_flux = (mid - self.prev_mid).max(0.0);
        let high_flux = (high - self.prev_high).max(0.0);
        let flux = low_flux + mid_flux + high_flux;
        self.prev_low = low;
        self.prev_mid = mid;
        self.prev_high = high;

        // Running mean of the last `window_frames` fluxes, including the current one.
        self.flux_history.push_back(flux);
        while self.flux_history.len() > self.window_frames {
            self.flux_history.pop_front();
        }
        let mean = self.flux_history.iter().sum::<f64>() / self.flux_history.len() as f64;

        // Adaptive threshold + sensitivity floor, gated by the 2-frame refractory.
        let mut onset = false;
        if self.refractory > 0 {
            self.refractory -= 1;
        } else if flux > self.onset_ratio * mean && flux > ONSET_FLOOR {
            onset = true;
            self.refractory = ONSET_REFRACTORY_FRAMES;
        }

        let index = self.next_index;
        self.next_index = self.next_index.saturating_add(1);

        if onset {
            self.onset_count = self.onset_count.saturating_add(1);
            if let Some(last) = self.last_onset_index {
                let interval = index.saturating_sub(last) as f64;
                if interval > 0.0 {
                    self.interval_history.push_back(interval);
                    while self.interval_history.len() > self.window_frames {
                        self.interval_history.pop_front();
                    }
                }
            }
            self.last_onset_index = Some(index);
            self.tempo_bpm = self.estimate_tempo();
            self.period_frames = match self.tempo_bpm {
                Some(bpm) => Some(60.0 / bpm / self.frame_secs),
                None => None,
            };
        }

        let mut phase = 0.0;
        if let (Some(period), Some(last)) = (self.period_frames, self.last_onset_index) {
            if period > 0.0 {
                let since = index.saturating_sub(last) as f64;
                phase = (since / period).clamp(0.0, 1.0);
            }
        }

        TapFrame {
            index,
            level,
            peak,
            low,
            mid,
            high,
            flux,
            low_flux,
            mid_flux,
            high_flux,
            onset,
            tempo_bpm: self.tempo_bpm,
            phase_01: phase,
        }
    }

    /// Tempo estimate from the median in-range inter-onset interval, or `None` when fewer
    /// than 3 onsets have been seen or no kept interval sits inside the tempo range.
    fn estimate_tempo(&self) -> Option<f64> {
        if self.onset_count < 3 {
            return None;
        }
        let mut in_range: Vec<f64> = self
            .interval_history
            .iter()
            .copied()
            .filter(|&frames| {
                let bpm = 60.0 / (frames * self.frame_secs);
                bpm.is_finite() && bpm >= self.tempo_min_bpm && bpm <= self.tempo_max_bpm
            })
            .collect();
        if in_range.is_empty() {
            return None;
        }
        // `total_cmp`: a total order on the finite intervals (no NaN can be pushed).
        in_range.sort_by(|a, b| a.total_cmp(b));
        let count = in_range.len();
        let median = if count % 2 == 1 {
            in_range[count / 2]
        } else {
            0.5 * (in_range[count / 2 - 1] + in_range[count / 2])
        };
        let bpm = 60.0 / (median * self.frame_secs);
        if bpm.is_finite() && bpm > 0.0 {
            Some(bpm)
        } else {
            None
        }
    }
}

/// `value` when it is finite and positive, `fallback` otherwise (settings sanitisation).
fn positive_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}
