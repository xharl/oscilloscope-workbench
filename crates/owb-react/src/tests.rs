//! Host-free tests for the tap: synthesised signals only (no audio device, no fixture blobs),
//! WAV byte vectors built by helpers below. All signals are deterministic.
//!
//! Every test asserts against concrete numbers derived from the formulas documented in
//! `tap.rs`; the tap is plain `f64` arithmetic so the frames are reproducible bit for bit.

use std::f64::consts::PI;

use owb_project::{
    AudioBand, AudioEvent, AudioKind, AudioTrigger, Project, Quantise, Scene, Trigger,
    TriggerAction, TriggerEngine, TriggerOn,
};

use crate::bridge::{AudioBridge, BridgeSettings};
use crate::tap::{Tap, TapFrame, TapSettings, DEFAULT_BAND_EDGES_HZ};
use crate::{read_wav, replay_wav};

/// Sample rate used by the synthesis helpers.
const FS: f64 = 48_000.0;
/// Samples per tap frame at [`FS`] and 60 fps: 48 000 / 60.
const FRAME: usize = 800;

/// Mono sine of `amplitude` at `freq` Hz for `seconds` at [`FS`] (computed in `f64`, cast to
/// `f32`), starting at phase 0.
fn sine(freq: f64, amplitude: f64, seconds: f64) -> Vec<f32> {
    let n = (seconds * FS).round() as usize;
    (0..n)
        .map(|i| (amplitude * (2.0 * PI * freq * i as f64 / FS).sin()) as f32)
        .collect()
}

/// One click: a 15 ms 2 kHz burst with a 4 ms exponential decay — 720 samples at 48 kHz,
/// shorter than one 800-sample frame at 60 fps, so a click never straddles a frame boundary.
fn click() -> Vec<f32> {
    (0..720)
        .map(|i| {
            let t = i as f64 / FS;
            (0.9 * (-t / 0.004).exp() * (2.0 * PI * 2_000.0 * t).sin()) as f32
        })
        .collect()
}

/// `seconds` of silence at [`FS`] with one click starting every 0.5 s (the first at sample 0).
fn click_train(seconds: f64) -> Vec<f32> {
    let mut out = vec![0.0f32; (seconds * FS).round() as usize];
    let one = click();
    let step = 24_000usize; // 0.5 s at 48 kHz = 30 frames of 800 samples
    let mut at = 0usize;
    while at + one.len() <= out.len() {
        out[at..at + one.len()].copy_from_slice(&one);
        at += step;
    }
    out
}

/// `seconds` of silence at [`FS`] with one [`click`] starting at sample `offset`.
fn click_at(seconds: f64, offset: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; (seconds * FS).round() as usize];
    let one = click();
    let end = (offset + one.len()).min(out.len());
    if offset < end {
        out[offset..end].copy_from_slice(&one[..end - offset]);
    }
    out
}

/// Runs a mono signal through a fresh tap at [`FS`] with `settings`.
fn run_mono(samples: &[f32], settings: TapSettings) -> Vec<TapFrame> {
    let mut tap = Tap::new(FS, settings);
    tap.push_samples(samples, 1)
}

/// Replays `samples` (interleaved, `channels` per group) through a fresh tap at [`FS`],
/// cycling the call sizes in `sizes` until the stream is exhausted. Every size must be a
/// whole number of interleaved groups.
fn replay_in_chunks(
    samples: &[f32],
    channels: usize,
    settings: TapSettings,
    sizes: &[usize],
) -> Vec<TapFrame> {
    assert!(!sizes.is_empty(), "chunk schedule must not be empty");
    let mut tap = Tap::new(FS, settings);
    let mut frames: Vec<TapFrame> = Vec::new();
    let mut at = 0usize;
    let mut k = 0usize;
    while at < samples.len() {
        let step = sizes[k % sizes.len()];
        assert!(
            step >= channels && step % channels == 0,
            "chunk size {step} is not a whole number of {channels}-sample groups"
        );
        let end = (at + step).min(samples.len());
        frames.extend(tap.push_samples(&samples[at..end], channels));
        at = end;
        k += 1;
    }
    frames
}

/// Bit-exact comparison of two frame sequences: every field of every [`TapFrame`] must
/// match, comparing `f64` values by their bit patterns (so `-0.0` and `+0.0` differ too).
fn assert_frames_bit_identical(a: &[TapFrame], b: &[TapFrame], what: &str) {
    assert_eq!(a.len(), b.len(), "{what}: frame count differs");
    for (fa, fb) in a.iter().zip(b) {
        assert_eq!(fa.index, fb.index, "{what}: index at frame {}", fa.index);
        assert_eq!(
            fa.level.to_bits(),
            fb.level.to_bits(),
            "{what}: level at frame {}",
            fa.index
        );
        assert_eq!(
            fa.peak.to_bits(),
            fb.peak.to_bits(),
            "{what}: peak at frame {}",
            fa.index
        );
        assert_eq!(
            fa.low.to_bits(),
            fb.low.to_bits(),
            "{what}: low at frame {}",
            fa.index
        );
        assert_eq!(
            fa.mid.to_bits(),
            fb.mid.to_bits(),
            "{what}: mid at frame {}",
            fa.index
        );
        assert_eq!(
            fa.high.to_bits(),
            fb.high.to_bits(),
            "{what}: high at frame {}",
            fa.index
        );
        assert_eq!(
            fa.flux.to_bits(),
            fb.flux.to_bits(),
            "{what}: flux at frame {}",
            fa.index
        );
        for (name, (a, b)) in [
            ("low_flux", (fa.low_flux, fb.low_flux)),
            ("mid_flux", (fa.mid_flux, fb.mid_flux)),
            ("high_flux", (fa.high_flux, fb.high_flux)),
        ] {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "{what}: {name} at frame {}",
                fa.index
            );
        }
        assert_eq!(fa.onset, fb.onset, "{what}: onset at frame {}", fa.index);
        assert_eq!(
            fa.tempo_bpm.is_none(),
            fb.tempo_bpm.is_none(),
            "{what}: tempo presence at frame {}",
            fa.index
        );
        if let (Some(ta), Some(tb)) = (fa.tempo_bpm, fb.tempo_bpm) {
            assert_eq!(
                ta.to_bits(),
                tb.to_bits(),
                "{what}: tempo_bpm at frame {}",
                fa.index
            );
        }
        assert_eq!(
            fa.phase_01.to_bits(),
            fb.phase_01.to_bits(),
            "{what}: phase_01 at frame {}",
            fa.index
        );
    }
}

/// Asserts every numeric feature of every frame is finite (no NaN / infinity leaked into the
/// filter or feature state).
fn assert_frames_finite(frames: &[TapFrame], what: &str) {
    for f in frames {
        assert!(
            f.level.is_finite()
                && f.peak.is_finite()
                && f.low.is_finite()
                && f.mid.is_finite()
                && f.high.is_finite()
                && f.flux.is_finite()
                && f.low_flux.is_finite()
                && f.mid_flux.is_finite()
                && f.high_flux.is_finite()
                && f.phase_01.is_finite()
                && f.tempo_bpm.map_or(true, f64::is_finite),
            "{what}: frame {} carries a non-finite feature",
            f.index
        );
    }
}

// ---------------------------------------------------------------------------------------
// WAV byte builders (the tests write the expected bytes by hand, no files on disk)
// ---------------------------------------------------------------------------------------

/// One RIFF chunk: four-byte id, little-endian size, body, plus a pad byte when the body
/// length is odd (RIFF chunks are word aligned).
fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + body.len() + 1);
    out.extend_from_slice(id);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    if body.len() % 2 == 1 {
        out.push(0);
    }
    out
}

/// A 16-byte `fmt ` chunk body (`cbSize` omitted as for PCM/float files).
fn fmt_chunk(format: u16, channels: u16, sample_rate: u32, bits: u16) -> Vec<u8> {
    let block_align = channels * (bits / 8);
    let byte_rate = sample_rate * block_align as u32;
    let mut body = Vec::with_capacity(16);
    body.extend_from_slice(&format.to_le_bytes());
    body.extend_from_slice(&channels.to_le_bytes());
    body.extend_from_slice(&sample_rate.to_le_bytes());
    body.extend_from_slice(&byte_rate.to_le_bytes());
    body.extend_from_slice(&block_align.to_le_bytes());
    body.extend_from_slice(&bits.to_le_bytes());
    chunk(b"fmt ", &body)
}

