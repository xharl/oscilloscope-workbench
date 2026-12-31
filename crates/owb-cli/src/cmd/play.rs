//! `owb play` — stream a stereo WAV to the default audio output device (ALSA on Linux).
//!
//! ```text
//! owb play <file.wav> [--fps 60] [--device ID] [--trim-db 0] [--dc HZ]
//! [--loops 1] [--buffer FRAMES] [--ring-ms MS] [--no-resample]
//! owb play --list-devices
//! ```
//!
//! The WAV is read as stereo X/Y frames (left = X, right = Y), passed through
//! [`owb_audio::output::OutputChain`] (trim, optional DC blocker, hard limit)
//! and written frame-by-frame to [`owb_audio::cpal_sink::CpalSink`], paced to
//! real time. This is the live-device counterpart of `owb sim`: `owb render
//! --text HELLO --out hello.png --wav hello.wav` followed by `owb play
//! hello.wav` puts the same frames on a real scope/sound card that `owb sim`
//! replays through the virtual one.
//!
//! When the device offers no 2-channel configuration at the WAV's rate the
//! sink picks the device's rate and resamples the stream (stereo-linked,
//! producer side) and the command says so; `--no-resample` restores the hard
//! error. `--buffer` requests a fixed device buffer, `--ring-ms` sizes the
//! SPSC ring, and the summary reports the rate actually played, the buffer and
//! the ring latency.
//!
//! Exit codes: `0` success, `2` bad command line, `1` I/O, device open/stream
//! error or a failed write.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use owb_audio::cpal_sink::{output_devices, CpalSink};
use owb_audio::device::AudioSink;
use owb_audio::output::OutputChain;

use super::args::{option_value, parse_finite, parse_whole, Fail, MAX_FRAME_SAMPLES};

/// Frame rate used when `--fps` is not given.
const DEFAULT_FPS: f64 = 60.0;

fn usage() -> &'static str {
    "usage: owb play <file.wav> [--fps <hz>] [--device <id|name>] [--trim-db <db>]\n\
     \x20               [--dc <hz>] [--loops <n>] [--buffer <frames>] [--ring-ms <ms>]\n\
     \x20               [--no-resample]\n\
     \x20      owb play --list-devices\n\n\
     Streams a 24/16-bit stereo WAV (left = X, right = Y) to an audio output device\n\
     (ALSA on Linux) through the owb-audio output chain, paced to real time.\n\n\
     options:\n  \
     --fps <hz>        frame rate used to split the stream, default 60\n  \
     --device <id>     cpal output device id or name, default device when omitted\n  \
     --trim-db <db>    output trim gain in dB, default 0\n  \
     --dc <hz>         enable the DC blocker at this corner (e.g. 15.9), default off\n  \
     --loops <n>       repeat the WAV n times, default 1\n  \
     --buffer <frames> request a fixed device buffer (BufferSize::Fixed), default device default\n  \
     --ring-ms <ms>    SPSC ring capacity in ms, default: device rate rounded up to a power of two (682.7 ms at 48/96 kHz)\n  \
     --no-resample     refuse a WAV rate the device does not offer (default: pick the device rate and resample)\n  \
     --list-devices    print the host's output devices and exit"
}

#[derive(Debug)]
struct Args {
    wav: Option<PathBuf>,
    fps: f64,
    device: Option<String>,
    trim_db: f64,
    dc: Option<f64>,
    loops: usize,
    list_devices: bool,
    buffer: Option<u32>,
    ring_ms: Option<f64>,
    no_resample: bool,
}

