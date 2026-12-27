//! WAV I/O: 24-bit PCM stereo at `fs`, interleaved L = X, R = Y.
//!
//! The module is frozen API surface for `cli-render` / `cli-sim`; until
//! those call in, nothing in the binary references these functions, so the
//! dead-code lint is noise for this file only. Keep the allow scoped here.
#![allow(dead_code)]

use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use owb_core::frame::Frame;
use std::io;
use std::path::Path;

/// Full-scale magnitude of a 24-bit signed sample (`2^23`).
///
/// Normalised `f32` in `[-1, 1]` maps to `[-2^23, 2^23 - 1]`, the usual audio
/// convention: exact at negative full scale, one LSB short at `+1.0`.
const FULL_SCALE_24: f32 = 8_388_608.0;
/// Largest positive 24-bit sample (`2^23 - 1`).
const I24_MAX: i32 = 8_388_607;
/// Most negative 24-bit sample (`-2^23`).
const I24_MIN: i32 = -8_388_608;

/// Map a hound error onto `io::Error` so the public surface stays `io::Result`.
///
/// Underlying I/O failures pass through untouched; format/range problems become
/// `InvalidData` (never a panic).
fn to_io(err: hound::Error) -> io::Error {
    match err {
        hound::Error::IoError(e) => e,
        other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
    }
}

/// Quantise a normalised sample to 24-bit two's complement.
///
/// Clamped to `[-1, 1]` and rounded to nearest; NaN maps to silence (0) and
/// infinities saturate, so degenerate input can never panic or overflow.
#[inline]
fn f32_to_i24(v: f32) -> i32 {
    if v.is_nan() {
        return 0;
    }
    // NaN is gone, so `clamp` cannot hand back NaN; infinities saturate.
    let q = (v.clamp(-1.0, 1.0) * FULL_SCALE_24).round();
    if q > I24_MAX as f32 {
        I24_MAX
    } else if q < I24_MIN as f32 {
        I24_MIN
    } else {
        q as i32
    }
}

/// Dequantise an integer PCM sample of `bits` bits to normalised `f32`.
#[inline]
fn i_to_f32(sample: i32, bits: u16) -> f32 {
    let bits = bits.clamp(1, 32);
    let scale = (1i64 << (bits - 1)) as f32;
    sample as f32 / scale
}

/// Write frames back to back as a 24-bit PCM stereo WAV at `fs`.
///
/// Samples are interleaved left = X, right = Y; frames are concatenated in
/// order. `fs` is rounded to the nearest integer rate the WAV header can hold.
pub fn write_wav(path: &Path, frames: &[Frame], fs: f64) -> std::io::Result<()> {
    if !fs.is_finite() || fs <= 0.0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("sample rate must be finite and positive, got {fs}"),
        ));
    }
    let rate = fs.round();
    if rate < 1.0 || rate > u32::MAX as f64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("sample rate {fs} does not fit a WAV header"),
        ));
    }

    let spec = WavSpec {
        channels: 2,
        sample_rate: rate as u32,
        bits_per_sample: 24,
        sample_format: SampleFormat::Int,
    };
    let mut writer = WavWriter::create(path, spec).map_err(to_io)?;

    for frame in frames {
        let n = frame.n as usize;
        if frame.xy.len() != 2 * n {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "frame {}: xy has {} values, expected 2*n = {}",
                    frame.index,
                    frame.xy.len(),
                    2 * n
                ),
            ));
        }
        for pair in frame.xy.chunks_exact(2) {
            writer
                .write_sample::<i32>(f32_to_i24(pair[0]))
                .map_err(to_io)?;
            writer
                .write_sample::<i32>(f32_to_i24(pair[1]))
                .map_err(to_io)?;
        }
    }

    writer.finalize().map_err(to_io)
}

/// Read a stereo WAV into interleaved f32 samples (`[L0, R0, L1, R1, …]`) and its rate.
///
/// Non-stereo or unreadable input is an `io::Error`; 16/24-bit PCM and 32-bit float are
/// accepted (whatever `hound` decodes as `Int`/`Float`), an odd sample count is a
/// malformed stereo file.
pub fn read_stereo(path: &Path) -> std::io::Result<(Vec<f32>, f64)> {
    let mut reader = WavReader::open(path).map_err(to_io)?;
    let spec = reader.spec();
    if spec.channels != 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "expected a 2-channel (stereo) WAV, found {} channel(s)",
                spec.channels
            ),
        ));
    }

    // Flatten to interleaved stereo f32.
    let mut interleaved: Vec<f32> = Vec::new();
    match spec.sample_format {
        SampleFormat::Int => {
            for sample in reader.samples::<i32>() {
                interleaved.push(i_to_f32(sample.map_err(to_io)?, spec.bits_per_sample));
            }
        }
        SampleFormat::Float => {
            if spec.bits_per_sample != 32 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "unsupported float WAV bit depth: {} (hound exposes 32-bit float only)",
                        spec.bits_per_sample
                    ),
                ));
            }
            for sample in reader.samples::<f32>() {
                interleaved.push(sample.map_err(to_io)?);
            }
        }
    }

    if interleaved.len() % 2 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "malformed stereo WAV: odd sample count ({})",
                interleaved.len()
            ),
        ));
    }

    Ok((interleaved, spec.sample_rate as f64))
}