/// A complete RIFF/WAVE file: `RIFF` + size + `WAVE` + `fmt ` + `data`, with the RIFF size
/// field filled in (the reader ignores it, the helper stays standards-correct).
fn wav_file(format: u16, channels: u16, sample_rate: u32, bits: u16, data: &[u8]) -> Vec<u8> {
    let fmt = fmt_chunk(format, channels, sample_rate, bits);
    let data_chunk = chunk(b"data", data);
    let mut out = Vec::with_capacity(12 + fmt.len() + data_chunk.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((4 + fmt.len() + data_chunk.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(&fmt);
    out.extend_from_slice(&data_chunk);
    out
}

/// Interleaved little-endian PCM-16 sample bytes.
fn pcm16_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

/// Interleaved little-endian PCM-24 sample bytes (three bytes per signed 24-bit value).
fn pcm24_bytes(samples: &[i32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 3);
    for sample in samples {
        out.push((sample & 0xff) as u8);
        out.push(((sample >> 8) & 0xff) as u8);
        out.push(((sample >> 16) & 0xff) as u8);
    }
    out
}

/// Interleaved little-endian PCM-32 sample bytes.
fn pcm32_bytes(samples: &[i32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 4);
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

/// Interleaved little-endian IEEE float-32 sample bytes.
fn f32_bytes(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 4);
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

/// 1 s of interleaved stereo PCM-16 at 48 kHz: a click every 0.25 s on the left channel
/// (frames 0, 15, 30, 45) mixed with a 220 Hz tone at 0.4 on the right channel.
fn pcm16_stereo_signal() -> Vec<i16> {
    let n = 48_000usize;
    let mut left = vec![0.0f32; n];
    let mut right = vec![0.0f32; n];
    let one = click();
    let mut at = 0usize;
    while at + one.len() <= n {
        left[at..at + one.len()].copy_from_slice(&one);
        at += 12_000; // 0.25 s
    }
    for (i, value) in right.iter_mut().enumerate() {
        *value = (0.4 * (2.0 * PI * 220.0 * i as f64 / FS).sin()) as f32;
    }
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let l = (left[i].clamp(-1.0, 1.0) * 32_767.0).round() as i16;
        let r = (right[i].clamp(-1.0, 1.0) * 32_767.0).round() as i16;
        out.push(l);
        out.push(r);
    }
    out
}

// ---------------------------------------------------------------------------------------
// Tap: signals
// ---------------------------------------------------------------------------------------

#[test]
fn silence_gives_zero_level_and_no_onset() {
    let frames = run_mono(&vec![0.0f32; 48_000], TapSettings::default());
    assert_eq!(frames.len(), 60, "1 s at 48 kHz / 60 fps is 60 frames");
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(f.index, i as u64, "frame indices are sequential from 0");
        assert_eq!(f.level, 0.0, "frame {i} level");
        assert_eq!(f.peak, 0.0, "frame {i} peak");
        assert_eq!(f.low, 0.0, "frame {i} low");
        assert_eq!(f.mid, 0.0, "frame {i} mid");
        assert_eq!(f.high, 0.0, "frame {i} high");
        assert_eq!(f.flux, 0.0, "frame {i} flux");
        assert!(!f.onset, "frame {i}: silence must never trigger an onset");
        assert_eq!(f.tempo_bpm, None, "frame {i}: no tempo from silence");
        assert_eq!(f.phase_01, 0.0, "frame {i}: no phase from silence");
    }
}

#[test]
fn dc_free_tone_has_no_onsets() {
    let frames = run_mono(&sine(440.0, 1.0, 2.0), TapSettings::default());
    assert_eq!(frames.len(), 120, "2 s at 60 fps is 120 frames");
    let rms = 0.5_f64.sqrt(); // 0.7071 for a unit-amplitude sine
    for (i, f) in frames.iter().enumerate() {
        assert!(
            !f.onset,
            "steady 440 Hz sine must not onset, got an onset at frame {i} (flux {})",
            f.flux
        );
        assert!(
            (f.level - rms).abs() < 0.02,
            "frame {i} level {} is not the 440 Hz sine RMS {rms}",
            f.level
        );
        assert_eq!(f.tempo_bpm, None, "frame {i}: a steady tone has no tempo");
        assert_eq!(f.phase_01, 0.0, "frame {i}: no tempo, no phase");
        assert!(
            f.flux.is_finite() && f.peak <= 1.0 && f.low <= 1.0 && f.mid <= 1.0 && f.high <= 1.0,
            "frame {i} carries a non-finite or out-of-range value"
        );
    }
}

#[test]
fn click_train_at_120_bpm_estimates_tempo() {
    let frames = run_mono(&click_train(8.0), TapSettings::default());
    assert_eq!(frames.len(), 480, "8 s at 60 fps is 480 frames");

    // Clicks start at sample 0, 24 000, 48 000, … = frames 0, 30, 60, … . The click at frame 0
    // is the very first flux sample (mean == flux), so the onsets are frames 30..=450.
    let onsets: Vec<u64> = frames.iter().filter(|f| f.onset).map(|f| f.index).collect();
    let want: Vec<u64> = (1..16).map(|k| k * 30).collect();
    assert_eq!(onsets, want, "one onset every 30 frames (0.5 s = 120 bpm)");

    // Fewer than three onsets -> no tempo. The third onset at frame 90 gives 120 bpm.
    for f in &frames[..90] {
        assert_eq!(f.tempo_bpm, None, "frame {} has a tempo too early", f.index);
    }
    for f in &frames[90..] {
        let bpm = f.tempo_bpm.expect("tempo from the third onset on");
        assert!(
            (bpm - 120.0).abs() < 4.0,
            "frame {} tempo {bpm} bpm is not 120 +- 4",
            f.index
        );
    }

    // Phase: 0 on every onset frame, then 1/30 per frame and clamped at 1, wrapping to 0 on
    // the next onset (frames 30, 60, 90, …).
    for f in &frames[90..] {
        let want_phase = ((f.index - 90) % 30) as f64 / 30.0;
        assert!(
            (f.phase_01 - want_phase).abs() < 1.0e-6,
            "frame {} phase {} != {want_phase}",
            f.index,
            f.phase_01
        );
    }
    let wraps = frames
        .windows(2)
        .filter(|pair| pair[1].phase_01 < pair[0].phase_01)
        .count();
    assert!(
        wraps >= 10,
        "phase should wrap at every beat after the tempo is known, saw {wraps} wraps"
    );
    for f in &frames[..90] {
        assert_eq!(
            f.phase_01, 0.0,
            "frame {} has a phase before any tempo",
            f.index
        );
    }
}

#[test]
fn band_split_separates_a_low_and_a_high_tone() {
    // Default cutoffs: 300 Hz low/mid, 1500 Hz mid/high.
    let low_frames = run_mono(&sine(60.0, 1.0, 1.0), TapSettings::default());
    let low = low_frames.last().expect("1 s gives 60 frames");
    assert!(
        low.low > 0.2 && low.mid < 0.2 && low.high < 0.2,
        "60 Hz tone: low {} mid {} high {}",
        low.low,
        low.mid,
        low.high
    );
    assert!(
        low.low > 2.0 * low.mid && low.low > 2.0 * low.high,
        "60 Hz tone: low {} should dominate mid {} and high {}",
        low.low,
        low.mid,
        low.high
    );
    assert!(
        low_frames.iter().all(|f| !f.onset),
        "a steady 60 Hz tone must not onset"
    );

    let high_frames = run_mono(&sine(6_000.0, 1.0, 1.0), TapSettings::default());
    let high = high_frames.last().expect("1 s gives 60 frames");
    assert!(
        high.high > 0.2 && high.mid < 0.2 && high.low < 0.2,
        "6 kHz tone: low {} mid {} high {}",
        high.low,
        high.mid,
        high.high
    );
    assert!(
        high.high > 2.0 * high.mid && high.high > 2.0 * high.low,
        "6 kHz tone: high {} should dominate mid {} and low {}",
        high.high,
        high.mid,
        high.low
    );
    assert!(
        high_frames.iter().all(|f| !f.onset),
        "a steady 6 kHz tone must not onset"
    );
}

#[test]
fn per_band_flux_tracks_each_band_separately() {
    // A 60 Hz tone starting from silence: the attack is low-band flux, not high.
    let low_frames = run_mono(&sine(60.0, 1.0, 0.2), TapSettings::default());
    let attack = low_frames[0];
    assert!(
        attack.low_flux > 0.3 && attack.low_flux > attack.high_flux,
        "60 Hz attack: low_flux {} must dominate high_flux {}",
        attack.low_flux,
        attack.high_flux
    );
    assert_eq!(
        attack.flux,
        attack.low_flux + attack.mid_flux + attack.high_flux,
        "the full-band flux is the sum of the three band fluxes"
    );
    let steady = low_frames[1];
    assert!(
        steady.low_flux < 0.01 && steady.mid_flux < 0.01 && steady.high_flux < 0.01,
        "a steady tone has no per-band flux after the attack: {steady:?}"
    );

    // A 6 kHz tone: the attack is high-band flux, not low.
    let high_frames = run_mono(&sine(6_000.0, 1.0, 0.2), TapSettings::default());
    let attack = high_frames[0];
    assert!(
        attack.high_flux > 0.3 && attack.high_flux > attack.low_flux,
        "6 kHz attack: high_flux {} must dominate low_flux {}",
        attack.high_flux,
        attack.low_flux
    );
    for frame in low_frames.iter().chain(high_frames.iter()) {
        assert!(frame.low_flux >= 0.0 && frame.mid_flux >= 0.0 && frame.high_flux >= 0.0);
    }
}

#[test]
fn onsets_respect_the_two_frame_refractory() {
    // 60 frames of alternating loud (0.8 amplitude 1 kHz) and silent 800-sample frames:
    // flux jumps at every loud frame, so only the 2-frame refractory keeps the onsets apart.
    let mut samples = Vec::with_capacity(48_000);
    for frame in 0..60 {
        for i in 0..FRAME {
            let value = if frame % 2 == 0 {
                0.8 * (2.0 * PI * 1_000.0 * i as f64 / FS).sin()
            } else {
                0.0
            };
            samples.push(value as f32);
        }
    }
    let frames = run_mono(&samples, TapSettings::default());
    let onsets: Vec<u64> = frames.iter().filter(|f| f.onset).map(|f| f.index).collect();
    assert!(
        onsets.len() >= 4,
        "the loud frames must produce several onsets, got {onsets:?}"
    );
    for pair in onsets.windows(2) {
        assert!(
            pair[1] - pair[0] >= 3,
            "onsets {} and {} are closer than the 2-frame refractory allows",
            pair[0],
            pair[1]
        );
    }
}

#[test]
fn chunked_pushes_match_a_single_push() {
    // A gated 330 Hz tone (on/off every 4000 samples, 12.5 Hz) with attacks inside frames.
    let mono: Vec<f32> = (0..48_000)
        .map(|i| {
            let t = i as f64 / FS;
            let gate = if (i / 4_000) % 2 == 0 { 1.0 } else { 0.0 };
            (0.5 * gate * (2.0 * PI * 330.0 * t).sin()) as f32
        })
        .collect();
    let mut whole = Tap::new(FS, TapSettings::default());
    let single = whole.push_samples(&mono, 1);

    let mut chunked = Tap::new(FS, TapSettings::default());
    let mut pieces: Vec<TapFrame> = Vec::new();
    for piece in mono.chunks(333) {
        pieces.extend(chunked.push_samples(piece, 1));
    }
    assert_eq!(single.len(), 60);
    assert_eq!(
        single, pieces,
        "block boundaries must not change a single TapFrame"
    );
}

#[test]
fn push_samples_emits_whole_frames_only() {
    let mut tap = Tap::new(FS, TapSettings::default());
    assert_eq!(tap.samples_per_frame(), FRAME);

    assert!(
        tap.push_samples(&vec![0.0f32; FRAME - 1], 1).is_empty(),
        "799 samples make no frame"
    );
    let first = tap.push_samples(&[0.0f32], 1);
    assert_eq!(first.len(), 1, "the 800th sample completes frame 0");
    assert_eq!(first[0].index, 0);

    let batch = tap.push_samples(&vec![0.0f32; 1_600], 1);
    assert_eq!(batch.len(), 2, "1600 samples make two whole frames");
    assert_eq!(batch[0].index, 1);
    assert_eq!(batch[1].index, 2);

    assert!(
        tap.push_samples(&vec![0.0f32; FRAME - 1], 1).is_empty(),
        "799 of 800 samples leave the frame open"
    );
    let last = tap.push_samples(&[0.0f32], 1);
    assert_eq!(last.len(), 1);
    assert_eq!(last[0].index, 3, "indexes continue across pushes");
}

#[test]
fn push_samples_with_zero_channels_is_empty() {
    let mut tap = Tap::new(FS, TapSettings::default());
    assert!(
        tap.push_samples(&[0.5, 0.5, 0.5], 0).is_empty(),
        "0 channels is a no-op, not a panic"
    );
    assert!(tap.push_samples(&[], 2).is_empty(), "no samples, no frames");
    // 3 samples of a stereo stream are one mono sample plus a dropped dangling sample: no
    // frame can be completed.
    assert!(
        tap.push_samples(&[0.5, 0.5, 0.5], 2).is_empty(),
        "a partial interleaved group is ignored"
    );
}

#[test]
fn stereo_mix_is_the_channel_average() {
    // 0.6 on the left and 0.2 on the right mix to the DC value (0.6 + 0.2) / 2 = 0.4.
    let mut interleaved = Vec::with_capacity(96_000);
    for _ in 0..48_000 {
        interleaved.push(0.6f32);
        interleaved.push(0.2f32);
    }
    let mut tap = Tap::new(FS, TapSettings::default());
    let frames = tap.push_samples(&interleaved, 2);
    assert_eq!(frames.len(), 60);
    let last = frames.last().expect("60 frames");
    assert!(
        (last.level - 0.4).abs() < 1.0e-6,
        "mono mix (0.6 + 0.2) / 2 = 0.4, level is {}",
        last.level
    );
    assert!(
        (last.peak - 0.4).abs() < 1.0e-6,
        "peak of the mono mix is {}",
        last.peak
    );
    assert!(
        (last.low - 0.4).abs() < 1.0e-6,
        "DC belongs to the low band, got {}",
        last.low
    );
    assert!(
        last.mid < 1.0e-6 && last.high < 1.0e-6,
        "DC must not leak into mid {} / high {}",
        last.mid,
        last.high
    );
}

#[test]
fn settings_are_sanitised() {
    // `sample_rate == 0` means "use the argument".
    let tap = Tap::new(44_100.0, TapSettings::default());
    assert_eq!(tap.sample_rate(), 44_100.0);
    assert_eq!(tap.samples_per_frame(), 735, "44100 / 60 = 735");

    // A positive `settings.sample_rate` overrides the argument.
    let tap = Tap::new(
        44_100.0,
        TapSettings {
            sample_rate: 48_000.0,
            ..Default::default()
        },
    );
    assert_eq!(tap.sample_rate(), 48_000.0);
    assert_eq!(tap.samples_per_frame(), 800);

    // An unusable argument falls back to 48 kHz.
    let tap = Tap::new(0.0, TapSettings::default());
    assert_eq!(tap.sample_rate(), 48_000.0);
    assert_eq!(tap.samples_per_frame(), 800);

    // Every junk field falls back to its default instead of producing NaN or a panic.
    let tap = Tap::new(
        FS,
        TapSettings {
            sample_rate: -1.0,
            frame_rate: f64::NAN,
            band_edges_hz: [0.0, f64::NAN, -5.0, 0.0],
            onset_ratio: f64::NAN,
            tempo_min_bpm: 0.0,
            tempo_max_bpm: f64::INFINITY,
            window_frames: 0,
        },
    );
    assert_eq!(tap.sample_rate(), 48_000.0);
    assert_eq!(tap.samples_per_frame(), 800, "NaN frame_rate -> 60 fps");
    assert_eq!(
        tap.band_cutoffs_hz(),
        (DEFAULT_BAND_EDGES_HZ[1], DEFAULT_BAND_EDGES_HZ[2])
    );
    assert_eq!(tap.onset_ratio(), 1.8);

    // Reversed band edges are re-ordered so the low cutoff stays below the mid cutoff.
    let tap = Tap::new(
        FS,
        TapSettings {
            band_edges_hz: [0.0, 10_000.0, 5_000.0, 20_000.0],
            ..Default::default()
        },
    );
    let (low_cut, mid_cut) = tap.band_cutoffs_hz();
    assert!(
        low_cut > 0.0 && low_cut < mid_cut && mid_cut <= 0.45 * FS,
        "cutoffs {low_cut} / {mid_cut} must be ordered below 0.45 fs"
    );
}

// ---------------------------------------------------------------------------------------
// WAV reader + replay
// ---------------------------------------------------------------------------------------

#[test]
fn wav_round_trip_pcm16_stereo() {
    let pcm = pcm16_stereo_signal();
    let bytes = wav_file(1, 2, 48_000, 16, &pcm16_bytes(&pcm));

    let (rate, channels, decoded) = read_wav(&bytes).expect("hand-built PCM16 stereo WAV parses");
    assert_eq!(rate, 48_000);
    assert_eq!(channels, 2);
    let expected: Vec<f32> = pcm.iter().map(|&s| s as f32 / 32_768.0).collect();
    assert_eq!(decoded, expected, "PCM16 decodes to s / 32768 exactly");

    let from_wav = replay_wav(&bytes, TapSettings::default()).expect("replay parses the WAV");
    let mut tap = Tap::new(48_000.0, TapSettings::default());
    let direct = tap.push_samples(&expected, 2);
    assert_eq!(
        from_wav, direct,
        "replaying the WAV equals pushing the same samples directly"
    );
    assert_eq!(from_wav.len(), 60, "1 s at 60 fps is 60 frames");
    assert!(
        from_wav.iter().filter(|f| f.onset).count() >= 2,
        "the click train in the test signal must produce onsets"
    );
}

#[test]
fn replay_is_deterministic() {
    let pcm = pcm16_stereo_signal();
    let bytes = wav_file(1, 2, 48_000, 16, &pcm16_bytes(&pcm));
    let first = replay_wav(&bytes, TapSettings::default()).expect("the test WAV parses");
    let second = replay_wav(&bytes, TapSettings::default()).expect("the test WAV parses");
    assert_eq!(first.len(), 60);
    assert_eq!(
        first, second,
        "the same bytes twice must give identical TapFrame vectors"
    );

    // And a fresh tap fed the decoded samples directly reaches the same frames: no hidden
    // state between runs.
    let (rate, channels, decoded) = read_wav(&bytes).expect("the test WAV parses");
    let mut tap = Tap::new(rate as f64, TapSettings::default());
    let direct = tap.push_samples(&decoded, channels as usize);
    assert_eq!(first, direct);
}

#[test]
fn wav_reads_pcm16_mono() {
    let samples: [i16; 6] = [i16::MIN, -1, 0, 1, 16_384, i16::MAX];
    let bytes = wav_file(1, 1, 22_050, 16, &pcm16_bytes(&samples));
    let (rate, channels, decoded) = read_wav(&bytes).expect("PCM16 mono parses");
    assert_eq!(rate, 22_050);
    assert_eq!(channels, 1);
    let want: Vec<f32> = samples.iter().map(|&s| s as f32 / 32_768.0).collect();
    assert_eq!(decoded, want);
    assert_eq!(decoded[0], -1.0);
    assert_eq!(decoded[4], 0.5);
    assert_eq!(decoded[5], 32_767.0f32 / 32_768.0f32);
}

#[test]
fn wav_reads_pcm24_stereo() {
    // Interleaved L R L R: positive max, negative max, -1 LSB, +1 LSB.
    let samples: [i32; 4] = [8_388_607, -8_388_608, -1, 1];
    let bytes = wav_file(1, 2, 48_000, 24, &pcm24_bytes(&samples));
    let (rate, channels, decoded) = read_wav(&bytes).expect("PCM24 stereo parses");
    assert_eq!(rate, 48_000);
    assert_eq!(channels, 2);
    let want: Vec<f32> = samples.iter().map(|&s| s as f32 / 8_388_608.0).collect();
    assert_eq!(decoded, want);
    assert_eq!(decoded[1], -1.0);
    assert_eq!(decoded[2], -1.0f32 / 8_388_608.0f32);
}

#[test]
fn wav_reads_pcm32_mono() {
    let samples: [i32; 5] = [i32::MIN, -1, 0, 1, i32::MAX];
    let bytes = wav_file(1, 1, 96_000, 32, &pcm32_bytes(&samples));
    let (rate, channels, decoded) = read_wav(&bytes).expect("PCM32 mono parses");
    assert_eq!(rate, 96_000);
    assert_eq!(channels, 1);
    let want: Vec<f32> = samples
        .iter()
        .map(|&s| s as f32 / 2_147_483_648.0)
        .collect();
    assert_eq!(decoded, want);
    assert_eq!(decoded[0], -1.0);
    assert_eq!(decoded[2], 0.0);
}

#[test]
fn wav_reads_float32_stereo() {
    let samples: [f32; 4] = [0.5, -0.25, 0.0, -1.5];
    let bytes = wav_file(3, 2, 44_100, 32, &f32_bytes(&samples));
    let (rate, channels, decoded) = read_wav(&bytes).expect("IEEE float 32 stereo parses");
    assert_eq!(rate, 44_100);
    assert_eq!(channels, 2);
    assert_eq!(
        decoded,
        samples.to_vec(),
        "float samples pass through as-is"
    );
}

#[test]
fn wav_skips_an_odd_sized_chunk_between_fmt_and_data() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&0u32.to_le_bytes()); // the reader walks chunks, ignores the size
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(&fmt_chunk(1, 1, 48_000, 16));
    bytes.extend_from_slice(&chunk(b"LIST", &[1, 2, 3, 4, 5])); // odd size, padded to six bytes
    bytes.extend_from_slice(&chunk(b"data", &pcm16_bytes(&[16_384, -16_384])));
    let (rate, channels, decoded) = read_wav(&bytes).expect("an odd-sized LIST chunk is skipped");
    assert_eq!(rate, 48_000);
    assert_eq!(channels, 1);
    assert_eq!(decoded, vec![0.5, -0.5]);
}

