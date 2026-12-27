//! Voice engine: a compiled closed XY loop, resampled into a loop-length bank
//! ladder and traced at the note-controlled scan-loop rate.
//!
//! A note sets the scan-loop rate (`rate_hz`, 20..=2000 Hz, `docs/live-design.md` §5.1):
//! the loop repeats `rate_hz` times per second, so the loop length in output samples is
//! `L = fs / rate_hz`. Instead of resampling the geometry every block, [`Voice::new`]
//! precomputes a ladder of resampled copies of the source loop; [`Voice::set_rate`] picks
//! the two neighbouring banks and a crossfade amount, and [`Voice::render`] reads both
//! banks at the current phase and blends them.
//!
//! # Ladder
//!
//! [`BANK_COUNT`] = **17** banks, matching the legacy `owb-plug` bank count (the 17 morph
//! levels per frame-rate bank). The loop lengths are log-spaced from
//! `max(stroke_count, 64)` (shortest loop = highest note) up to
//! `min(round(fs / 20 Hz), 1 << 16)` samples (longest loop = lowest note):
//!
//! ```text
//! len[i] = round(lo * (hi / lo)^(i / 16))     i = 0..=16, len[0] = lo, len[16] = hi
//! ```
//!
//! If `stroke_count` exceeds the 20 Hz ceiling the ladder's top is raised to
//! `max(stroke_count, 64)` too (the alias guard wins over the 1 << 16 cap): the ladder always
//! reaches at least the geometry's stroke count, so no requested length can fall below it.
//!
//! # Alias guard
//!
//! A requested `L = fs / rate_hz` is clamped to the ladder, whose lower end is
//! `max(stroke_count, 64)` samples. A high note whose `fs / rate_hz` would fall below the
//! geometry's stroke count therefore lands on the shortest bank (`stroke_count` samples, or
//! 64 if smaller): the pitch stays at the note's rate, the trace keeps at least one sample
//! per stroke. The 20 Hz ceiling (`L` above the ladder top) clamps to the longest bank.
//!
//! # Resample kernel
//!
//! Each bank is the source loop resampled to that bank's length with an **8-tap
//! Blackman-windowed sinc** kernel (half-width 4 source samples):
//!
//! ```text
//! sinc(t)  = sin(pi t) / (pi t)                     (1 at t = 0)
//! w(t)     = 0.42 + 0.5 cos(pi t / 4) + 0.08 cos(pi t / 2)   for |t| <= 4, else 0
//! h(t, c)  = c * sinc(c t) * w(t)                   c = min(1, dst_len / src_points)
//! ```
//!
//! `c` is the length-ratio cutoff: `1` when upsampling or keeping the same length (no
//! sharpening past the source Nyquist), `dst_len / src_points` when shrinking. The 8 tap
//! weights are renormalised to sum 1 at each output point. The source loop is closed, so
//! taps wrap around its point count (periodic band-limited interpolation). When a bank's
//! length equals the source point count the copy is exact (no interpolation). The kernel is
//! symmetric: `h(-t, c) == h(t, c)`.
//!
//! # Frame-locked pitch (D1)
//!
//! With `frame_locked == true` (the `sync_to_display` switch) [`Voice::set_rate`] snaps the
//! rate to the nearest `k * fps` inside 20..=2000 Hz; free-rate mode uses the rate as is.
//!
//! # Gate (D2) and gain
//!
//! [`Voice::render`] writes silence while `gate == false` and holds the phase there; the
//! note's velocity/deflection gain arrives as the `gain` argument (`MidiOut.deflection_gain`
//! times `inst.gain` at the output stage). Everything after [`Voice::new`] is arithmetic on
//! the precomputed banks: no allocation, no locks, no logging, no clock or RNG, deterministic
//! f64 until the f32 output slices.
//!
//! # Follow-host transport freeze
//!
//! [`Voice::set_frozen`] freezes the loop phase: while frozen, [`Voice::render`] keeps
//! emitting from the **current** loop position (gate and gain unchanged, so every sample in
//! the block reads the same loop position) and advances the phase by nothing. Unfreezing
//! resumes from that exact phase. [`Voice::new`] starts unfrozen, and `set_frozen(false)`
//! leaves the output bit-identical to the unfrozen behaviour at every block size. The plugin
//! freezes only in `FollowHost` transport mode with frame-locked pitch while the host
//! transport is stopped (`s4-09`, `lib.rs`).
//!
//! # Polyphony hook
//!
//! One [`Voice`] is one mono legato voice (D3). Polyphony (N additive voices whose XY
//! outputs sum) is a later follow-up: construct N `Voice`s, each fed its own note's rate,
//! gate and gain, and sum their rendered blocks.

