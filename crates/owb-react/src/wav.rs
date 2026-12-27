//! Minimal deterministic RIFF/WAVE reader — std only.
//!
//! [`read_wav`] parses a RIFF/WAVE file into `(sample_rate, channels, interleaved)` with the
//! samples normalised to `±1` as `f32`. Supported subset:
//!
//! * container: `RIFF` form `WAVE`, chunks walked in order (chunk ids are four bytes, sizes
//! little-endian, odd-sized chunks carry one pad byte);
//! * `fmt ` chunk (at least 16 bytes; extra bytes such as `cbSize` are ignored):
//! * format tag 1 (PCM integer), 16 / 24 / 32 bits per sample;
//! * format tag 3 (IEEE float), 32 bits per sample;
//! * 1 or 2 channels (mono or stereo), any sample rate `> 0`;
//! * `data` chunk: the interleaved samples, little-endian, frames back to back.
//!
//! Normalisation: 16-bit `s / 32_768`, 24-bit `s / 8_388_608`, 32-bit `s / 2_147_483_648`
//! (signed, two's complement; the negative full-scale value maps to exactly `-1.0` and the
//! positive full scale stays below `+1.0`). 32-bit float samples are passed through as-is
//! (no clamping or NaN scrubbing in the reader — [`crate::Tap`] sanitises when analysing).
//!
//! The RIFF header's size field and chunks other than `fmt `/`data` (e.g. `LIST`, `fact`,
//! `bext`) are ignored; the `data` chunk is the last one wins if repeated. Trailing bytes of
//! the `data` chunk that do not form a whole frame (channels × bytes per sample) are ignored.
//!
//! Errors are `Result<_, String>` with a human-readable message: bad magic (`RIFF` / `WAVE`),
//! a too-short file, a missing `fmt ` or `data` chunk, an unsupported format tag / bit depth
//! / channel count / zero sample rate, and truncated chunks (a `fmt ` or `data` chunk whose
//! declared size runs past the end of the file). WAVE_FORMAT_EXTENSIBLE (tag 0xFFFE) is not
//! decoded (rejected as an unsupported format tag).

/// Parses a WAV file into `(sample_rate, channels, interleaved_samples)`.
///
/// `interleaved_samples.len()` is a multiple of `channels`; samples are normalised to `±1`
/// as described in the module docs. See [`crate::replay_wav`] to run the tap over a file.
pub fn read_wav(bytes: &[u8]) -> Result<(u32, u16, Vec<f32>), String> {
    if bytes.len() < 12 {
        return Err(format!(
            "wav: file is {} bytes, shorter than a 12-byte RIFF/WAVE header",
            bytes.len()
        ));
    }
    if &bytes[0..4] != b"RIFF" {
        return Err("wav: bad magic: expected the RIFF tag at byte 0".to_string());
    }
    if &bytes[8..12] != b"WAVE" {
        return Err("wav: RIFF form is not WAVE".to_string());
    }

    let mut pos = 12usize;
    let mut fmt: Option<Fmt> = None;
    let mut data: Option<&[u8]> = None;
    while pos < bytes.len() {
        // Trailing bytes too short for a chunk header (e.g. a final pad byte) end the walk.
        if bytes.len() - pos < 8 {
            break;
        }
        let id = &bytes[pos..pos + 4];
        let size = match le_u32(bytes, pos + 4) {
            Some(value) => value as usize,
            None => return Err(format!("wav: truncated chunk size at byte {}", pos + 4)),
        };
        let body_start = pos + 8;
        let body_end = match body_start.checked_add(size) {
            Some(end) => end,
            None => {
                return Err(format!(
                    "wav: chunk size {size} at byte {pos} overflows the file offset"
                ))
            }
        };
        if id == b"fmt " {
            if body_end > bytes.len() {
                return Err(format!(
                    "wav: truncated fmt chunk: header declares {size} bytes at byte {body_start}, file is {} bytes",
                    bytes.len()
                ));
            }
            fmt = Some(parse_fmt(&bytes[body_start..body_end])?);
        } else if id == b"data" {
            if body_end > bytes.len() {
                return Err(format!(
                    "wav: truncated data chunk: header declares {size} bytes at byte {body_start}, file is {} bytes",
                    bytes.len()
                ));
            }
            data = Some(&bytes[body_start..body_end]);
        } else if body_end > bytes.len() {
            // An unknown chunk running past the end of the file: nothing after it is readable.
            break;
        }
        let next = match body_end.checked_add(size & 1) {
            Some(next) => next,
            None => break,
        };
        pos = next;
    }

    let fmt = fmt.ok_or_else(|| "wav: missing fmt chunk".to_string())?;
    let data = data.ok_or_else(|| "wav: missing data chunk".to_string())?;

    let bytes_per_sample = (fmt.bits / 8) as usize;
    let frame_bytes = bytes_per_sample * fmt.channels as usize;
    // `fmt` validation guarantees 1..=2 channels and 2/3/4 bytes per sample.
    let frames = data.len() / frame_bytes;
    let mut interleaved = Vec::with_capacity(frames * fmt.channels as usize);
    for frame in 0..frames {
        for channel in 0..fmt.channels as usize {
            let at = frame * frame_bytes + channel * bytes_per_sample;
            let sample = &data[at..at + bytes_per_sample];
            let value = match (fmt.format, fmt.bits) {
                (1, 16) => i16::from_le_bytes([sample[0], sample[1]]) as f32 / 32_768.0,
                (1, 24) => {
                    let raw =
                        (sample[0] as i32) | ((sample[1] as i32) << 8) | ((sample[2] as i32) << 16);
                    // Arithmetic shift sign-extends the 24-bit two's complement value.
                    let signed = (raw << 8) >> 8;
                    signed as f32 / 8_388_608.0
                }
                (1, 32) => {
                    i32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]]) as f32
                        / 2_147_483_648.0
                }
                (3, 32) => f32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]]),
                (format, bits) => {
                    return Err(format!(
                        "wav: unsupported sample format {format} / {bits} bits"
                    ))
                }
            };
            interleaved.push(value);
        }
    }
    Ok((fmt.sample_rate, fmt.channels, interleaved))
}