#[test]
fn wav_rejects_bad_magic() {
    let mut bytes = wav_file(1, 1, 48_000, 16, &pcm16_bytes(&[0, 1]));
    bytes[0..4].copy_from_slice(b"RIFX");
    let err = read_wav(&bytes).expect_err("RIFX is not RIFF");
    assert!(
        err.contains("RIFF"),
        "the error should name the expected magic: {err}"
    );

    let mut bytes = wav_file(1, 1, 48_000, 16, &pcm16_bytes(&[0, 1]));
    bytes[8..12].copy_from_slice(b"AVI ");
    let err = read_wav(&bytes).expect_err("a non-WAVE RIFF form must be rejected");
    assert!(
        err.contains("WAVE"),
        "the error should name the WAVE form: {err}"
    );

    let err = read_wav(b"RIFF").expect_err("four bytes is not a WAV file");
    assert!(!err.is_empty());
}

#[test]
fn wav_rejects_truncated_data() {
    let bytes = wav_file(1, 1, 48_000, 16, &pcm16_bytes(&[1, 2, 3, 4]));
    let truncated = &bytes[..bytes.len() - 2];
    let err = read_wav(truncated).expect_err("a short data chunk must be an error");
    assert!(
        err.contains("truncated"),
        "the error should say the data chunk is truncated: {err}"
    );
}