use crate::midi::{RATE_MAX_HZ, RATE_MIN_HZ};

/// Number of loop-length banks in the ladder (matches the legacy 17-level bank count).
pub const BANK_COUNT: usize = 17;

/// Shortest loop length in the ladder, in samples (unless `stroke_count` is larger).
const MIN_BANK_LEN: usize = 64;

/// Longest loop length in the ladder, in samples (the `1 << 16` cap).
const MAX_BANK_LEN: usize = 1 << 16;

/// Half-width of the 8-tap windowed-sinc kernel, in source samples.
const KERNEL_HALF_WIDTH: f64 = 4.0;

/// Number of kernel taps evaluated per output point (offsets -3..=4 around the integer floor).
const KERNEL_TAPS: i64 = 8;

/// Display frame rate used by the instrument's `process()` when frame-locked
/// (`sync_to_display`) mode is selected. The brief gives `set_rate` an explicit `fps`; the
/// plugin's host shell has no display-fps parameter yet, so it passes this default (60 fps,
/// the live preview target in `docs/live-design.md` §6.4).
pub const DEFAULT_DISPLAY_FPS: f64 = 60.0;

/// A closed XY path: the geometry traced once (interleaved x,y; len = 2 * points).
#[derive(Debug, Clone, PartialEq)]
pub struct LoopSource {
    /// Interleaved samples `[x0, y0, x1, y1, ...]`, length `2 * points`.
    pub xy: Vec<f32>,
    /// The geometry's stroke count: the loop must not be shorter than this many samples.
    pub stroke_count: usize,
}

impl LoopSource {
    /// Number of point pairs in [`LoopSource::xy`].
    pub fn points(&self) -> usize {
        self.xy.len() / 2
    }
}

/// A mono legato voice tracing one closed loop at a MIDI-controlled rate.
///
/// Construct with [`Voice::new`] (off the audio thread: builds the bank ladder), choose the
/// rate per block with [`Voice::set_rate`], and render with [`Voice::render`].
#[derive(Debug, Clone)]
pub struct Voice {
    /// Device sample rate in Hz used for the ladder and the phase increment.
    pub fs: f64,
    /// The closed loop the voice traces.
    pub source: LoopSource,
    /// Position in the loop, `0..1`.
    phase: f64,
    /// When true the loop phase is frozen (`s4-09`, follow-host transport): `render` reads
    /// the current position without advancing the phase.
    frozen: bool,
    /// Current (glide-followed, frame-locked-if-enabled) rate in Hz.
    rate_hz: f64,
    /// Lower bracketing bank index into `banks` / `lens`.
    bank_lo: usize,
    /// Upper bracketing bank index into `banks` / `lens`.
    bank_hi: usize,
    /// Crossfade between the banks: `0` = `bank_lo`, `1` = `bank_hi`.
    bank_mix: f64,
    /// Precomputed banks: each is the source loop resampled to `lens[i]` points
    /// (interleaved x,y, length `2 * lens[i]`). Built once in [`Voice::new`].
    banks: Vec<Vec<f32>>,
    /// Loop length in points of each bank in `banks`, ascending.
    lens: Vec<usize>,
}