fn parse_args(args: &[String]) -> Result<Args, Fail> {
    let mut wav: Option<PathBuf> = None;
    let mut fps = DEFAULT_FPS;
    let mut device = None;
    let mut trim_db = 0.0;
    let mut dc = None;
    let mut loops = 1usize;
    let mut list_devices = false;
    let mut buffer: Option<u32> = None;
    let mut ring_ms: Option<f64> = None;
    let mut no_resample = false;
    let mut i = 0usize;
    while i < args.len() {
        let raw = &args[i];
        i += 1;
        if raw == "--list-devices" {
            list_devices = true;
            continue;
        }
        if raw == "--no-resample" {
            no_resample = true;
            continue;
        }
        let (flag, inline) = match raw.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (raw.clone(), None),
        };
        match flag.as_str() {
            "--fps" => {
                let v = option_value(args, &mut i, inline, "--fps")?;
                fps = parse_finite(&v, "--fps")?;
                if fps <= 0.0 {
                    return Err(Fail::usage(format!("--fps must be positive, got {fps}")));
                }
            }
            "--device" => {
                let v = option_value(args, &mut i, inline, "--device")?;
                if v.is_empty() {
                    return Err(Fail::usage("--device must not be empty"));
                }
                device = Some(v);
            }
            "--trim-db" => {
                let v = option_value(args, &mut i, inline, "--trim-db")?;
                trim_db = parse_finite(&v, "--trim-db")?;
            }
            "--dc" => {
                let v = option_value(args, &mut i, inline, "--dc")?;
                let hz = parse_finite(&v, "--dc")?;
                if hz <= 0.0 {
                    return Err(Fail::usage(format!("--dc must be positive, got {hz}")));
                }
                dc = Some(hz);
            }
            "--loops" => {
                let v = option_value(args, &mut i, inline, "--loops")?;
                loops = parse_whole(&v, "--loops")?;
                if loops == 0 {
                    return Err(Fail::usage("--loops must be at least 1"));
                }
            }
            "--buffer" => {
                let v = option_value(args, &mut i, inline, "--buffer")?;
                let frames: usize = parse_whole(&v, "--buffer")?;
                if frames == 0 || frames > u32::MAX as usize {
                    return Err(Fail::usage(format!(
                        "--buffer must be 1..={} frames, got {frames}",
                        u32::MAX
                    )));
                }
                buffer = Some(frames as u32);
            }
            "--ring-ms" => {
                let v = option_value(args, &mut i, inline, "--ring-ms")?;
                let ms = parse_finite(&v, "--ring-ms")?;
                if ms <= 0.0 {
                    return Err(Fail::usage(format!("--ring-ms must be positive, got {ms}")));
                }
                ring_ms = Some(ms);
            }
            other if other.starts_with("--") => {
                return Err(Fail::usage(format!("unknown option {other:?}")));
            }
            _ => {
                if wav.is_some() {
                    return Err(Fail::usage(format!("unexpected extra argument {:?}", raw)));
                }
                if raw.is_empty() {
                    return Err(Fail::usage("<wav> must not be empty"));
                }
                wav = Some(PathBuf::from(raw));
            }
        }
    }
    if !list_devices && wav.is_none() {
        return Err(Fail::usage(
            "missing <wav> argument (or use --list-devices)",
        ));
    }
    Ok(Args {
        wav,
        fps,
        device,
        trim_db,
        dc,
        loops,
        list_devices,
        buffer,
        ring_ms,
        no_resample,
    })
}

fn list() -> Result<(), Fail> {
    let devices = output_devices().map_err(|e| Fail::failed(format!("owb play: {e}")))?;
    if devices.is_empty() {
        println!("owb play: no output devices reported by the host");
        return Ok(());
    }
    for d in devices {
        println!(
            "{} {}  id={}  default={} Hz {}ch {}",
            if d.is_default { "*" } else { " " },
            d.name,
            d.id,
            d.default_sample_rate,
            d.default_channels,
            d.default_sample_format
        );
    }
    Ok(())
}

pub fn run(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    let args = match parse_args(args) {
        Ok(a) => a,
        Err(e) => {
            if e.code == 2 {
                eprintln!("owb play: {}", e.msg);
                eprintln!("{}", usage());
            } else {
                eprintln!("{}", e);
            }
            return ExitCode::from(e.code);
        }
    };
    if args.list_devices {
        return match list() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::from(e.code)
            }
        };
    }
    match play(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            if e.code == 2 {
                eprintln!("{}", usage());
            }
            ExitCode::from(e.code)
        }
    }
}