#[test]
fn wav_rejects_unsupported_formats() {
    let pcm = pcm16_bytes(&[0i16, 0]);
    let cases: [(u16, u16, u32, u16); 5] = [
        (2, 1, 48_000, 16), // ADPCM
        (1, 1, 48_000, 8),  // 8-bit PCM
        (3, 1, 48_000, 64), // 64-bit float
        (1, 3, 48_000, 16), // three channels
        (1, 1, 0, 16),      // zero sample rate
    ];
    for (format, channels, rate, bits) in cases {
        let bytes = wav_file(format, channels, rate, bits, &pcm);
        let err =
            read_wav(&bytes).expect_err("a header outside the supported subset must be rejected");
        assert!(
            !err.is_empty(),
            "empty error message for tag {format} / {bits} bits"
        );
    }
}

// ---------------------------------------------------------------------------------------
// Determinism, tolerance and edge cases (s6-02)
// ---------------------------------------------------------------------------------------

#[test]
fn replay_is_bit_identical_across_chunking() {
    let settings = TapSettings::default();
    let mono = click_train(2.0);
    assert_eq!(mono.len(), 96_000, "2 s at 48 kHz");

    // Mono: the same PCM replayed twice and chunked two different ways.
    let mono_whole_a = run_mono(&mono, settings);
    let mono_whole_b = run_mono(&mono, settings);
    assert_eq!(mono_whole_a.len(), 120, "2 s at 60 fps is 120 frames");
    assert_frames_bit_identical(&mono_whole_a, &mono_whole_b, "mono replay twice");

    let mono_chunked_a = replay_in_chunks(&mono, 1, settings, &[337]);
    let mono_chunked_b = replay_in_chunks(&mono, 1, settings, &[1, 7, 799, 800, 1_234, 5, 4_096]);
    assert_frames_bit_identical(&mono_whole_a, &mono_chunked_a, "mono chunks of 337");
    assert_frames_bit_identical(
        &mono_whole_a,
        &mono_chunked_b,
        "mono irregular chunk boundaries",
    );

    // Stereo: interleaved L = click train, R = 220 Hz tone; whole vs chunked at group
    // boundaries (multiples of two samples).
    let right = sine(220.0, 0.4, 2.0);
    let mut stereo = Vec::with_capacity(mono.len() * 2);
    for i in 0..mono.len() {
        stereo.push(mono[i]);
        stereo.push(right[i]);
    }
    let mut stereo_tap_a = Tap::new(FS, settings);
    let stereo_whole_a = stereo_tap_a.push_samples(&stereo, 2);
    let mut stereo_tap_b = Tap::new(FS, settings);
    let stereo_whole_b = stereo_tap_b.push_samples(&stereo, 2);
    assert_eq!(stereo_whole_a.len(), 120, "2 s of stereo is 120 frames");
    assert_frames_bit_identical(&stereo_whole_a, &stereo_whole_b, "stereo replay twice");

    let stereo_chunked_a = replay_in_chunks(&stereo, 2, settings, &[666]);
    let stereo_chunked_b = replay_in_chunks(&stereo, 2, settings, &[4, 1_600, 2, 334, 800, 10]);
    assert_frames_bit_identical(&stereo_whole_a, &stereo_chunked_a, "stereo chunks of 666");
    assert_frames_bit_identical(
        &stereo_whole_a,
        &stereo_chunked_b,
        "stereo irregular group boundaries",
    );

    // The same WAV bytes replayed twice, and the decoded samples pushed whole vs chunked.
    let pcm = pcm16_stereo_signal();
    let bytes = wav_file(1, 2, 48_000, 16, &pcm16_bytes(&pcm));
    let wav_a = replay_wav(&bytes, settings).expect("the test WAV parses");
    let wav_b = replay_wav(&bytes, settings).expect("the test WAV parses");
    assert_eq!(wav_a.len(), 60, "1 s at 60 fps is 60 frames");
    assert_frames_bit_identical(&wav_a, &wav_b, "replay_wav twice");

    let (rate, channels, decoded) = read_wav(&bytes).expect("the test WAV parses");
    assert_eq!((rate, channels), (48_000, 2));
    let mut direct_tap = Tap::new(rate as f64, settings);
    let direct = direct_tap.push_samples(&decoded, channels as usize);
    assert_frames_bit_identical(&wav_a, &direct, "WAV replay vs one direct push");

    let mut chunked_tap = Tap::new(rate as f64, settings);
    let mut wav_chunked: Vec<TapFrame> = Vec::new();
    for piece in decoded.chunks(334) {
        wav_chunked.extend(chunked_tap.push_samples(piece, channels as usize));
    }
    assert_frames_bit_identical(&wav_a, &wav_chunked, "WAV replay vs chunked direct push");
}

#[test]
fn mono_and_stereo_of_the_same_signal_give_the_same_frames() {
    let settings = TapSettings::default();
    let mono = click_train(2.0);
    let mono_frames = run_mono(&mono, settings);

    // The same sample on both channels: (x + x) / 2 == x exactly in f64, so every frame must
    // be bit-identical to the mono run.
    let mut stereo = Vec::with_capacity(mono.len() * 2);
    for &sample in &mono {
        stereo.push(sample);
        stereo.push(sample);
    }
    let mut tap = Tap::new(FS, settings);
    let stereo_frames = tap.push_samples(&stereo, 2);

    assert_eq!(mono_frames.len(), 120);
    assert_eq!(stereo_frames.len(), 120);
    assert_frames_bit_identical(
        &mono_frames,
        &stereo_frames,
        "mono vs duplicated-channel stereo",
    );

    let stereo_chunked = replay_in_chunks(&stereo, 2, settings, &[4, 1_600, 2, 334]);
    assert_frames_bit_identical(
        &mono_frames,
        &stereo_chunked,
        "mono vs chunked duplicated-channel stereo",
    );

    let onsets = mono_frames.iter().filter(|f| f.onset).count();
    assert!(onsets >= 3, "the signal must exercise onsets, saw {onsets}");
    assert!(
        mono_frames.iter().any(|f| f.tempo_bpm.is_some()),
        "the click train must reach a tempo estimate"
    );
}