impl Voice {
    /// Precompute the loop-length bank ladder and build a voice for `fs`.
    ///
    /// The ladder has [`BANK_COUNT`] = 17 log-spaced lengths from
    /// `max(stroke_count, 64)` up to `min(round(fs / 20 Hz), 1 << 16)`; each bank is the
    /// source loop resampled to that length with the 8-tap Blackman-windowed sinc kernel
    /// documented at the module top (cutoff `c = min(1, dst_len / src_points)`, taps
    /// normalised to sum 1). A malformed source (odd xy length, empty) is trimmed/padded to
    /// one zero point; a non-positive or non-finite `fs` falls back to 48 kHz. Starts at
    /// 440 Hz (A4), phase 0. Allocation happens here only; [`Voice::render`] never allocates.
    pub fn new(fs: f64, mut source: LoopSource) -> Self {
        let fs = if fs.is_finite() && fs > 0.0 {
            fs
        } else {
            48_000.0
        };

        // Keep the interleaved xy pair-aligned and non-empty.
        if source.xy.len() % 2 == 1 {
            source.xy.pop();
        }
        if source.xy.is_empty() {
            source.xy.push(0.0);
            source.xy.push(0.0);
        }
        let src_points = source.xy.len() / 2;

        let stroke_count = source.stroke_count.max(1);
        let lower = stroke_count.max(MIN_BANK_LEN).max(1);
        let upper_raw = ((fs / RATE_MIN_HZ).round() as i64).clamp(1, MAX_BANK_LEN as i64) as usize;
        let upper = upper_raw.max(lower);

        // Log-spaced bank lengths: len[i] = round(lo * (hi / lo)^(i / 16)).
        let mut lens = Vec::with_capacity(BANK_COUNT);
        let ratio = upper as f64 / lower as f64;
        for i in 0..BANK_COUNT {
            let len = if i == 0 {
                lower
            } else if i == BANK_COUNT - 1 || upper == lower {
                upper
            } else {
                let t = i as f64 / (BANK_COUNT - 1) as f64;
                let len = (lower as f64 * ratio.powf(t)).round() as usize;
                len.clamp(lower, upper)
            };
            let len = len.max(lens.last().copied().unwrap_or(lower));
            lens.push(len);
        }
        // Pin the top of the ladder exactly to `upper`.
        if let Some(last) = lens.last_mut() {
            *last = upper;
        }

        let mut banks = Vec::with_capacity(BANK_COUNT);
        for &len in &lens {
            banks.push(resample_loop(&source.xy, src_points, len));
        }

        let mut voice = Self {
            fs,
            source,
            phase: 0.0,
            frozen: false,
            rate_hz: sanitize_rate_hz(440.0),
            bank_lo: 0,
            bank_hi: 0,
            bank_mix: 0.0,
            banks,
            lens,
        };
        let len = voice.clamped_len_for(voice.rate_hz);
        voice.select_banks(len);
        voice
    }

    /// The output sample length of the loop at `rate_hz`: `fs / rate`, with `rate` clamped
    /// to 20..=2000 Hz (so the result lies between `fs / 2000` and `fs / 20`).
    ///
    /// A non-finite or non-positive `rate_hz` is treated as 440 Hz; an invalid `fs` as
    /// 48 kHz. This is the raw loop length before the ladder / stroke-count clamp.
    pub fn loop_len_for(rate_hz: f64, fs: f64) -> f64 {
        let rate = sanitize_rate_hz(rate_hz);
        let sr = if fs.is_finite() && fs > 0.0 {
            fs
        } else {
            48_000.0
        };
        sr / rate
    }

    /// Choose the bank pair + blend for `rate_hz` and set the current rate; the phase is
    /// kept.
    ///
    /// With `frame_locked == true` the rate is snapped to the nearest `k * fps` inside
    /// 20..=2000 Hz (falling back to the clamped free rate if no `k` fits); with
    /// `frame_locked == false` the rate is used as given, clamped to 20..=2000 Hz. The
    /// loop length `L = fs / rate_hz` is clamped to the ladder (never below `stroke_count`,
    /// never above the ladder's top), bracketed by two neighbouring banks, and
    /// `bank_mix = (L - len[lo]) / (len[hi] - len[lo])`.
    pub fn set_rate(&mut self, rate_hz: f64, frame_locked: bool, fps: f64) {
        let base = sanitize_rate_hz(rate_hz);
        let rate = if frame_locked {
            snap_to_fps(base, fps)
        } else {
            base
        };
        self.rate_hz = rate;
        let len = self.clamped_len_for(rate);
        self.select_banks(len);
    }