/// Read a stereo WAV into fixed-size frames (`n` samples each), returning (frames, fs).
///
/// Interleaved left = X, right = Y; the last frame is zero-padded when the
/// file's sample count is not a multiple of `n`. A file with no audio yields no
/// frames. Non-stereo or unreadable input is an `io::Error`.
pub fn read_wav(path: &Path, n: u32) -> std::io::Result<(Vec<Frame>, f64)> {
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame size n must be at least 1 sample",
        ));
    }

    let (interleaved, fs) = read_stereo(path)?;

    let total = interleaved.len() / 2; // stereo frames available
    let per = n as usize;
    let count = total.div_ceil(per);
    let mut frames = Vec::with_capacity(count);
    for fi in 0..count {
        let start = fi * per;
        let mut xy = vec![0.0f32; 2 * per];
        for k in 0..per {
            let src = start + k;
            if src < total {
                xy[2 * k] = interleaved[2 * src];
                xy[2 * k + 1] = interleaved[2 * src + 1];
            }
        }
        frames.push(Frame {
            index: fi as u64,
            n,
            xy,
            z: None,
            generation: 0,
        });
    }

    Ok((frames, fs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// Unique path per test run: process id + monotonic counter + tag.
    fn tmp_path(tag: &str) -> PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let mut p = std::env::temp_dir();
        p.push(format!(
            "owb-cli-wav-{}-{}-{}.wav",
            std::process::id(),
            seq,
            tag
        ));
        p
    }

    /// Removes the file when the test ends (or panics).
    struct TempWav(PathBuf);

    impl TempWav {
        fn new(tag: &str) -> Self {
            Self(tmp_path(tag))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempWav {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// Deterministic, non-trivial test signal in `[-1, 1]`.
    fn test_frames(count: u64, n: u32) -> Vec<Frame> {
        let mut frames = Vec::with_capacity(count as usize);
        for fi in 0..count {
            let mut xy = Vec::with_capacity(2 * n as usize);
            for i in 0..n {
                let t = (fi * n as u64 + i as u64) as f32;
                xy.push(0.9 * (0.11 * t).sin());
                xy.push(-0.8 * (0.17 * t).cos());
            }
            frames.push(Frame::from_xy(fi, n, xy));
        }
        frames
    }

    #[test]
    fn wav_roundtrip_three_frames_of_100() {
        let file = TempWav::new("roundtrip");
        let fs = 24_000.0;
        let n = 100u32;
        let frames = test_frames(3, n);

        write_wav(file.path(), &frames, fs).expect("write_wav");

        let (got, got_fs) = read_wav(file.path(), n).expect("read_wav");
        assert_eq!(got_fs, fs, "sample rate must survive the round-trip");
        assert_eq!(got.len(), 3, "three frames of n={n} back out");
        for (i, (want, have)) in frames.iter().zip(got.iter()).enumerate() {
            assert_eq!(have.index, i as u64);
            assert_eq!(have.n, n);
            assert_eq!(have.xy.len(), 2 * n as usize);
            assert_eq!(have.generation, 0);
            assert!(have.z.is_none());
            for (k, (a, b)) in want.xy.iter().zip(have.xy.iter()).enumerate() {
                assert!(
                    (a - b).abs() <= 2e-7,
                    "sample {i}/{k}: wrote {a}, read {b} (delta {})",
                    (a - b).abs()
                );
            }
        }
    }

    #[test]
    fn wav_header_is_24_bit_stereo_at_24k() {
        let file = TempWav::new("header");
        let n = 100u32;
        let frames = test_frames(3, n);
        write_wav(file.path(), &frames, 24_000.0).expect("write_wav");

        let reader = WavReader::open(file.path()).expect("open written wav");
        let spec = reader.spec();
        assert_eq!(spec.channels, 2, "stereo");
        assert_eq!(spec.bits_per_sample, 24, "24-bit PCM");
        assert_eq!(spec.sample_format, SampleFormat::Int, "integer PCM");
        assert_eq!(spec.sample_rate, 24_000, "24000 Hz header");
        // Total samples across both channels: frames * n * channels.
        assert_eq!(reader.len() as u64, 3 * n as u64 * 2);
    }

    #[test]
    fn wav_quantisation_error_is_within_one_lsb() {
        let file = TempWav::new("lsb");
        let n = 257u32;
        // Dense ramp including both saturation endpoints.
        let mut xy = Vec::with_capacity(2 * n as usize);
        for i in 0..n {
            let v = -1.0 + 2.0 * i as f32 / (n - 1) as f32;
            xy.push(v);
            xy.push(-v);
        }
        let frame = Frame::from_xy(0, n, xy);
        write_wav(file.path(), std::slice::from_ref(&frame), 48_000.0).expect("write_wav");
        let (got, _) = read_wav(file.path(), n).expect("read_wav");

        let one_lsb = 1.0 / 8_388_608.0f32;
        let mut worst = 0.0f32;
        for (a, b) in frame.xy.iter().zip(got[0].xy.iter()) {
            worst = worst.max((a - b).abs());
        }
        assert!(
            worst <= one_lsb * 1.001,
            "worst quantisation error {worst} exceeds 1 LSB ({one_lsb})"
        );
    }

    #[test]
    fn wav_empty_frame_list_writes_valid_empty_file() {
        let file = TempWav::new("empty");
        write_wav(file.path(), &[], 24_000.0).expect("write empty wav");

        let reader = WavReader::open(file.path()).expect("empty wav must be readable");
        let spec = reader.spec();
        assert_eq!(spec.channels, 2);
        assert_eq!(spec.bits_per_sample, 24);
        assert_eq!(spec.sample_rate, 24_000);
        assert_eq!(reader.len(), 0);

        let (frames, fs) = read_wav(file.path(), 100).expect("read empty wav");
        assert!(frames.is_empty(), "no audio -> no frames");
        assert_eq!(fs, 24_000.0);
    }

    #[test]
    fn wav_read_pads_short_last_frame() {
        let file = TempWav::new("pad");
        let n = 100u32;
        let frames = test_frames(1, n);
        write_wav(file.path(), &frames, 24_000.0).expect("write_wav");

        // 100 samples read 40 at a time -> 3 frames, last one 20 real + 20 zeros.
        let (got, fs) = read_wav(file.path(), 40).expect("read_wav");
        assert_eq!(fs, 24_000.0);
        assert_eq!(got.len(), 3);
        for f in &got {
            assert_eq!(f.n, 40);
            assert_eq!(f.xy.len(), 80);
        }
        for i in 0..n as usize {
            let frame = i / 40;
            let k = i % 40;
            assert!(
                (got[frame].xy[2 * k] - frames[0].xy[2 * i]).abs() <= 2e-7,
                "x sample {i} misplaced"
            );
            assert!(
                (got[frame].xy[2 * k + 1] - frames[0].xy[2 * i + 1]).abs() <= 2e-7,
                "y sample {i} misplaced"
            );
        }
        for k in 20..40 {
            assert_eq!(got[2].xy[2 * k], 0.0, "x padding must be silent");
            assert_eq!(got[2].xy[2 * k + 1], 0.0, "y padding must be silent");
        }
    }

    #[test]
    fn wav_rejects_non_stereo_input() {
        let file = TempWav::new("mono");
        let spec = WavSpec {
            channels: 1,
            sample_rate: 24_000,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let mut writer = WavWriter::create(file.path(), spec).expect("create mono wav");
        for i in 0..64i32 {
            writer.write_sample::<i32>(i * 100).expect("write mono");
        }
        writer.finalize().expect("finalize mono");

        let err = read_wav(file.path(), 16).expect_err("mono must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("2-channel"),
            "message should name the channel mismatch: {err}"
        );
    }

    #[test]
    fn wav_unreadable_path_is_error_not_panic() {
        let mut missing = std::env::temp_dir();
        missing.push(format!(
            "owb-cli-wav-{}-missing-does-not-exist.wav",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);

        let err = read_wav(&missing, 64).expect_err("missing file must be an error");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        // Writing into a directory that does not exist is an error too.
        let mut bad_out = std::env::temp_dir();
        bad_out.push(format!("owb-cli-wav-{}-no-such-dir", std::process::id()));
        bad_out.push("out.wav");
        let frames = test_frames(1, 8);
        assert!(write_wav(&bad_out, &frames, 24_000.0).is_err());
    }

    #[test]
    fn wav_zero_frame_size_is_rejected() {
        let file = TempWav::new("zero-n");
        let frames = test_frames(1, 16);
        write_wav(file.path(), &frames, 24_000.0).expect("write_wav");
        let err = read_wav(file.path(), 0).expect_err("n = 0 must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn wav_invalid_sample_rate_is_rejected() {
        let file = TempWav::new("bad-fs");
        let frames = test_frames(1, 8);
        for bad in [0.0, -24_000.0, f64::NAN, f64::INFINITY] {
            let err = write_wav(file.path(), &frames, bad).expect_err("bad fs must be rejected");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }
}