#[test]
fn click_onset_frame_is_the_containing_frame() {
    let settings = TapSettings::default();
    let frame_len = Tap::new(FS, settings).samples_per_frame();
    assert_eq!(frame_len, FRAME, "48 kHz / 60 fps is 800 samples per frame");

    // Clicks at known sample offsets inside frame 5 (including mid-frame offsets): the onset
    // lands on floor(offset / frame_len) — measured with a mirror of tap.rs.
    for offset in [4_000usize, 4_200, 4_400, 4_700] {
        let frames = run_mono(&click_at(1.0, offset), settings);
        let onsets: Vec<u64> = frames.iter().filter(|f| f.onset).map(|f| f.index).collect();
        let floor = (offset / frame_len) as u64;
        assert_eq!(
            onsets.len(),
            1,
            "one click at sample {offset} gives one onset"
        );
        assert_eq!(
            onsets[0], floor,
            "click at sample {offset} should onset on floor({offset} / {frame_len}) = {floor}"
        );
        assert!(
            onsets[0] == floor || onsets[0] == floor + 1,
            "onset frame {} is outside the documented +-1 frame tolerance",
            onsets[0]
        );
    }

    // The +1 case is real and deterministic: a click starting on the last sample of frame 5
    // (sample 4799) has only its zero-valued first sample in frame 5, so the flux peak is in
    // frame 6 and the onset lands on floor + 1.
    let frames = run_mono(&click_at(1.0, 4_799), settings);
    let onsets: Vec<u64> = frames.iter().filter(|f| f.onset).map(|f| f.index).collect();
    assert_eq!(
        onsets,
        vec![6],
        "a click on the last sample of frame 5 onsets on frame 6"
    );
    assert_eq!(
        onsets[0],
        (4_799 / frame_len) as u64 + 1,
        "the documented one-frame tolerance allows floor + 1"
    );

    // Tempo is exact for the clean 120 bpm click train (0.5 s = 30 whole frames).
    let train = run_mono(&click_train(8.0), settings);
    let bpm = train[90]
        .tempo_bpm
        .expect("tempo from the third onset at frame 90");
    assert_eq!(
        bpm, 120.0,
        "a clean 120 bpm click train estimates exactly 120.0 bpm"
    );
}

#[test]
fn edge_signals_replay_identically() {
    let settings = TapSettings::default();
    let irregular = [1usize, 333, 7, 1_599, 800, 2];
    let uniform = [337usize];

    let check = |signal: &[f32], name: &str| -> Vec<TapFrame> {
        let first = run_mono(signal, settings);
        let second = run_mono(signal, settings);
        let chunk_a = replay_in_chunks(signal, 1, settings, &uniform);
        let chunk_b = replay_in_chunks(signal, 1, settings, &irregular);
        assert_frames_bit_identical(&first, &second, name);
        assert_frames_bit_identical(&first, &chunk_a, name);
        assert_frames_bit_identical(&first, &chunk_b, name);
        first
    };

    // Silence at the head and tail around a click (the click also starts mid-frame, at
    // sample 2000 = frame 2 + 400).
    let mut head_tail = vec![0.0f32; 2_000];
    head_tail.extend_from_slice(&click());
    head_tail.extend(std::iter::repeat(0.0f32).take(3_000));
    let frames = check(&head_tail, "silence head/tail around a click");
    assert_eq!(frames.len(), 7, "5720 samples emit 7 whole frames");
    assert_eq!(
        frames.iter().filter(|f| f.onset).count(),
        1,
        "the click at sample 2000 onsets once"
    );
    assert_eq!(
        frames.iter().find(|f| f.onset).map(|f| f.index),
        Some(2),
        "click at sample 2000 (frame 2 + 400) onsets on frame 2"
    );

    // A tone that starts mid-frame (sample 1234 = frame 1 + 434): leading silence then an
    // attack inside an open frame.
    let tone = sine(330.0, 0.5, 0.5);
    let mut mid_frame = vec![0.0f32; 1_234];
    mid_frame.extend_from_slice(&tone);
    let frames = check(&mid_frame, "tone starting mid-frame");
    assert_eq!(frames.len(), 31, "25234 samples emit 31 whole frames");
    assert_eq!(frames[0].level, 0.0, "frame 0 is entirely leading silence");
    assert!(!frames[0].onset, "the leading silence must not onset");
    assert!(
        frames[1].level > 0.0,
        "frame 1 contains the mid-frame attack, level {}",
        frames[1].level
    );

    // A click exactly on a frame boundary (sample 4000 = frame 5).
    let boundary = check(&click_at(1.0, 4_000), "click on a frame boundary");
    assert_eq!(
        boundary.iter().find(|f| f.onset).map(|f| f.index),
        Some(5),
        "a click at sample 4000 onsets on frame 5"
    );
}

#[test]
fn non_finite_samples_are_sanitised_without_poisoning() {
    let settings = TapSettings::default();
    let clean = click_train(2.0);

    // Mono: NaN / +inf / -inf in silence must become 0.0, so the frames stay bit-identical
    // to the clean signal and every feature stays finite.
    let mut dirty = clean.clone();
    dirty[2_000] = f32::NAN;
    dirty[10_000] = f32::INFINITY;
    dirty[23_999] = f32::NEG_INFINITY;

    let clean_frames = run_mono(&clean, settings);
    let dirty_frames = run_mono(&dirty, settings);
    let dirty_again = run_mono(&dirty, settings);
    assert_frames_bit_identical(&dirty_frames, &dirty_again, "non-finite replay twice");
    assert_frames_bit_identical(
        &dirty_frames,
        &clean_frames,
        "non-finite samples in silence equal 0.0",
    );
    assert_frames_bit_identical(
        &dirty_frames,
        &replay_in_chunks(&dirty, 1, settings, &[7, 333, 1]),
        "non-finite chunked",
    );
    assert_frames_finite(&dirty_frames, "non-finite mono");
    assert!(
        dirty_frames.iter().filter(|f| f.onset).count() >= 3,
        "onsets after the non-finite samples must still fire"
    );

    // A non-finite sample inside a click is one zeroed mono sample: identical to the same
    // signal with that sample replaced by 0.0.
    let mut dirty_click = clean.clone();
    dirty_click[24_100] = f32::NAN;
    let mut zeroed_click = clean.clone();
    zeroed_click[24_100] = 0.0;
    assert_frames_bit_identical(
        &run_mono(&dirty_click, settings),
        &run_mono(&zeroed_click, settings),
        "NaN inside a click equals a zeroed sample",
    );

    // Stereo: a NaN / inf in either channel makes the mono mix non-finite, which becomes 0.0.
    let mut stereo_dirty = Vec::with_capacity(clean.len() * 2);
    let mut stereo_zeroed = Vec::with_capacity(clean.len() * 2);
    for (i, &sample) in clean.iter().enumerate() {
        match i {
            1_000 => {
                stereo_dirty.push(f32::NAN);
                stereo_dirty.push(f32::NAN);
                stereo_zeroed.push(0.0);
                stereo_zeroed.push(0.0);
            }
            5_000 => {
                stereo_dirty.push(f32::INFINITY);
                stereo_dirty.push(0.0);
                stereo_zeroed.push(0.0);
                stereo_zeroed.push(0.0);
            }
            6_000 => {
                stereo_dirty.push(0.0);
                stereo_dirty.push(f32::NEG_INFINITY);
                stereo_zeroed.push(0.0);
                stereo_zeroed.push(0.0);
            }
            24_100 => {
                stereo_dirty.push(f32::NAN);
                stereo_dirty.push(0.25);
                stereo_zeroed.push(0.0);
                stereo_zeroed.push(0.0);
            }
            _ => {
                stereo_dirty.push(sample);
                stereo_dirty.push(sample);
                stereo_zeroed.push(sample);
                stereo_zeroed.push(sample);
            }
        }
    }
    let mut dirty_tap = Tap::new(FS, settings);
    let dirty_stereo_frames = dirty_tap.push_samples(&stereo_dirty, 2);
    let mut zeroed_tap = Tap::new(FS, settings);
    let zeroed_stereo_frames = zeroed_tap.push_samples(&stereo_zeroed, 2);
    assert_frames_bit_identical(
        &dirty_stereo_frames,
        &zeroed_stereo_frames,
        "non-finite stereo mix equals zeroed groups",
    );
    let mut dirty_tap_again = Tap::new(FS, settings);
    assert_frames_bit_identical(
        &dirty_stereo_frames,
        &dirty_tap_again.push_samples(&stereo_dirty, 2),
        "non-finite stereo replay twice",
    );
    assert_frames_finite(&dirty_stereo_frames, "non-finite stereo");
}