    /// Current (glide-followed, possibly frame-locked) rate in Hz.
    pub fn rate_hz(&self) -> f64 {
        self.rate_hz
    }

    /// Freeze (`true`) or resume (`false`) the loop phase (`s4-09`).
    ///
    /// While frozen, [`Voice::render`] keeps emitting from the current loop position (gate
    /// and gain unchanged) and advances the phase by nothing; unfreezing resumes from that
    /// exact phase. A new voice starts unfrozen, and `set_frozen(false)` leaves the output
    /// bit-identical to the unfrozen behaviour at every block size.
    pub fn set_frozen(&mut self, frozen: bool) {
        self.frozen = frozen;
    }

    /// Whether the loop phase is currently frozen (`s4-09`).
    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    /// Current loop position, `0..1` (normalised phase).
    pub fn phase(&self) -> f64 {
        self.phase
    }

    /// Effective loop length in samples for `rate_hz`: [`Voice::loop_len_for`] clamped to
    /// the ladder (`max(stroke_count, 64)` .. ladder top).
    pub fn clamped_len_for(&self, rate_hz: f64) -> f64 {
        let raw = Self::loop_len_for(rate_hz, self.fs);
        if self.lens.is_empty() {
            return raw;
        }
        let lower = self.lens[0] as f64;
        let upper = self.lens[self.lens.len() - 1] as f64;
        raw.clamp(lower, upper)
    }

    /// Effective loop length in samples for the current rate.
    pub fn loop_len(&self) -> f64 {
        self.clamped_len_for(self.rate_hz)
    }

    /// The precomputed ladder lengths in samples (ascending, length [`BANK_COUNT`]).
    pub fn bank_lengths(&self) -> &[usize] {
        &self.lens
    }

    /// The current bank selection `(lo, hi, mix)`: bank indices bracketing `loop_len()` and
    /// the crossfade amount (`0` = `lo`, `1` = `hi`).
    pub fn bank_selection(&self) -> (usize, usize, f64) {
        (self.bank_lo, self.bank_hi, self.bank_mix)
    }