/// The validated `fmt ` chunk fields the decoder needs.
struct Fmt {
    /// Format tag: 1 = PCM integer, 3 = IEEE float.
    format: u16,
    /// Channel count: 1 or 2.
    channels: u16,
    /// Sample rate in Hz (positive).
    sample_rate: u32,
    /// Bits per sample: 16 / 24 / 32 for PCM, 32 for float.
    bits: u16,
}

/// Parses and validates a `fmt ` chunk body (at least 16 bytes; the tail is ignored).
fn parse_fmt(body: &[u8]) -> Result<Fmt, String> {
    if body.len() < 16 {
        return Err(format!(
            "wav: fmt chunk is {} bytes, need at least 16",
            body.len()
        ));
    }
    let format = le_u16(body, 0).ok_or_else(|| "wav: fmt chunk truncated".to_string())?;
    let channels = le_u16(body, 2).ok_or_else(|| "wav: fmt chunk truncated".to_string())?;
    let sample_rate = le_u32(body, 4).ok_or_else(|| "wav: fmt chunk truncated".to_string())?;
    let bits = le_u16(body, 14).ok_or_else(|| "wav: fmt chunk truncated".to_string())?;

    if channels != 1 && channels != 2 {
        return Err(format!(
            "wav: unsupported channel count {channels} (mono or stereo only)"
        ));
    }
    if sample_rate == 0 {
        return Err("wav: sample rate is 0".to_string());
    }
    match format {
        1 => {
            if bits != 16 && bits != 24 && bits != 32 {
                return Err(format!(
                    "wav: unsupported PCM bit depth {bits} (16, 24 or 32 only)"
                ));
            }
        }
        3 => {
            if bits != 32 {
                return Err(format!(
                    "wav: unsupported IEEE float bit depth {bits} (32 only)"
                ));
            }
        }
        other => {
            return Err(format!(
                "wav: unsupported format tag {other} (PCM=1 and IEEE float=3 only)"
            ))
        }
    }
    Ok(Fmt {
        format,
        channels,
        sample_rate,
        bits,
    })
}

/// Little-endian `u16` at `at`, or `None` when it runs past the end of `bytes`.
fn le_u16(bytes: &[u8], at: usize) -> Option<u16> {
    let end = at.checked_add(2)?;
    let slice = bytes.get(at..end)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

/// Little-endian `u32` at `at`, or `None` when it runs past the end of `bytes`.
fn le_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    let slice = bytes.get(at..end)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}