#[test]
fn indices_and_sanitised_settings_are_deterministic() {
    // Bad settings: 0 frame rate, negative cutoffs, onset_ratio <= 0, negative tempo bounds
    // and window_frames == 0. Tap::new must sanitise them the same way every time.
    let bad = TapSettings {
        frame_rate: 0.0,
        sample_rate: 0.0,
        band_edges_hz: [0.0, -100.0, -50.0, 20_000.0],
        onset_ratio: 0.0,
        tempo_min_bpm: -1.0,
        tempo_max_bpm: -5.0,
        window_frames: 0,
    };
    let tap_a = Tap::new(FS, bad);
    let tap_b = Tap::new(FS, bad);
    assert_eq!(tap_a.sample_rate(), tap_b.sample_rate());
    assert_eq!(tap_a.samples_per_frame(), tap_b.samples_per_frame());
    assert_eq!(tap_a.band_cutoffs_hz(), tap_b.band_cutoffs_hz());
    assert_eq!(tap_a.onset_ratio(), tap_b.onset_ratio());
    assert_eq!(tap_a.sample_rate(), 48_000.0);
    assert_eq!(tap_a.samples_per_frame(), FRAME, "0 frame_rate -> 60 fps");
    assert_eq!(
        tap_a.band_cutoffs_hz(),
        (DEFAULT_BAND_EDGES_HZ[1], DEFAULT_BAND_EDGES_HZ[2]),
        "negative cutoffs -> 300 / 1500 Hz"
    );
    assert_eq!(tap_a.onset_ratio(), 1.8, "onset_ratio == 0 -> 1.8");

    let negative_ratio = TapSettings {
        onset_ratio: -3.0,
        ..bad
    };
    assert_eq!(
        Tap::new(FS, negative_ratio).onset_ratio(),
        1.8,
        "onset_ratio < 0 -> 1.8"
    );

    let mono = click_train(2.0);
    let bad_frames_a = run_mono(&mono, bad);
    let bad_frames_b = run_mono(&mono, bad);
    assert_eq!(bad_frames_a.len(), 120);
    assert_frames_bit_identical(
        &bad_frames_a,
        &bad_frames_b,
        "sanitised settings replay twice",
    );

    // TapFrame.index is a monotone 0..n counter on every replay path, and the same signal
    // gives the same frames through each path.
    let mono_whole = run_mono(&mono, TapSettings::default());
    let mono_chunked = replay_in_chunks(&mono, 1, TapSettings::default(), &[13, 400, 1]);
    let mut stereo = Vec::with_capacity(mono.len() * 2);
    for &sample in &mono {
        stereo.push(sample);
        stereo.push(sample);
    }
    let mut stereo_tap = Tap::new(FS, TapSettings::default());
    let stereo_whole = stereo_tap.push_samples(&stereo, 2);
    let stereo_chunked = replay_in_chunks(&stereo, 2, TapSettings::default(), &[26, 800, 2]);

    let wav_bytes = wav_file(3, 1, 48_000, 32, &f32_bytes(&mono));
    let wav_frames =
        replay_wav(&wav_bytes, TapSettings::default()).expect("float32 mono WAV replays");

    for (name, frames) in [
        ("mono whole", &mono_whole),
        ("mono chunked", &mono_chunked),
        ("stereo whole", &stereo_whole),
        ("stereo chunked", &stereo_chunked),
        ("wav replay", &wav_frames),
    ] {
        assert_eq!(frames.len(), 120, "{name}: 2 s at 60 fps is 120 frames");
        let indices: Vec<u64> = frames.iter().map(|f| f.index).collect();
        let want: Vec<u64> = (0..frames.len() as u64).collect();
        assert_eq!(indices, want, "{name}: indices are monotone 0..n");
    }
    assert_frames_bit_identical(&mono_whole, &mono_chunked, "mono whole vs chunked");
    assert_frames_bit_identical(&mono_whole, &stereo_whole, "mono vs stereo");
    assert_frames_bit_identical(&mono_whole, &stereo_chunked, "mono vs chunked stereo");
    assert_frames_bit_identical(&mono_whole, &wav_frames, "mono vs float32 WAV replay");
}

// ---------------------------------------------------------------------------------------
// Audio trigger bridge: TapFrame -> AudioEvent (s6-03)
// ---------------------------------------------------------------------------------------

/// Hand-built [`TapFrame`] fixture. The tap clamps `level` and the three bands to `0..1`
/// and `flux` to `0..3`; a fixture names the features directly (`peak` mirrors `level`, no
/// tempo or phase). The per-band fluxes default to `0.0` so a fixture that only names the
/// full-band flux keeps the band-scoped onset readings silent.
fn tap_frame(
    index: u64,
    level: f64,
    low: f64,
    mid: f64,
    high: f64,
    flux: f64,
    onset: bool,
) -> TapFrame {
    tap_frame_bands(index, level, low, mid, high, flux, 0.0, 0.0, 0.0, onset)
}

/// [`tap_frame`] naming the three per-band flux values explicitly.
#[allow(clippy::too_many_arguments)]
fn tap_frame_bands(
    index: u64,
    level: f64,
    low: f64,
    mid: f64,
    high: f64,
    flux: f64,
    low_flux: f64,
    mid_flux: f64,
    high_flux: f64,
    onset: bool,
) -> TapFrame {
    TapFrame {
        index,
        level,
        peak: level,
        low,
        mid,
        high,
        flux,
        low_flux,
        mid_flux,
        high_flux,
        onset,
        tempo_bpm: None,
        phase_01: 0.0,
    }
}

/// The four level values of one frame's events in emission order: full band, low, mid,
/// high.
fn level_values(events: &[AudioEvent]) -> [f64; 4] {
    assert_eq!(
        events.len(),
        8,
        "one frame emits four onset plus four level events"
    );
    [
        events[1].value,
        events[2].value,
        events[3].value,
        events[4].value,
    ]
}

/// A project carrying `scenes = ["intro"]` and the given trigger rows: all a
/// [`TriggerEngine`] reads (`Project::new` needs no oscillation for the trigger table).
fn audio_project(triggers: Vec<Trigger>) -> Project {
    let mut project = Project::new("bridge-test");
    project.scenes = vec![Scene::new("intro")];
    project.triggers = triggers;
    project
}

#[test]
fn bridge_emits_eight_events_per_frame_in_order() {
    // Real tap frames: a 120 bpm click train (onsets and attacks) and a steady 440 Hz tone.
    let click_frames = run_mono(&click_train(1.0), TapSettings::default());
    let tone_frames = run_mono(&sine(440.0, 1.0, 1.0), TapSettings::default());
    assert_eq!(click_frames.len(), 60, "1 s at 60 fps is 60 frames");
    assert_eq!(tone_frames.len(), 60);

    let want_shape = [
        (AudioKind::Onset, None),
        (AudioKind::Level, None),
        (AudioKind::Level, Some(AudioBand::Low)),
        (AudioKind::Level, Some(AudioBand::Mid)),
        (AudioKind::Level, Some(AudioBand::High)),
        (AudioKind::Onset, Some(AudioBand::Low)),
        (AudioKind::Onset, Some(AudioBand::Mid)),
        (AudioKind::Onset, Some(AudioBand::High)),
    ];

    let mut bridge = AudioBridge::new(BridgeSettings::default());
    // A second bridge fed the same frames must give the identical event sequence.
    let mut twin = AudioBridge::new(BridgeSettings::default());
    for frame in click_frames.iter().chain(tone_frames.iter()) {
        let events = bridge.events(frame);
        assert_eq!(
            events.len(),
            8,
            "frame {}: eight events per frame",
            frame.index
        );
        let shape: Vec<(AudioKind, Option<AudioBand>)> = events
            .iter()
            .map(|event| (event.kind, event.band))
            .collect();
        assert_eq!(
            shape.as_slice(),
            want_shape.as_slice(),
            "frame {}: full onset, four levels, then the three band onsets in that order",
            frame.index
        );

        let want = [
            AudioEvent {
                kind: AudioKind::Onset,
                band: None,
                value: frame.flux.clamp(0.0, 1.0),
            },
            AudioEvent {
                kind: AudioKind::Level,
                band: None,
                value: frame.level,
            },
            AudioEvent {
                kind: AudioKind::Level,
                band: Some(AudioBand::Low),
                value: frame.low,
            },
            AudioEvent {
                kind: AudioKind::Level,
                band: Some(AudioBand::Mid),
                value: frame.mid,
            },
            AudioEvent {
                kind: AudioKind::Level,
                band: Some(AudioBand::High),
                value: frame.high,
            },
            AudioEvent {
                kind: AudioKind::Onset,
                band: Some(AudioBand::Low),
                value: frame.low_flux.clamp(0.0, 1.0),
            },
            AudioEvent {
                kind: AudioKind::Onset,
                band: Some(AudioBand::Mid),
                value: frame.mid_flux.clamp(0.0, 1.0),
            },
            AudioEvent {
                kind: AudioKind::Onset,
                band: Some(AudioBand::High),
                value: frame.high_flux.clamp(0.0, 1.0),
            },
        ];
        assert_eq!(
            events.as_slice(),
            want.as_slice(),
            "frame {}: event values",
            frame.index
        );

        let again = twin.events(frame);
        assert_eq!(
            events, again,
            "frame {}: deterministic on a twin bridge",
            frame.index
        );
    }

    // The fixture is not vacuous: the click train has an onset and non-zero level.
    assert!(
        click_frames.iter().any(|frame| frame.onset),
        "the click train must produce an onset"
    );
    assert!(
        click_frames.iter().any(|frame| frame.level > 0.0),
        "the click train must carry level"
    );
}