fn play(args: &Args) -> Result<(), Fail> {
    let path = args.wav.as_ref().expect("checked in parse_args");

    // Peek at the sample rate so n = round(fs / fps) can be computed before read_wav.
    let rate = {
        let reader = hound::WavReader::open(path)
            .map_err(|e| Fail::failed(format!("owb play: cannot read {}: {e}", path.display())))?;
        reader.spec().sample_rate
    };
    if rate == 0 {
        return Err(Fail::failed(format!(
            "owb play: {} has a zero sample rate",
            path.display()
        )));
    }
    let fs = rate as f64;
    let n = (fs / args.fps).round();
    if !(n >= 1.0 && n <= MAX_FRAME_SAMPLES as f64) {
        return Err(Fail::usage(format!(
            "--fps {} gives n = {} samples per frame at {} Hz (allowed 1..={MAX_FRAME_SAMPLES})",
            args.fps, n, rate
        )));
    }
    let n = n as u32;
    let (frames, fs_read) =
        crate::wav::read_wav(path, n).map_err(|e| Fail::failed(format!("owb play: {e}")))?;
    if frames.is_empty() {
        return Err(Fail::failed(format!(
            "owb play: {} contains no audio frames",
            path.display()
        )));
    }
    if (fs_read - fs).abs() > 1e-6 {
        return Err(Fail::failed(format!(
            "owb play: {} changed sample rate while reading ({rate} -> {fs_read})",
            path.display()
        )));
    }

    let mut sink = CpalSink::new();
    if let Some(d) = &args.device {
        sink = sink.with_device(d.clone());
    }
    if let Some(frames) = args.buffer {
        sink = sink.with_buffer_frames(frames);
    }
    if let Some(ms) = args.ring_ms {
        sink = sink.with_ring_ms(ms);
    }
    if args.no_resample {
        sink = sink.with_strict_rate(true);
    }
    sink.open(fs, 2)
        .map_err(|e| Fail::failed(format!("owb play: {e}")))?;
    let device_rate = sink.sample_rate();
    if sink.resampled() {
        println!(
            "owb play: {} does not offer {} Hz stereo; resampling {} -> {} Hz on the producer side \
             (stereo-linked, {} taps)",
            sink.device_name(),
            sink.requested_rate(),
            sink.requested_rate(),
            device_rate,
            sink.resampler_taps().unwrap_or(0)
        );
    }
    if args.buffer.is_some() || args.ring_ms.is_some() {
        let buf_note = match sink.buffer_frames() {
            Some(frames) => format!(
                "{frames} frames ({:.1} ms)",
                frames as f64 * 1000.0 / f64::from(device_rate)
            ),
            None => "device default".to_string(),
        };
        let ring_ms = sink.ring_capacity_samples() as f64 * 1000.0 / (2.0 * f64::from(device_rate));
        println!(
            "owb play: device buffer {buf_note}, ring {} samples ({ring_ms:.1} ms at {device_rate} Hz)",
            sink.ring_capacity_samples()
        );
    }

    let mut chain = OutputChain::new(fs);
    chain.trim_db = args.trim_db;
    chain.dc_corner_hz = args.dc;

    let total_frames = frames.len() as u64 * args.loops as u64;
    // Device samples the whole stream becomes: the same count without a
    // resampler, the converted count with one (what `samples_played` should hit).
    let expected_samples = sink.device_samples(total_frames * n as u64);

    'outer: for _pass in 0..args.loops {
        for frame in &frames {
            // The ring paces the stream: wait for room and write, never sleep on a
            // wall-clock grid. A pre-rendered WAV has no beat to keep, and keeping
            // the ring full is what keeps the device fed through a hiccup — a
            // per-frame sleep would leave it one frame deep and turn any delay
            // into silence.
            // With a rate fallback the converted frame needs `slots_for`, not
            // the frame's own sample count.
            let need = sink.slots_for(n as usize);
            if need > sink.ring_capacity_samples() {
                return Err(Fail::failed(format!(
                    "owb play: one frame needs {need} ring slots but the ring holds {} \
                     (raise --ring-ms)",
                    sink.ring_capacity_samples()
                )));
            }
            let mut spins = 0u32;
            while sink.queued_samples() + need > sink.ring_capacity_samples() {
                std::thread::sleep(Duration::from_millis(1));
                spins += 1;
                if spins > 5_000 {
                    return Err(Fail::failed(format!(
                        "owb play: device stopped draining (queued {} of {} samples); last error: {:?}",
                        sink.queued_samples(),
                        sink.ring_capacity_samples(),
                        sink.last_error()
                    )));
                }
            }
            let mut processed = frame.clone();
            chain.process(&mut processed);
            sink.write(&processed)
                .map_err(|e| Fail::failed(format!("owb play: {e}")))?;
            if sink.stream_errors() > 0 {
                break 'outer;
            }
        }
    }

    // Emit the converter's tail (a no-op without a rate fallback): wait for
    // room first, like a write.
    let tail = sink.flush_slots();
    if tail > 0 {
        let mut spins = 0u32;
        while sink.queued_samples() + tail > sink.ring_capacity_samples() {
            std::thread::sleep(Duration::from_millis(1));
            spins += 1;
            if spins > 5_000 {
                return Err(Fail::failed(format!(
                    "owb play: device stopped draining before the tail (queued {} of {} samples); last error: {:?}",
                    sink.queued_samples(),
                    sink.ring_capacity_samples(),
                    sink.last_error()
                )));
            }
        }
    }
    sink.flush()
        .map_err(|e| Fail::failed(format!("owb play: {e}")))?;
    // The stream is finished: silence from here on is the drain tail, not an
    // xrun (issue #49).
    sink.begin_drain();

    // Let the device finish consuming what is queued (plus a small guard). The
    // ring is kept full now (ring-paced), so the wait is sized from what is
    // still queued — a fixed 500 ms would cut a half-second buffer short.
    let queued_secs = sink.queued_samples() as f64 / (2.0 * f64::from(sink.sample_rate()));
    let drain_deadline = Instant::now() + Duration::from_secs_f64(queued_secs + 1.0);
    while sink.queued_samples() > 0 && Instant::now() < drain_deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    std::thread::sleep(Duration::from_millis(40));

    let errors = sink.stream_errors();
    let last_error = sink.last_error();
    let played = sink.samples_played();
    let underruns = sink.underruns();
    let callbacks = sink.callbacks();
    let name = sink.device_name().to_string();
    let id = sink.device_id().to_string();
    let format = format!("{:?}", sink.sample_format());
    let requested = sink.requested_rate();
    let resampled = sink.resampled();
    sink.close();

    let secs = total_frames as f64 * n as f64 / fs;
    // `1 frames` / `1 pass(es)` read as a bug; the counts are pluralised (issue #83).
    let frames_noun = if total_frames == 1 { "frame" } else { "frames" };
    let passes_noun = if args.loops == 1 { "pass" } else { "passes" };
    let rate_note = if resampled {
        format!(" (resampled from {requested} Hz)")
    } else {
        String::new()
    };
    println!(
        "owb play: {name} ({id}) @ {device_rate} Hz stereo {format}{rate_note}, {total_frames} {frames_noun} x {n} samples x {} {passes_noun}, {secs:.3} s, played {played}/{expected_samples} samples in {callbacks} callbacks, silence {} samples (startup {}, drain {}, xrun {})",
        args.loops,
        underruns.total(),
        underruns.startup,
        underruns.drain,
        underruns.xrun
    );
    if errors > 0 {
        return Err(Fail::failed(format!(
            "owb play: stream reported {errors} error(s); last: {last_error:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn play_usage_errors() {
        assert_eq!(parse_args(&args(&[])).unwrap_err().code, 2);
        assert_eq!(
            parse_args(&args(&["--bogus", "x.wav"])).unwrap_err().code,
            2
        );
        assert_eq!(
            parse_args(&args(&["x.wav", "--fps", "0"]))
                .unwrap_err()
                .code,
            2
        );
        assert_eq!(
            parse_args(&args(&["x.wav", "--loops", "0"]))
                .unwrap_err()
                .code,
            2
        );
        assert_eq!(
            parse_args(&args(&["x.wav", "--dc", "-1"]))
                .unwrap_err()
                .code,
            2
        );
        let a = parse_args(&args(&[
            "x.wav",
            "--fps=30",
            "--loops",
            "2",
            "--trim-db=-6",
            "--dc",
            "15.9",
        ]))
        .expect("valid args");
        assert_eq!(a.fps, 30.0);
        assert_eq!(a.loops, 2);
        assert_eq!(a.trim_db, -6.0);
        assert_eq!(a.dc, Some(15.9));
        assert!(!a.list_devices);
    }

    #[test]
    fn play_list_devices_allows_no_wav() {
        let a = parse_args(&args(&["--list-devices"])).expect("list devices only");
        assert!(a.list_devices);
        assert!(a.wav.is_none());
    }

    #[test]
    fn play_device_controls_parse() {
        let a = parse_args(&args(&[
            "x.wav",
            "--buffer",
            "256",
            "--ring-ms=80",
            "--no-resample",
        ]))
        .expect("valid args");
        assert_eq!(a.buffer, Some(256));
        assert_eq!(a.ring_ms, Some(80.0));
        assert!(a.no_resample);
        assert_eq!(
            parse_args(&args(&["x.wav", "--buffer", "0"]))
                .unwrap_err()
                .code,
            2
        );
        assert_eq!(
            parse_args(&args(&["x.wav", "--ring-ms", "0"]))
                .unwrap_err()
                .code,
            2
        );
        // Defaults keep the old behaviour: no fixed buffer, no ring override.
        let d = parse_args(&args(&["x.wav"])).expect("defaults");
        assert_eq!(d.buffer, None);
        assert_eq!(d.ring_ms, None);
        assert!(!d.no_resample);
    }
}
