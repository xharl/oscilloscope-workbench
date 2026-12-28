//! The music bed for the mixer: a stereo WAV converted to the stream rate and sliced by
//! frame index.
//!
//! Every mixer surface — `owb project render --music` (offline), `owb project play
//! --music` / the GUI live run (standalone) and the CLAP mixer — takes the same slice for
//! frame `k`: bed samples `k·n .. k·n+n` of the bed **at the stream rate** (the bed is
//! converted once, up front, through [`StereoResampler`], one kernel for both channels;
//! a file already at `fs` bypasses the converter, never resampled channels
//! independently — architecture error budget #1). A bed that ends plays zero music for
//! the rest of the run (the shape continues); a longer file is cut at the last frame.
//!
//! [`read_stereo`] is the shared stereo WAV decode (24-bit PCM / 16-bit PCM / 32-bit
//! float, via `hound`); `owb-cli`'s `wav` module re-exports it.

use std::io;
use std::path::Path;

use hound::{SampleFormat, WavReader};
use owb_dsp::resample::StereoResampler;

/// Samples per `process` block fed to the converter (even, 4096 pairs).
const CHUNK: usize = 8_192;

/// Map a hound error onto `io::Error` (I/O failures pass through, format problems become
/// `InvalidData`).
fn to_io(err: hound::Error) -> io::Error {
    match err {
        hound::Error::IoError(e) => e,
        other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
    }
}

/// Dequantise an integer PCM sample of `bits` bits to a normalised `f32`.
#[inline]
fn i_to_f32(sample: i32, bits: u16) -> f32 {
    let bits = bits.clamp(1, 32);
    let scale = (1i64 << (bits - 1)) as f32;
    sample as f32 / scale
}

/// Read a stereo WAV into interleaved f32 samples (`[L0, R0, L1, R1, …]`) and its rate.
///
/// Non-stereo or unreadable input is an `io::Error`; 16/24-bit PCM and 32-bit float are
/// accepted (whatever `hound` decodes as `Int`/`Float`), an odd sample count is a
/// malformed stereo file.
pub fn read_stereo(path: &Path) -> io::Result<(Vec<f32>, f64)> {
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

/// Check that `path` is a readable stereo WAV **without decoding its samples** (a
/// header probe): the same channel / float-bit-depth rules as [`read_stereo`].
///
/// Load-time validation of a document's mixer bed uses this so a multi-minute bed costs
/// one header read instead of a full decode + allocation (the bed itself is decoded once
/// when a frame actually mixes it, through [`MusicBed::load`]).
pub fn check_stereo(path: &Path) -> io::Result<()> {
    let reader = WavReader::open(path).map_err(to_io)?;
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
    if spec.sample_format == SampleFormat::Float && spec.bits_per_sample != 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "unsupported float WAV bit depth: {} (hound exposes 32-bit float only)",
                spec.bits_per_sample
            ),
        ));
    }
    Ok(())
}

/// A loaded music bed: interleaved stereo samples at the stream rate.
#[derive(Debug)]
pub struct MusicBed {
    /// Interleaved `[L, R, …]` at the stream rate.
    samples: Vec<f32>,
}

impl MusicBed {
    /// Read `path` and convert it to `fs` Hz (stereo-linked `StereoResampler`, bypassed
    /// when the file is already at `fs`). `Err` names the file or the conversion problem.
    pub fn load(path: &Path, fs: f64) -> Result<Self, String> {
        let (mut samples, src_rate) =
            read_stereo(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if !(src_rate.is_finite() && src_rate > 0.0) {
            return Err(format!("{}: bad sample rate {src_rate}", path.display()));
        }
        if (src_rate - fs).abs() > 1.0e-6 {
            let src = rate_u32(src_rate, path)?;
            let dst = rate_u32(fs, path)?;
            let mut rs = StereoResampler::new(src, dst).ok_or_else(|| {
                format!(
                    "{}: cannot resample {src_rate} Hz to {fs} Hz",
                    path.display()
                )
            })?;
            let pairs = (samples.len() / 2) as u64;
            let mut out: Vec<f32> = Vec::with_capacity(2 * rs.out_len(pairs) as usize);
            for chunk in samples.chunks(CHUNK) {
                rs.process(chunk, &mut out);
            }
            rs.flush(&mut out);
            samples = out;
        }
        Ok(Self { samples })
    }

    /// The music samples that line up with frame `k` (interleaved, at most `n` pairs).
    ///
    /// An empty slice past the end of the bed: the mixer then plays the shape alone.
    pub fn frame(&self, k: u64, n: u32) -> &[f32] {
        let pairs = self.samples.len() / 2;
        let Some(start) = (k as usize).checked_mul(n as usize) else {
            return &[];
        };
        if start >= pairs {
            return &[];
        }
        let end = start.saturating_add(n as usize).min(pairs);
        &self.samples[2 * start..2 * end]
    }

    /// Length of the bed in stereo pairs (at the stream rate).
    pub fn pairs(&self) -> usize {
        self.samples.len() / 2
    }

    /// The converted samples (interleaved).
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }
}