#[test]
fn onset_event_carries_the_flux_and_no_band() {
    // A real tap onset: the click at sample 4000 (frame 5) is the tap's onset frame.
    let frames = run_mono(&click_at(1.0, 4_000), TapSettings::default());
    let onset_frame = frames
        .iter()
        .find(|frame| frame.onset)
        .expect("the click at sample 4000 onsets on frame 5");
    assert_eq!(onset_frame.index, 5);

    let mut bridge = AudioBridge::new(BridgeSettings::default());
    let events = bridge.events(onset_frame);
    let onset = events[0];
    assert_eq!(onset.kind, AudioKind::Onset);
    assert_eq!(onset.band, None, "the tap's flux is full-band: no band");
    assert_eq!(onset.value, onset_frame.flux.clamp(0.0, 1.0));
    assert!(onset.value > 0.0, "the onset frame carries non-zero flux");
    assert_ne!(
        onset.value, onset_frame.level,
        "the onset value is the flux, not the frame level"
    );

    // Flux is 0..=3 in the tap; the onset event clamps it to 0..=1.
    let mut bridge = AudioBridge::new(BridgeSettings::default());
    let hot = bridge.events(&tap_frame(0, 0.5, 0.2, 0.2, 0.2, 1.75, true));
    assert_eq!(hot[0].value, 1.0, "flux 1.75 clamps to 1.0");
    let mut bridge = AudioBridge::new(BridgeSettings::default());
    let negative = bridge.events(&tap_frame(0, 0.5, 0.2, 0.2, 0.2, -0.25, false));
    assert_eq!(negative[0].value, 0.0, "negative flux clamps to 0.0");

    // Hysteresis never touches the onset: with a 0.5 dead-band the second frame's flux
    // 0.25 is reported as 0.25, not held at the previous 0.2.
    let mut bridge = AudioBridge::new(BridgeSettings { hysteresis: 0.5 });
    let first = bridge.events(&tap_frame(0, 0.5, 0.5, 0.5, 0.5, 0.2, false));
    let second = bridge.events(&tap_frame(1, 0.5, 0.5, 0.5, 0.5, 0.25, true));
    assert_eq!(first[0].value, 0.2);
    assert_eq!(second[0].value, 0.25, "onset passes through unmodified");
}

#[test]
fn level_events_cover_full_band_and_the_three_bands() {
    // Distinct values so a swapped channel would show: full 0.8, low 0.3, mid 0.15, high
    // 0.05.
    let frame = tap_frame(0, 0.8, 0.3, 0.15, 0.05, 0.4, false);
    let mut bridge = AudioBridge::new(BridgeSettings::default());
    let events = bridge.events(&frame);
    assert_eq!(
        level_values(&events),
        [0.8, 0.3, 0.15, 0.05],
        "level order is full, low, mid, high"
    );
    assert_eq!(events[1].band, None, "full band is the absent band");
    assert_eq!(events[2].band, Some(AudioBand::Low));
    assert_eq!(events[3].band, Some(AudioBand::Mid));
    assert_eq!(events[4].band, Some(AudioBand::High));
    for event in &events[1..=4] {
        assert_eq!(event.kind, AudioKind::Level);
    }
    assert_eq!(events[1].value, frame.level, "full band is frame.level");
    assert_eq!(events[2].value, frame.low, "low band is frame.low");
    assert_eq!(events[3].value, frame.mid, "mid band is frame.mid");
    assert_eq!(events[4].value, frame.high, "high band is frame.high");

    // Real tap bands land on their own events: the default cutoffs are 300 / 1500 Hz, so a
    // 60 Hz tone dominates Some(Low) and a 6 kHz tone dominates Some(High).
    let low_frames = run_mono(&sine(60.0, 1.0, 1.0), TapSettings::default());
    let low_frame = low_frames.last().expect("1 s gives 60 frames");
    let mut bridge = AudioBridge::new(BridgeSettings::default());
    let low_events = bridge.events(low_frame);
    assert_eq!(low_events[2].value, low_frame.low);
    assert!(
        low_events[2].value > low_events[3].value && low_events[2].value > low_events[4].value,
        "60 Hz: low {} must dominate mid {} and high {}",
        low_events[2].value,
        low_events[3].value,
        low_events[4].value
    );

    let high_frames = run_mono(&sine(6_000.0, 1.0, 1.0), TapSettings::default());
    let high_frame = high_frames.last().expect("1 s gives 60 frames");
    let mut bridge = AudioBridge::new(BridgeSettings::default());
    let high_events = bridge.events(high_frame);
    assert_eq!(high_events[4].value, high_frame.high);
    assert!(
        high_events[4].value > high_events[2].value && high_events[4].value > high_events[3].value,
        "6 kHz: high {} must dominate mid {} and low {}",
        high_events[4].value,
        high_events[3].value,
        high_events[2].value
    );
}

#[test]
fn hysteresis_holds_the_previous_value_within_the_band() {
    let mut bridge = AudioBridge::new(BridgeSettings { hysteresis: 0.05 });

    // 0.5 sets the reference on all four level channels.
    let first = bridge.events(&tap_frame(0, 0.5, 0.5, 0.5, 0.5, 0.0, false));
    assert_eq!(level_values(&first), [0.5, 0.5, 0.5, 0.5]);

    // 0.52 is 0.02 from 0.5: below the 0.05 dead-band -> the last emitted value (0.5) is
    // reported instead of the new reading.
    let second = bridge.events(&tap_frame(1, 0.52, 0.52, 0.52, 0.52, 0.0, false));
    assert_eq!(
        level_values(&second),
        [0.5, 0.5, 0.5, 0.5],
        "within the dead-band: still 0.5"
    );

    // 0.7 is 0.2 from the last emitted 0.5: at or above the dead-band -> passes and becomes
    // the new reference.
    let third = bridge.events(&tap_frame(2, 0.7, 0.7, 0.7, 0.7, 0.0, false));
    assert_eq!(
        level_values(&third),
        [0.7, 0.7, 0.7, 0.7],
        "a jump to 0.7 passes"
    );

    // The dead-band is absolute: a fall to 0.55 (0.15 from 0.7) passes, and 0.52 (0.03
    // from 0.55) is held at 0.55.
    let fourth = bridge.events(&tap_frame(3, 0.55, 0.55, 0.55, 0.55, 0.0, false));
    assert_eq!(level_values(&fourth), [0.55, 0.55, 0.55, 0.55]);
    let fifth = bridge.events(&tap_frame(4, 0.52, 0.52, 0.52, 0.52, 0.0, false));
    assert_eq!(
        level_values(&fifth),
        [0.55, 0.55, 0.55, 0.55],
        "a fall inside the dead-band is held too"
    );

    // Each band slot keeps its own reference (same 0.05 dead-band): from (0.5, 0.2, 0.1,
    // 0.0) a next frame of (0.52, 0.24, 0.16, 0.01) holds full (0.02), low (0.04) and high
    // (0.01), but passes mid (0.06).
    let mut bridge = AudioBridge::new(BridgeSettings { hysteresis: 0.05 });
    let base = bridge.events(&tap_frame(0, 0.50, 0.20, 0.10, 0.00, 0.0, false));
    assert_eq!(level_values(&base), [0.50, 0.20, 0.10, 0.00]);
    let next = bridge.events(&tap_frame(1, 0.52, 0.24, 0.16, 0.01, 0.0, false));
    assert_eq!(
        level_values(&next),
        [0.50, 0.20, 0.16, 0.00],
        "full, low and high hold; mid passes on its own slot"
    );
}

#[test]
fn reset_clears_the_hysteresis_state() {
    let mut bridge = AudioBridge::new(BridgeSettings { hysteresis: 0.05 });
    let first = bridge.events(&tap_frame(0, 0.5, 0.5, 0.5, 0.5, 0.0, false));
    assert_eq!(level_values(&first), [0.5, 0.5, 0.5, 0.5]);
    let held = bridge.events(&tap_frame(1, 0.52, 0.52, 0.52, 0.52, 0.0, false));
    assert_eq!(
        level_values(&held),
        [0.5, 0.5, 0.5, 0.5],
        "0.52 is held before the reset"
    );

    bridge.reset();

    // After the reset there is no previous value: 0.52 passes straight through.
    let after = bridge.events(&tap_frame(2, 0.52, 0.52, 0.52, 0.52, 0.0, false));
    assert_eq!(
        level_values(&after),
        [0.52, 0.52, 0.52, 0.52],
        "the reset drops the held 0.5"
    );
    // The settings survive the reset: 0.53 is 0.01 from the new reference 0.52 and is held
    // again.
    let next = bridge.events(&tap_frame(3, 0.53, 0.53, 0.53, 0.53, 0.0, false));
    assert_eq!(
        level_values(&next),
        [0.52, 0.52, 0.52, 0.52],
        "hysteresis still applies after the reset"
    );

    // reset() is idempotent and safe before any frame; the next reading always passes.
    bridge.reset();
    bridge.reset();
    let once_more = bridge.events(&tap_frame(4, 0.10, 0.10, 0.10, 0.10, 0.0, false));
    assert_eq!(level_values(&once_more), [0.10, 0.10, 0.10, 0.10]);
}

