//! The `--music` bed for `owb project render`: read a stereo WAV, convert it to the
//! render's stream rate (stereo-linked — one kernel for both channels) and hand out the
//! slice that lines up with frame `k`.
//!
//! # Frame alignment
//!
//! Frame `k` of a render covers samples `k*n .. k*n + n` of the stream, so the music
//! bed is sliced by sample index, not by time: the same frame shape the WAV write
//! carries and the same slice the live mixer takes for frame `k`. A music file that
//! ended plays zero music for the rest of the render (the shape continues); a longer
//! file is cut at the render's last frame.
//!
//! # Rate
//!
//! The bed is converted to `fs` once, up front, through
//! [`owb_dsp::resample::StereoResampler`]: a 44.1 kHz or 48 kHz music file in a 96 kHz
//! render keeps its L/R relation exactly (never resampled channels independently —
//! architecture error budget #1). A bed already at `fs` bypasses the converter.

use std::path::Path;

use owb_dsp::resample::StereoResampler;

use super::args::Fail;

/// Samples per `process` block fed to the converter (even, 4096 pairs).
const CHUNK: usize = 8_192;

/// A loaded music bed: interleaved stereo samples at the render's stream rate.
#[derive(Debug)]
pub(crate) struct MusicBed {
    /// Interleaved `[L, R, …]` at `fs`.
    samples: Vec<f32>,
}

impl MusicBed {
    /// Read `path` and convert it to `fs` Hz.
    pub fn load(path: &Path, fs: f64) -> Result<Self, Fail> {
        let (mut samples, src_rate) = crate::wav::read_stereo(path)
            .map_err(|e| Fail::failed(format!("cannot read --music {}: {e}", path.display())))?;
        if !(src_rate.is_finite() && src_rate > 0.0) {
            return Err(Fail::failed(format!(
                "--music {}: bad sample rate {src_rate}",
                path.display()
            )));
        }
        if (src_rate - fs).abs() > 1.0e-6 {
            let src = rate_u32(src_rate, path)?;
            let dst = rate_u32(fs, path)?;
            let mut rs = StereoResampler::new(src, dst).ok_or_else(|| {
                Fail::failed(format!(
                    "--music {}: cannot resample {src_rate} Hz to {fs} Hz",
                    path.display()
                ))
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
    /// An empty slice past the end of the bed: [`owb_dsp::mix::mix_into`] then plays
    /// the shape alone.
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

    /// Length of the bed in stereo pairs (at the render rate).
    #[cfg(test)]
    pub fn len_pairs(&self) -> usize {
        self.samples.len() / 2
    }

    /// The converted samples.
    #[cfg(test)]
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }
}

/// `rate` as a whole number of Hz that fits the converter's `u32` rate.
fn rate_u32(rate: f64, path: &Path) -> Result<u32, Fail> {
    let rounded = rate.round();
    if !(rounded >= 1.0 && rounded <= u32::MAX as f64) || (rounded - rate).abs() > 1.0e-3 {
        return Err(Fail::failed(format!(
            "--music {}: sample rate {rate} Hz is not a whole number of Hz the converter accepts",
            path.display()
        )));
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
                "owb-cli-music-{}-{}-{}.wav",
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
        assert_eq!(
            bed.len_pairs(),
            10,
            "no samples added or lost at equal rate"
        );
        let (raw, rate) = crate::wav::read_stereo(file.path()).expect("read raw");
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
        assert_eq!(bed.len_pairs(), 960, "doubles at 48k -> 96k");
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
    fn unreadable_or_missing_bed_is_a_failed_error() {
        let missing = PathBuf::from("/nonexistent/owb-music-bed-xyz.wav");
        let fail = MusicBed::load(&missing, 96_000.0).expect_err("missing file must fail");
        assert_eq!(fail.code, 1, "unreadable music is exit 1: {fail:?}");
        assert!(
            fail.msg.contains("--music"),
            "the error names the flag: {}",
            fail.msg
        );
    }
}