/// `rate` as a whole number of Hz that fits the converter's `u32` rate.
fn rate_u32(rate: f64, path: &Path) -> Result<u32, String> {
    let rounded = rate.round();
    if !(rounded >= 1.0 && rounded <= u32::MAX as f64) || (rounded - rate).abs() > 1.0e-3 {
        return Err(format!(
            "{}: sample rate {rate} Hz is not a whole number of Hz the converter accepts",
            path.display()
        ));
    }
    Ok(rounded as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempWav(PathBuf);

    impl TempWav {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let mut p = std::env::temp_dir();
            p.push(format!(
                "owb-audio-music-{}-{}-{}.wav",
                std::process::id(),
                seq,
                tag
            ));
            Self(p)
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

    /// A stereo 24-bit WAV at `rate` whose both channels carry the same signal
    /// `(i % 97) / 128 - 0.5` — deterministic, far from clipping, and identical L/R so a
    /// stereo-linked converter must keep the two channels bit-identical.
    fn write_bed(path: &Path, rate: u32, pairs: usize) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: rate,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).expect("create the test wav");
        let fs = 8_388_608.0f32;
        for i in 0..pairs {
            let s = ((i % 97) as f32) / 128.0 - 0.5;
            w.write_sample((s * fs).round() as i32).unwrap();
            w.write_sample((s * fs).round() as i32).unwrap();
        }
        w.finalize().expect("finalise the test wav");
    }

    #[test]
    fn same_rate_bed_is_not_resampled_and_slices_by_sample_index() {
        let file = TempWav::new("same-rate");
        write_bed(file.path(), 96_000, 10);
        let bed = MusicBed::load(file.path(), 96_000.0).expect("load");
        assert_eq!(bed.pairs(), 10, "no samples added or lost at equal rate");
        let (raw, rate) = read_stereo(file.path()).expect("read raw");
        assert_eq!(rate, 96_000.0);
        assert_eq!(bed.samples(), raw.as_slice(), "equal rate is a bypass");

        // n = 4: frame 0 is pairs 0..4, frame 1 is 4..8, frame 2 is 8..10 (short), 3 empty.
        assert_eq!(bed.frame(0, 4).len(), 8);
        assert_eq!(bed.frame(1, 4).len(), 8);
        assert_eq!(bed.frame(2, 4).len(), 4);
        assert!(bed.frame(3, 4).is_empty(), "past the end is an empty slice");
        assert_eq!(bed.frame(1, 4), &raw[8..16], "frame k starts at pair k*n");
    }

    #[test]
    fn half_rate_bed_is_resampled_stereo_linked() {
        let file = TempWav::new("half-rate");
        write_bed(file.path(), 48_000, 480);
        let bed = MusicBed::load(file.path(), 96_000.0).expect("load");
        // 480 pairs at 48k -> 960 pairs at 96k (out_len = ceil(480 * 96000 / 48000)).
        assert_eq!(bed.pairs(), 960, "doubles at 48k -> 96k");
        // Stereo link: the fixture's L and R are the same signal, so a converter
        // with one kernel/phase for both channels must keep them bit-identical.
        let s = bed.samples();
        let linked = (0..s.len() / 2)
            .filter(|&i| s[2 * i].to_bits() == s[2 * i + 1].to_bits())
            .count();
        assert_eq!(
            linked,
            s.len() / 2,
            "L and R must stay bit-identical through the conversion"
        );
    }

    #[test]
    fn unreadable_bed_is_an_error_naming_the_file() {
        let missing = PathBuf::from("/nonexistent/owb-music-bed-xyz.wav");
        let err = MusicBed::load(&missing, 96_000.0).expect_err("missing file must fail");
        assert!(
            err.contains("owb-music-bed-xyz.wav"),
            "the error names the file: {err}"
        );
        assert!(
            err.contains("cannot read"),
            "the error says what failed: {err}"
        );
    }
}