#[test]
fn bridge_feeds_a_trigger_engine_row() {
    // The onset row of the brief through the schema types: `AudioTrigger { kind: onset,
    // band: None, threshold: 0.3 }` -> scene "intro", plus a full-band level row to show
    // the level events drive the engine too. (The wire form is flat:
    // {"on":{"audio":{"kind":"onset","threshold":0.3}},"action":"scene","scene":"intro"}.)
    let project = audio_project(vec![
        Trigger::new(
            TriggerOn::Audio(AudioTrigger {
                kind: AudioKind::Onset,
                band: None,
                threshold: 0.3,
            }),
            TriggerAction::Scene("intro".into()),
        ),
        Trigger::new(
            TriggerOn::Audio(AudioTrigger {
                kind: AudioKind::Level,
                band: None,
                threshold: 0.5,
            }),
            TriggerAction::Hold,
        ),
    ]);
    let mut engine = TriggerEngine::new(&project);
    let mut bridge = AudioBridge::new(BridgeSettings::default());

    // An onset frame: flux 0.6 clears the 0.3 onset threshold (the tap's click lands at
    // flux ~0.30, too near 0.3 for a robust fixture) and level 0.8 crosses the 0.5 gate.
    let loud = tap_frame(5, 0.8, 0.4, 0.3, 0.2, 0.6, true);
    let events = bridge.events(&loud);
    assert_eq!(events.len(), 8);
    let fires: Vec<_> = events
        .iter()
        .filter_map(|event| engine.on_audio(*event, Quantise::NextBar))
        .collect();
    assert_eq!(
        fires.len(),
        2,
        "the onset row and the full-band level row fire once each"
    );
    assert_eq!(fires[0].row, 0);
    assert_eq!(fires[0].action, TriggerAction::Scene("intro".into()));
    assert_eq!(
        fires[0].quantise,
        Quantise::NextBar,
        "a scene row defaults to NextBar"
    );
    assert_eq!(fires[0].source, Some(0.6), "the source is the onset flux");
    assert_eq!(fires[1].row, 1);
    assert_eq!(fires[1].action, TriggerAction::Hold);
    assert_eq!(
        fires[1].source,
        Some(0.8),
        "the source is the full-band level"
    );

    // The control log names the audio source, the full-band onset address and the scene.
    let first = engine.log().first().expect("the onset fire is logged");
    assert_eq!(first.source, "audio");
    assert_eq!(first.address, "onset/full");
    assert_eq!(first.action, "scene");
    assert_eq!(first.target.as_deref(), Some("intro"));
    assert_eq!(first.value, Some(0.6));

    // A silent frame: flux 0 < 0.3 and level 0 < 0.5 -> nothing fires.
    let silent = tap_frame(6, 0.0, 0.0, 0.0, 0.0, 0.0, false);
    let quiet_events = bridge.events(&silent);
    assert_eq!(quiet_events.len(), 8);
    for event in &quiet_events {
        assert!(
            engine.on_audio(*event, Quantise::NextBar).is_none(),
            "the silent frame event {event:?} must not fire"
        );
    }
    assert_eq!(
        engine.log().len(),
        2,
        "the silent frame adds no control-log line"
    );
}

#[test]
fn band_scoped_onset_rows_fire_from_their_own_band_flux() {
    // One onset row scoped to each band plus the full-band row. The engine matches `kind`
    // and `band` by equality, so a reading with band Some(Low) reaches only the low row
    // (and the full-band row sees only the band None reading).
    let rows = [
        (Some(AudioBand::Low), 0usize),
        (Some(AudioBand::Mid), 1),
        (Some(AudioBand::High), 2),
        (None, 3),
    ];
    let project = audio_project(
        rows.iter()
            .map(|&(band, _)| {
                Trigger::new(
                    TriggerOn::Audio(AudioTrigger {
                        kind: AudioKind::Onset,
                        band,
                        threshold: 0.05,
                    }),
                    TriggerAction::Next,
                )
            })
            .collect(),
    );
    let mut bridge = AudioBridge::new(BridgeSettings::default());

    // A low-band-only attack: low_flux 0.4, mid/high 0, full-band flux 0.4.
    let low_hit = tap_frame_bands(0, 0.6, 0.5, 0.05, 0.05, 0.4, 0.4, 0.0, 0.0, true);
    let low_events = bridge.events(&low_hit);
    let mut engine = TriggerEngine::new(&project);
    let fired: Vec<usize> = low_events
        .iter()
        .filter_map(|event| engine.on_audio(*event, Quantise::NextBar))
        .map(|fire| fire.row)
        .collect();
    assert_eq!(
        fired,
        vec![3, 0],
        "a low-band onset fires the full-band row (full-band event first) and the low row only"
    );
    let addresses: Vec<&str> = engine.log().iter().map(|e| e.address.as_str()).collect();
    assert_eq!(addresses, ["onset/full", "onset/low"]);
    assert_eq!(
        engine.log()[1].value,
        Some(0.4),
        "the band row's source is the low-band flux"
    );

    // A mid/high attack fires only those band rows and the full-band row.
    let high_hit = tap_frame_bands(1, 0.6, 0.05, 0.05, 0.5, 0.3, 0.0, 0.0, 0.3, true);
    let high_events = bridge.events(&high_hit);
    let fired: Vec<usize> = high_events
        .iter()
        .filter_map(|event| engine.on_audio(*event, Quantise::NextBar))
        .map(|fire| fire.row)
        .collect();
    assert_eq!(
        fired,
        vec![3, 2],
        "a high-band onset fires the full-band row and the high row only"
    );

    // A real tap's per-band fluxes carry the band split: a 2 kHz click lands in the high
    // band, so its band-scoped high row fires from the real stream (and a low-scoped row
    // set to the same threshold stays quiet on that frame).
    let frames = run_mono(&click_at(1.0, 4_000), TapSettings::default());
    let onset_frame = frames
        .iter()
        .find(|frame| frame.onset)
        .expect("the click at sample 4000 onsets on frame 5");
    assert_eq!(onset_frame.index, 5);
    assert!(
        (onset_frame.low_flux + onset_frame.mid_flux + onset_frame.high_flux) == onset_frame.flux,
        "the full-band flux is the sum of the three band fluxes"
    );
    assert!(
        onset_frame.high_flux > 0.05 && onset_frame.high_flux > onset_frame.low_flux,
        "a 2 kHz click is a high-band attack: high {} low {} mid {}",
        onset_frame.high_flux,
        onset_frame.low_flux,
        onset_frame.mid_flux
    );
    let mut bridge = AudioBridge::new(BridgeSettings::default());
    let events = bridge.events(onset_frame);
    let mut engine = TriggerEngine::new(&project);
    let fired: Vec<usize> = events
        .iter()
        .filter_map(|event| engine.on_audio(*event, Quantise::NextBar))
        .map(|fire| fire.row)
        .collect();
    assert!(
        fired.contains(&2) && fired.contains(&3),
        "the real click fires the high-band row and the full-band row: {fired:?}"
    );
    assert!(
        !fired.contains(&0),
        "the low-band row stays quiet on a high-band click: {fired:?}"
    );

    // The full-band row keeps the sum as its source (clamped to 0..1).
    let full = engine
        .log()
        .iter()
        .find(|line| line.address == "onset/full")
        .expect("the full-band row fired");
    assert_eq!(full.value, Some(onset_frame.flux.clamp(0.0, 1.0)));
}

#[test]
fn bridge_sanitises_the_hysteresis_setting() {
    // NaN, negative, zero and infinite hysteresis all mean "no dead-band": 0.52 passes
    // straight after 0.5.
    for hysteresis in [f64::NAN, -0.5, 0.0, f64::INFINITY] {
        let mut bridge = AudioBridge::new(BridgeSettings { hysteresis });
        assert_eq!(
            bridge.hysteresis(),
            0.0,
            "hysteresis {hysteresis} must sanitise to 0.0"
        );
        let _ = bridge.events(&tap_frame(0, 0.5, 0.5, 0.5, 0.5, 0.0, false));
        let next = bridge.events(&tap_frame(1, 0.52, 0.52, 0.52, 0.52, 0.0, false));
        assert_eq!(
            level_values(&next),
            [0.52, 0.52, 0.52, 0.52],
            "hysteresis {hysteresis}: no dead-band"
        );
    }

    // Above 1.0 clamps to 1.0 (the largest possible level step): every reading within 1.0
    // of the last is held, a drop to 0.0 included.
    let mut bridge = AudioBridge::new(BridgeSettings { hysteresis: 7.0 });
    assert_eq!(bridge.hysteresis(), 1.0);
    let _ = bridge.events(&tap_frame(0, 0.8, 0.8, 0.8, 0.8, 0.0, false));
    let next = bridge.events(&tap_frame(1, 0.0, 0.0, 0.0, 0.0, 0.0, false));
    assert_eq!(
        level_values(&next),
        [0.8, 0.8, 0.8, 0.8],
        "a fall of 0.8 is inside the clamped 1.0 dead-band"
    );
}

#[test]
fn non_finite_readings_pass_through_without_moving_the_dead_band() {
    let mut bridge = AudioBridge::new(BridgeSettings { hysteresis: 0.05 });
    let _ = bridge.events(&tap_frame(0, 0.5, 0.5, 0.5, 0.5, 0.0, false));

    // A NaN level reading is reported unchanged for the engine to ignore and does not
    // replace the 0.5 reference.
    let dirty = bridge.events(&tap_frame(
        1,
        f64::NAN,
        f64::NAN,
        f64::NAN,
        f64::NAN,
        0.0,
        false,
    ));
    for event in &dirty[1..=4] {
        assert!(
            event.value.is_nan(),
            "a non-finite level passes through: {event:?}"
        );
    }

    // The reference is still 0.5: 0.52 is held, 0.7 passes.
    let held = bridge.events(&tap_frame(2, 0.52, 0.52, 0.52, 0.52, 0.0, false));
    assert_eq!(
        level_values(&held),
        [0.5, 0.5, 0.5, 0.5],
        "the dead-band reference survived the NaN frame"
    );
    let passed = bridge.events(&tap_frame(3, 0.7, 0.7, 0.7, 0.7, 0.0, false));
    assert_eq!(level_values(&passed), [0.7, 0.7, 0.7, 0.7]);
}