    /// Render `out_l`/`out_r` (X/Y, length = samples) from the loop.
    ///
    /// Per sample: read both bracketing banks at `phase` (linear interpolation between
    /// neighbouring points, wrapping around the closed loop), blend by `bank_mix`, multiply
    /// by `gain`, then advance `phase += rate_hz / fs` (wrapping at 1.0). When the voice is
    /// frozen (`s4-09`, [`Voice::set_frozen`]) every sample reads the current loop position
    /// and the phase does not advance; gate and gain are unchanged. `gate == false` writes
    /// silence (D2) and holds the phase. No allocation, no locks, no logging; `gain` is f64
    /// and converted to f32 only at the output slices.
    pub fn render(&mut self, out_l: &mut [f32], out_r: &mut [f32], gate: bool, gain: f64) {
        if !gate {
            for sample in out_l.iter_mut() {
                *sample = 0.0;
            }
            for sample in out_r.iter_mut() {
                *sample = 0.0;
            }
            return;
        }

        let frames = out_l.len().min(out_r.len());
        let g = if gain.is_finite() { gain.max(0.0) } else { 0.0 };
        if self.banks.is_empty() || self.lens.is_empty() || frames == 0 {
            for sample in out_l.iter_mut() {
                *sample = 0.0;
            }
            for sample in out_r.iter_mut() {
                *sample = 0.0;
            }
            return;
        }

        let last = self.banks.len().min(self.lens.len()) - 1;
        let lo = self.bank_lo.min(last);
        let hi = self.bank_hi.min(last);
        let mix = if self.bank_mix.is_finite() {
            self.bank_mix.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let lo_len = self.lens[lo];
        let hi_len = self.lens[hi];
        let bank_lo = &self.banks[lo];
        let bank_hi = &self.banks[hi];

        let inc = if self.fs.is_finite() && self.fs > 0.0 {
            self.rate_hz / self.fs
        } else {
            0.0
        };
        let mut phase = if self.phase.is_finite() {
            self.phase - self.phase.floor()
        } else {
            0.0
        };

        for i in 0..frames {
            let (x_lo, y_lo) = read_bank(bank_lo, lo_len, phase);
            let (x_hi, y_hi) = if hi == lo {
                (x_lo, y_lo)
            } else {
                read_bank(bank_hi, hi_len, phase)
            };
            let x = x_lo + (x_hi - x_lo) * mix;
            let y = y_lo + (y_hi - y_lo) * mix;
            out_l[i] = (x * g) as f32;
            out_r[i] = (y * g) as f32;

            if !self.frozen {
                phase += inc;
                if phase >= 1.0 {
                    phase -= phase.floor();
                } else if phase < 0.0 {
                    phase = 0.0;
                }
            }
        }
        for sample in out_l[frames..].iter_mut() {
            *sample = 0.0;
        }
        for sample in out_r[frames..].iter_mut() {
            *sample = 0.0;
        }
        self.phase = phase;
    }

    /// Bracket `len` by two neighbouring ladder lengths and set `bank_lo` / `bank_hi` /
    /// `bank_mix`.
    fn select_banks(&mut self, len: f64) {
        let n = self.lens.len();
        if n == 0 {
            self.bank_lo = 0;
            self.bank_hi = 0;
            self.bank_mix = 0.0;
            return;
        }
        if len <= self.lens[0] as f64 {
            self.bank_lo = 0;
            self.bank_hi = 0;
            self.bank_mix = 0.0;
            return;
        }
        if len >= self.lens[n - 1] as f64 {
            self.bank_lo = n - 1;
            self.bank_hi = n - 1;
            self.bank_mix = 0.0;
            return;
        }
        for i in 0..(n - 1) {
            let a = self.lens[i] as f64;
            let b = self.lens[i + 1] as f64;
            if len <= b {
                self.bank_lo = i;
                self.bank_hi = i + 1;
                self.bank_mix = if b > a {
                    ((len - a) / (b - a)).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                return;
            }
        }
        self.bank_lo = n - 1;
        self.bank_hi = n - 1;
        self.bank_mix = 0.0;
    }
}

/// Clamp a requested rate into 20..=2000 Hz; non-finite or non-positive falls back to 440 Hz.
fn sanitize_rate_hz(rate_hz: f64) -> f64 {
    if rate_hz.is_finite() && rate_hz > 0.0 {
        rate_hz.clamp(RATE_MIN_HZ, RATE_MAX_HZ)
    } else {
        440.0
    }
}

/// Snap `rate_hz` (already clamped into 20..=2000 Hz) to the nearest `k * fps` inside
/// 20..=2000 Hz. An invalid `fps` or one with no integer `k` in range leaves the rate as is.
fn snap_to_fps(rate_hz: f64, fps: f64) -> f64 {
    if !fps.is_finite() || fps <= 0.0 {
        return rate_hz;
    }
    let k_min = (RATE_MIN_HZ / fps).ceil().max(1.0);
    let k_max = (RATE_MAX_HZ / fps).floor();
    if k_max < k_min {
        return rate_hz;
    }
    let k = (rate_hz / fps).round().clamp(k_min, k_max);
    (k * fps).clamp(RATE_MIN_HZ, RATE_MAX_HZ)
}

/// Unnormalised sinc: `sin(pi t) / (pi t)`, `1` at `t = 0`.
fn sinc(t: f64) -> f64 {
    if t.abs() < 1e-12 {
        1.0
    } else {
        let x = std::f64::consts::PI * t;
        x.sin() / x
    }
}

/// The 8-tap Blackman-windowed sinc kernel at signed distance `t` (in source samples) with
/// cutoff `cutoff` (clamped into `0..=1`; `1` = unity):
///
/// `h(t, c) = c * sinc(c * t) * w(t / 4)`, `w(x) = 0.42 + 0.5 cos(pi x) + 0.08 cos(2 pi x)`
/// for `|t| <= 4`, `0` outside. Even in `t`: `h(-t, c) == h(t, c)`.
pub fn kernel(t: f64, cutoff: f64) -> f64 {
    if !t.is_finite() || t.abs() >= KERNEL_HALF_WIDTH {
        return 0.0;
    }
    let c = if cutoff.is_finite() {
        cutoff.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let x = t / KERNEL_HALF_WIDTH;
    let window = 0.42
        + 0.5 * (std::f64::consts::PI * x).cos()
        + 0.08 * (2.0 * std::f64::consts::PI * x).cos();
    c * sinc(c * t) * window
}

/// Resample the closed loop `src_xy` (`src_points` points, interleaved x,y) to `dst_len`
/// points with the 8-tap Blackman-windowed sinc kernel.
///
/// Cutoff `c = min(1, dst_len / src_points)`; taps wrap around the loop; weights are
/// normalised to sum 1 per output point. When `dst_len == src_points` the source is copied
/// verbatim (exact identity). Returns `2 * dst_len` interleaved f32 samples.
pub fn resample_loop(src_xy: &[f32], src_points: usize, dst_len: usize) -> Vec<f32> {
    if dst_len == 0 {
        return Vec::new();
    }
    let available = src_xy.len() / 2;
    let n = src_points.min(available);
    if n == 0 {
        return vec![0.0_f32; 2 * dst_len];
    }
    if dst_len == n {
        return src_xy[..2 * n].to_vec();
    }

    let cutoff = if dst_len < n {
        dst_len as f64 / n as f64
    } else {
        1.0
    };
    let n_f = n as f64;
    let m_f = dst_len as f64;
    let mut out = vec![0.0_f32; 2 * dst_len];
    for j in 0..dst_len {
        // Source position of output point j, in source points (cyclic).
        let pos = j as f64 * n_f / m_f;
        let base = pos.floor() as i64;
        let mut sum_x = 0.0_f64;
        let mut sum_y = 0.0_f64;
        let mut sum_w = 0.0_f64;
        for k in 0..KERNEL_TAPS {
            // Offsets -3..=4 around floor(pos): the 8 taps whose |t| < 4.
            let idx_f = base - 3 + k;
            let t = pos - idx_f as f64;
            let w = kernel(t, cutoff);
            if w == 0.0 {
                continue;
            }
            let idx = idx_f.rem_euclid(n as i64) as usize;
            let x = src_xy[2 * idx] as f64;
            let y = src_xy[2 * idx + 1] as f64;
            sum_x += w * x;
            sum_y += w * y;
            sum_w += w;
        }
        if sum_w.abs() > 1e-12 {
            out[2 * j] = (sum_x / sum_w) as f32;
            out[2 * j + 1] = (sum_y / sum_w) as f32;
        }
    }
    out
}

/// Linear-interpolated read of one bank at normalised `phase` (`0..1`), wrapping around the
/// closed loop. Returns f64 `(x, y)`.
fn read_bank(bank: &[f32], len: usize, phase: f64) -> (f64, f64) {
    if len == 0 || bank.len() < 2 * len {
        return (0.0, 0.0);
    }
    let pos = phase * len as f64;
    let base = pos.floor();
    let i0 = (base as usize) % len;
    let i1 = (i0 + 1) % len;
    let frac = pos - base;
    let x0 = bank[2 * i0] as f64;
    let y0 = bank[2 * i0 + 1] as f64;
    let x1 = bank[2 * i1] as f64;
    let y1 = bank[2 * i1 + 1] as f64;
    (x0 + (x1 - x0) * frac, y0 + (y1 - y0) * frac)
}
