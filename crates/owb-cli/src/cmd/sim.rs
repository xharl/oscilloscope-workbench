//! `owb sim` — play a stereo WAV through the virtual scope.
//!
//! ```text
//! owb sim <wav> [--profile <name>] [--fps 60] --out x.png [--frames K] [--video x.mp4]
//! ```
//!
//! The WAV is cut into `n = round(fs / fps)`-sample frames (`FrameSpec::n`), every
//! frame runs through `owb_sim::ScopeSim`, and the last processed frame is written
//! as a PNG — through the photoreal CRT look by default (`--look scope`: RGB via
//! `ScopeSim::with_look` + `render_rgb` + `save_png_rgb`), or as the grayscale
//! self-test raster with `--look oracle` (`render` + `save_png`, the pre-CRT
//! behaviour). With `--video` every rendered frame is also streamed to ffmpeg
//! (RGB24 for the scope look, gray8 for the oracle), which encodes the whole run
//! as an H.264 MP4. This is the no-hardware entry point: any stereo WAV
//! (left = X, right = Y) can be inspected exactly as a scope would show it.
//!
//! Exit codes: `0` success, `2` bad command line, `1` I/O or unknown profile.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use owb_sim::{CrtLook, ScopeProfile, ScopeSim};

use crate::wav::read_wav;

use super::args::{
    frame_len, option_value, parse_frames, parse_rate, refuse_overwriting, Fail, Look,
};
use super::pipeline::{check_image, render_frame, save_frame, PipeSubject, VideoPipe};

/// Frame rate used when `--fps` is not given.
const DEFAULT_FPS: f64 = 60.0;

/// Usage text for `--help` and argument errors.
fn usage() -> &'static str {
    "usage: owb sim <wav> [--profile <name>] [--fps <hz>] --out <file.png>\n\
     \x20              [--frames K] [--look <scope|oracle>] [--video <file.mp4>]\n\n\
     Plays a stereo WAV (left = X, right = Y) through the virtual scope and writes\n\
     the last processed frame as a PNG — the photoreal CRT look as an RGB PNG by\n\
     default, the grayscale oracle raster with --look oracle.\n\n\
     options:\n  \
     --profile <name>  scope preset, default ideal-dc\n  \
     --fps <hz>        frame rate of the simulated stream, default 60\n  \
     --out <file.png>  PNG to write (required)\n  \
     --frames <K>      process at most the first K frames (default: all)\n  \
     --look <name>     scope (photoreal RGB, default) or oracle (grayscale)\n  \
     --video <mp4>     also encode every rendered frame to an H.264 MP4 (ffmpeg)"
}

/// What a successful run did; printed as a single line.
#[derive(Debug)]
struct Summary {
    /// Frames actually sent through the simulator.
    processed: usize,
    /// Frames the file holds.
    total: usize,
    /// Samples per frame, `n = round(fs / fps)`.
    frame_len: u32,
    /// Stream rate — the WAV's rate.
    fs: f64,
    profile: String,
    /// Raster edge of the written PNG.
    res: u32,
    out: PathBuf,
    /// MP4 written alongside the PNG, if `--video` was given.
    video: Option<PathBuf>,
}

/// `""` for one, `"s"` for many — the summary lines pluralise (issue #83).
fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "owb sim: {}/{} frame{} of {} samples @ {} Hz, profile {} -> {} ({}x{})",
            self.processed,
            self.total,
            plural(self.total),
            self.frame_len,
            self.fs,
            self.profile,
            self.out.display(),
            self.res,
            self.res
        )?;
        if let Some(video) = &self.video {
            write!(f, " + {}", video.display())?;
        }
        Ok(())
    }
}

/// Parsed command line.
struct Args {
    wav: PathBuf,
    profile: String,
    fps: f64,
    out: PathBuf,
    /// `--frames K`: cap on processed frames.
    frames: Option<usize>,
    /// `--look <scope|oracle>`: which raster the simulator produces.
    look: Look,
    /// `--video <file.mp4>`: stream every rendered frame to ffmpeg.
    video: Option<PathBuf>,
}

fn parse_args(args: &[String]) -> Result<Args, Fail> {
    let mut wav: Option<PathBuf> = None;
    let mut profile: Option<String> = None;
    let mut fps = DEFAULT_FPS;
    let mut out: Option<PathBuf> = None;
    let mut frames: Option<usize> = None;
    let mut look = Look::Scope;
    let mut video: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let raw = args[i].clone();
        i += 1;
        // `--name=value` splits into flag + inline value; a bare path that happens
        // to contain '=' is left whole because only long options split.
        let (flag, inline) = match raw.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (raw.clone(), None),
        };

        match flag.as_str() {
            "--profile" => profile = Some(option_value(args, &mut i, inline, "--profile")?),
            "--fps" => {
                let v = option_value(args, &mut i, inline, "--fps")?;
                fps = parse_rate(&v, "--fps")?;
            }
            "--out" => out = Some(PathBuf::from(option_value(args, &mut i, inline, "--out")?)),
            "--frames" => {
                let v = option_value(args, &mut i, inline, "--frames")?;
                frames = Some(parse_frames(&v)?);
            }
            "--look" => {
                let v = option_value(args, &mut i, inline, "--look")?;
                look = Look::parse(&v)?;
            }
            "--video" => {
                video = Some(PathBuf::from(option_value(
                    args, &mut i, inline, "--video",
                )?));
            }
            other if other.len() > 1 && other.starts_with('-') => {
                return Err(Fail::usage(format!("unknown option {other:?}")));
            }
            _ => {
                if wav.is_some() {
                    return Err(Fail::usage(format!("unexpected extra argument {raw:?}")));
                }
                wav = Some(PathBuf::from(&raw));
            }
        }
    }

    let wav = match wav {
        Some(p) if p.as_os_str().is_empty() => {
            return Err(Fail::usage("<wav> must not be empty"));
        }
        Some(p) => p,
        None => return Err(Fail::usage("missing <wav> argument")),
    };
    let out = match out {
        Some(p) if p.as_os_str().is_empty() => return Err(Fail::usage("--out must not be empty")),
        Some(p) => p,
        None => return Err(Fail::usage("missing --out <file.png>")),
    };
    let video = match video {
        Some(p) if p.as_os_str().is_empty() => {
            return Err(Fail::usage("--video must not be empty"));
        }
        other => other,
    };
    // `--out`/`--video` equal to the input would replace the WAV with the picture and exit 0
    // (issue #60); refuse before the read.
    refuse_overwriting(
        &wav,
        &[
            ("--out", Some(out.as_path())),
            ("--video", video.as_deref()),
        ],
    )?;

    Ok(Args {
        wav,
        profile: profile.unwrap_or_else(|| ScopeProfile::ideal_dc().name),
        fps,
        out,
        frames,
        look,
        video,
    })
}

/// Sample rate from a WAV header, without decoding the samples.
///
/// The frame size is `round(fs / fps)` and `read_wav` needs it up front, so the
/// rate has to be known before the read. `hound` is already a dependency of the CLI.
fn wav_sample_rate(path: &Path) -> Result<f64, Fail> {
    let reader = hound::WavReader::open(path)
        .map_err(|e| Fail::failed(format!("cannot read {}: {e}", path.display())))?;
    let fs = reader.spec().sample_rate as f64;
    if fs <= 0.0 {
        return Err(Fail::failed(format!(
            "{}: WAV header has an invalid sample rate ({fs} Hz)",
            path.display()
        )));
    }
    Ok(fs)
}

/// Do the work; `Err` carries the exit code and the message.
fn execute(args: &[String]) -> Result<Summary, Fail> {
    let args = parse_args(args)?;

    let mut profile = match ScopeProfile::by_name(&args.profile) {
        Some(p) => p,
        None => {
            let known: Vec<String> = ScopeProfile::presets()
                .into_iter()
                .map(|p| p.name)
                .collect();
            return Err(Fail::failed(format!(
                "unknown profile {:?}; known profiles: {}",
                args.profile,
                known.join(", ")
            )));
        }
    };

    let rate = wav_sample_rate(&args.wav)?;
    let n = frame_len(rate, args.fps, "file")?;

    let (frames, fs) = read_wav(&args.wav, n)
        .map_err(|e| Fail::failed(format!("cannot read {}: {e}", args.wav.display())))?;
    if frames.is_empty() {
        return Err(Fail::failed(format!(
            "{} holds no audio frames",
            args.wav.display()
        )));
    }

    let total = frames.len();
    let processed = args.frames.map_or(total, |k| k.min(total));

    // The frame stream is the file's stream: hand the profile that rate so the
    // analog chain derives its filters and clock against the rate it really sees.
    // `--look scope` builds the tube from `CrtLook::default()`; `--look oracle`
    // is `ScopeSim::new`, the grayscale self-test raster.
    profile.fs = fs;
    let mut sim = match args.look {
        Look::Scope => ScopeSim::with_look(&profile, CrtLook::default()),
        Look::Oracle => ScopeSim::new(&profile),
    };

    // The MP4 is streamed frame by frame, so the encoder starts before the
    // first render and is reaped after the last one. `sim.res` is known here.
    let mut video = match &args.video {
        Some(path) => Some(VideoPipe::spawn(
            path,
            sim.res,
            args.fps,
            args.look,
            PipeSubject::Simulator,
        )?),
        None => None,
    };

    let mut image = Vec::new();
    for frame in frames.iter().take(processed) {
        image = render_frame(&mut sim, frame, args.look);
        if let Some(pipe) = video.as_mut() {
            pipe.write_frame(&image)?;
        }
    }
    // `save_png` / `save_png_rgb` assert the buffer size; fail as an error
    // instead of a panic.
    check_image(&image, sim.res, args.look)?;

    // Finalise the MP4 before the PNG: a failing encoder should not leave a
    // "successful" PNG behind, and ffmpeg gets to exit while the run is hot.
    if let Some(pipe) = video {
        pipe.finish()?;
    }

    save_frame(&args.out, sim.res, args.look, &image)?;

    Ok(Summary {
        processed,
        total,
        frame_len: n,
        fs,
        profile: profile.name,
        res: sim.res,
        out: args.out,
        video: args.video,
    })
}

pub fn run(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    match execute(args) {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(fail) => {
            eprintln!("owb sim: {}", fail.msg);
            if fail.code == 2 {
                eprintln!("{}", usage());
            }
            ExitCode::from(fail.code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hound::{SampleFormat, WavSpec, WavWriter};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// `\x89PNG\r\n\x1a\n`.
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// Temp files named with the process id, removed when the guard drops.
    struct Scratch {
        base: String,
        paths: Vec<PathBuf>,
    }

    impl Scratch {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            Self {
                base: format!("owb-cli-sim-{}-{seq}-{tag}", std::process::id()),
                paths: Vec::new(),
            }
        }

        /// A fresh unique path with `ext`, registered for cleanup.
        fn path(&mut self, ext: &str) -> PathBuf {
            let mut p = std::env::temp_dir();
            p.push(format!("{}-{}.{ext}", self.base, self.paths.len()));
            self.paths.push(p.clone());
            p
        }

        /// A fresh unique directory, registered for cleanup. A path that names a
        /// directory is how the `--video` failure test makes ffmpeg fail.
        fn dir(&mut self) -> PathBuf {
            let mut p = std::env::temp_dir();
            p.push(format!("{}-dir-{}", self.base, self.paths.len()));
            std::fs::create_dir_all(&p).expect("create scratch dir");
            self.paths.push(p.clone());
            p
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            for p in &self.paths {
                let _ = std::fs::remove_file(p);
                let _ = std::fs::remove_dir(p);
            }
        }
    }

    /// `run`/`execute` take `&[String]`; keep the call sites readable.
    fn args(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    /// Std has no `PartialEq` for `ExitCode`, so compare the platform rendering.
    fn assert_exit(code: ExitCode, want: u8) {
        assert_eq!(
            format!("{code:?}"),
            format!("{:?}", ExitCode::from(want)),
            "expected exit code {want}, got {code:?}"
        );
    }

    /// A tiny 24-bit stereo WAV: `frames * n` samples of a two-tone Lissajous.
    fn write_test_wav(path: &Path, rate: u32, frames: usize, n: usize) {
        let spec = WavSpec {
            channels: 2,
            sample_rate: rate,
            bits_per_sample: 24,
            sample_format: SampleFormat::Int,
        };
        let mut writer = WavWriter::create(path, spec).expect("create test wav");
        for k in 0..frames * n {
            let t = k as f64 / rate as f64;
            let x = (std::f64::consts::TAU * 440.0 * t).sin() * 0.8;
            let y = (std::f64::consts::TAU * 660.0 * t + 0.5).sin() * 0.6;
            writer
                .write_sample::<i32>((x * 8_388_607.0).round() as i32)
                .expect("write x");
            writer
                .write_sample::<i32>((y * 8_388_607.0).round() as i32)
                .expect("write y");
        }
        writer.finalize().expect("finalize test wav");
    }

    /// Read a written PNG and check its signature; returns the bytes.
    fn read_png(path: &Path) -> Vec<u8> {
        let bytes = std::fs::read(path)
            .unwrap_or_else(|e| panic!("{} is not readable: {e}", path.display()));
        assert!(
            bytes.len() >= 33,
            "{} is too short to be a PNG ({} bytes)",
            path.display(),
            bytes.len()
        );
        assert_eq!(
            &bytes[..8],
            &PNG_MAGIC,
            "{} does not start with the PNG signature",
            path.display()
        );
        assert_eq!(
            &bytes[12..16],
            b"IHDR",
            "{}: first chunk must be IHDR",
            path.display()
        );
        bytes
    }

    /// Width/height from the IHDR chunk.
    fn png_size(bytes: &[u8]) -> (u32, u32) {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        (w, h)
    }

    /// Bit depth per channel from the IHDR chunk (byte 24).
    fn png_bit_depth(bytes: &[u8]) -> u8 {
        bytes[24]
    }

    /// Colour type from the IHDR chunk (byte 25): 0 = gray, 2 = RGB, 6 = RGBA.
    ///
    /// `owb-cli` has no PNG decoder of its own (no `png` dependency), and IHDR
    /// is the authoritative statement of the file's pixel format: the encoder in
    /// `owb_sim::render` writes the bytes it is given verbatim, which the
    /// `owb-sim` tests decode and compare.
    fn png_color_type(bytes: &[u8]) -> u8 {
        bytes[25]
    }

    /// The brightest pixel of an RGB8 buffer as `(r, g, b)`.
    fn brightest_pixel(rgb: &[u8]) -> (u8, u8, u8) {
        assert_eq!(
            rgb.len() % 3,
            0,
            "an RGB8 buffer is a whole number of pixels"
        );
        let mut best = (0u8, 0u8, 0u8);
        let mut best_sum = 0u32;
        for px in rgb.chunks_exact(3) {
            let sum = u32::from(px[0]) + u32::from(px[1]) + u32::from(px[2]);
            if sum > best_sum {
                best_sum = sum;
                best = (px[0], px[1], px[2]);
            }
        }
        best
    }

    /// The look the CLI builds for `--look scope`, rendering frame 0 of `wav`
    /// in `n`-sample frames: the pixels behind the RGB PNG.
    fn scope_image(wav: &Path, n: usize) -> Vec<u8> {
        let (frames, fs) = read_wav(wav, n as u32).expect("read the test WAV for the green check");
        let mut profile = ScopeProfile::ideal_dc();
        profile.fs = fs;
        let mut sim = ScopeSim::with_look(&profile, CrtLook::default());
        sim.render_rgb(&frames[0])
    }

    #[test]
    fn sim_wav_to_png_writes_valid_png() {
        let mut scratch = Scratch::new("png");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        write_test_wav(&wav, 24_000, 3, 400);

        let code = run(&args(&[
            wav.to_str().unwrap(),
            "--profile",
            "tek-2205-like",
            "--fps",
            "60",
            "--out",
            out.to_str().unwrap(),
        ]));

        assert_exit(code, 0);
        let bytes = read_png(&out);
        assert_eq!(
            png_size(&bytes),
            (1024, 1024),
            "raster edge must be ScopeProfile::res"
        );
        assert_eq!(
            png_color_type(&bytes),
            2,
            "the default --look scope writes an RGB PNG, not the grayscale oracle"
        );
        assert_eq!(png_bit_depth(&bytes), 8, "8 bits per channel");
        assert!(
            bytes.len() > 1_000,
            "PNG must carry image data, got {} bytes",
            bytes.len()
        );
    }

    #[test]
    fn sim_defaults_are_ideal_dc_at_60_fps() {
        let mut scratch = Scratch::new("defaults");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        write_test_wav(&wav, 48_000, 2, 800);

        let summary = execute(&args(&[
            wav.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("the defaults must parse and render");

        assert_eq!(summary.profile, "ideal-dc", "profile defaults to ideal-dc");
        assert_eq!(summary.frame_len, 800, "n = round(48000 / 60)");
        assert_eq!(summary.fs, 48_000.0, "the stream runs at the file's rate");
        assert_eq!(summary.total, 2);
        assert_eq!(summary.processed, 2, "no --frames means every frame");
        assert_eq!(summary.out, out);
        assert_eq!(
            summary.to_string().lines().count(),
            1,
            "summary is one line"
        );
        read_png(&out);
    }

    #[test]
    fn sim_frames_cap_limits_processed_frames() {
        let mut scratch = Scratch::new("cap");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        write_test_wav(&wav, 24_000, 5, 400);

        let summary = execute(&args(&[
            wav.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--frames",
            "2",
        ]))
        .expect("--frames 2 must run");

        assert_eq!(summary.total, 5, "the file still holds five frames");
        assert_eq!(summary.processed, 2, "--frames K caps the processed frames");
        read_png(&out);
    }

    #[test]
    fn sim_unknown_profile_exits_nonzero() {
        let mut scratch = Scratch::new("profile");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        write_test_wav(&wav, 24_000, 1, 400);

        let argv = args(&[
            wav.to_str().unwrap(),
            "--profile",
            "no-such-scope",
            "--out",
            out.to_str().unwrap(),
        ]);

        assert_exit(run(&argv), 1);
        assert!(!out.exists(), "a failed run must not leave a PNG behind");

        let fail = execute(&argv).expect_err("an unknown profile must be an error");
        assert_eq!(fail.code, 1, "unknown profile is an exit-1 failure");
        assert!(
            fail.msg.contains("no-such-scope"),
            "message names the profile: {}",
            fail.msg
        );
        assert!(
            fail.msg.contains("ideal-dc"),
            "message lists the known profiles: {}",
            fail.msg
        );
    }

    #[test]
    fn sim_bad_arguments_exit_2() {
        let mut scratch = Scratch::new("usage");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        write_test_wav(&wav, 24_000, 1, 400);
        let (w, o) = (wav.to_str().unwrap(), out.to_str().unwrap());

        let cases: [(&str, Vec<String>); 8] = [
            ("missing <wav>", args(&["--out", o])),
            ("missing --out", args(&[w, "--profile", "ideal-dc"])),
            ("unknown option", args(&[w, "--out", o, "--bogus"])),
            ("extra positional", args(&[w, o])),
            ("--frames 0", args(&[w, "--out", o, "--frames", "0"])),
            (
                "--frames not a number",
                args(&[w, "--out", o, "--frames", "many"]),
            ),
            ("--fps 0", args(&[w, "--out", o, "--fps", "0"])),
            (
                "--fps not a number",
                args(&[w, "--out", o, "--fps", "fast"]),
            ),
        ];

        for (what, argv) in cases {
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
            assert_exit(run(&argv), 2);
        }
        assert!(!out.exists(), "no PNG for any bad command line");
    }

    #[test]
    fn sim_missing_file_is_exit_1_not_panic() {
        let mut scratch = Scratch::new("missing");
        let wav = scratch.path("wav"); // registered, never created
        let out = scratch.path("png");

        let argv = args(&[wav.to_str().unwrap(), "--out", out.to_str().unwrap()]);
        assert_exit(run(&argv), 1);
        assert!(!out.exists());

        let fail = execute(&argv).expect_err("a missing WAV must be an error, not a panic");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("cannot read"),
            "message explains the failure: {}",
            fail.msg
        );
    }

    #[test]
    fn sim_empty_wav_is_exit_1() {
        let mut scratch = Scratch::new("empty");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        write_test_wav(&wav, 24_000, 0, 400); // header only, no samples

        let argv = args(&[wav.to_str().unwrap(), "--out", out.to_str().unwrap()]);
        assert_exit(run(&argv), 1);
        assert!(!out.exists(), "no frames means no PNG");

        let fail = execute(&argv).expect_err("a WAV without samples must be an error");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg.contains("no audio"),
            "message explains the failure: {}",
            fail.msg
        );
    }

    /// ffmpeg on PATH? The video tests skip when the encoder is not installed.
    fn ffmpeg_available() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Read a written MP4, check the `ftyp` box and the closed `moov`; returns
    /// the bytes. `ftyp` is the first box (4-byte size, then the tag) and a
    /// finalised file always carries `moov` — ffmpeg writes it last when
    /// streaming, so its presence proves stdin was closed and the process
    /// reaped.
    fn read_mp4(path: &Path) -> Vec<u8> {
        let bytes = std::fs::read(path)
            .unwrap_or_else(|e| panic!("{} is not readable: {e}", path.display()));
        assert!(
            bytes.len() > 32,
            "{} is too short to be an MP4 ({} bytes)",
            path.display(),
            bytes.len()
        );
        assert_eq!(
            &bytes[4..8],
            b"ftyp",
            "{} does not start with an MP4 ftyp box",
            path.display()
        );
        assert!(
            bytes.windows(4).any(|w| w == b"moov"),
            "{} has no moov box: ffmpeg did not finalise the container",
            path.display()
        );
        bytes
    }

    #[test]
    fn sim_video_writes_mp4_and_still_writes_the_png() {
        if !ffmpeg_available() {
            eprintln!("skipping sim_video_writes_mp4_and_still_writes_the_png: no ffmpeg");
            return;
        }
        let mut scratch = Scratch::new("video");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        let mp4 = scratch.path("mp4");
        write_test_wav(&wav, 24_000, 3, 400);

        let summary = execute(&args(&[
            wav.to_str().unwrap(),
            "--fps",
            "60",
            "--out",
            out.to_str().unwrap(),
            "--video",
            mp4.to_str().unwrap(),
        ]))
        .expect("--video must write an MP4");

        assert_eq!(summary.processed, 3, "all three frames go to the encoder");
        assert_eq!(
            summary.video,
            Some(mp4.clone()),
            "the summary names the MP4"
        );
        assert!(
            summary.to_string().contains(&mp4.display().to_string()),
            "the summary line must mention the MP4: {summary}"
        );
        assert_eq!(summary.to_string().lines().count(), 1);

        // The PNG path is untouched by --video.
        read_png(&out);
        let bytes = read_mp4(&mp4);
        assert!(
            bytes.len() > 1_000,
            "the MP4 must carry encoded frames, got {} bytes",
            bytes.len()
        );
    }

    #[test]
    fn sim_video_bad_values_are_exit_2() {
        let mut scratch = Scratch::new("video-usage");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        write_test_wav(&wav, 24_000, 1, 400);
        let (w, o) = (wav.to_str().unwrap(), out.to_str().unwrap());

        let cases: [(&str, Vec<String>); 2] = [
            ("dangling --video", args(&[w, "--out", o, "--video"])),
            ("empty --video", args(&[w, "--out", o, "--video", ""])),
        ];

        for (what, argv) in cases {
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
            assert_exit(run(&argv), 2);
        }
        assert!(!out.exists(), "no PNG for a bad --video command line");
    }

    #[test]
    fn sim_video_failure_is_exit_1_not_panic() {
        if !ffmpeg_available() {
            eprintln!("skipping sim_video_failure_is_exit_1_not_panic: no ffmpeg");
            return;
        }
        let mut scratch = Scratch::new("video-fail");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        let dir = scratch.dir(); // a directory where the MP4 should go
        write_test_wav(&wav, 24_000, 2, 400);

        let argv = args(&[
            wav.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--video",
            dir.to_str().unwrap(),
        ]);

        assert_exit(run(&argv), 1);
        let fail = execute(&argv).expect_err("ffmpeg cannot write an MP4 over a directory");
        assert_eq!(fail.code, 1, "a failing encoder is an exit-1 failure");
        assert!(
            fail.msg.contains("ffmpeg"),
            "message names the encoder: {}",
            fail.msg
        );
    }

    #[test]
    fn sim_default_look_writes_an_rgb_png_with_a_green_trace() {
        let mut scratch = Scratch::new("look-scope");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        write_test_wav(&wav, 24_000, 1, 400);

        let summary = execute(&args(&[
            wav.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("the default look must render");
        assert_eq!(summary.processed, 1);

        let bytes = read_png(&out);
        assert_eq!(png_size(&bytes), (1024, 1024));
        assert_eq!(
            png_color_type(&bytes),
            2,
            "the default look writes RGB (3 bytes/px), not a grayscale PNG"
        );
        assert_eq!(png_bit_depth(&bytes), 8);
        assert!(
            bytes.len() > 1_000,
            "the RGB PNG must carry the CRT picture, got {} bytes",
            bytes.len()
        );

        // The pixels behind it: `--look scope` is `with_look(.., CrtLook::default())`
        // -> `render_rgb` on the WAV's frame 0, and that trace must be P31 green.
        let img = scope_image(&wav, 400);
        assert_eq!(img.len(), 3 * 1024 * 1024, "RGB8 at the look's 1024 raster");
        let (r, g, b) = brightest_pixel(&img);
        assert!(
            g > r && g > b,
            "the brightest trace pixel must be P31 green, got ({r}, {g}, {b})"
        );
    }

    #[test]
    fn sim_look_oracle_keeps_the_grayscale_png_and_the_summary() {
        let mut scratch = Scratch::new("look-oracle");
        let wav = scratch.path("wav");
        let gray_out = scratch.path("png");
        let rgb_out = scratch.path("png");
        write_test_wav(&wav, 24_000, 2, 400);

        let gray = execute(&args(&[
            wav.to_str().unwrap(),
            "--look",
            "oracle",
            "--out",
            gray_out.to_str().unwrap(),
        ]))
        .expect("--look oracle must render");
        let bytes = read_png(&gray_out);
        assert_eq!(
            png_color_type(&bytes),
            0,
            "--look oracle writes the grayscale self-test raster"
        );
        assert_eq!(png_bit_depth(&bytes), 8);
        assert!(bytes.len() > 500, "the oracle PNG must carry the trace");

        let rgb = execute(&args(&[
            wav.to_str().unwrap(),
            "--out",
            rgb_out.to_str().unwrap(),
        ]))
        .expect("the default look must render");
        assert_eq!(
            png_color_type(&read_png(&rgb_out)),
            2,
            "the default stays RGB"
        );

        // `--look` only changes the raster, never the summary line.
        let head = |s: &str| s.split(" -> ").next().unwrap_or_default().to_string();
        assert_eq!(
            head(&gray.to_string()),
            head(&rgb.to_string()),
            "the summary prefix must not mention the look"
        );
    }

    #[test]
    fn sim_look_bogus_is_exit_2() {
        let mut scratch = Scratch::new("look-bogus");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        write_test_wav(&wav, 24_000, 1, 400);
        let (w, o) = (wav.to_str().unwrap(), out.to_str().unwrap());

        let cases: [(&str, &str); 3] = [
            ("unknown look", "bogus"),
            ("empty look", ""),
            ("look names are lowercase", "Oracle"),
        ];

        for (what, value) in cases {
            let argv = args(&[w, "--out", o, "--look", value]);
            let fail = execute(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
            assert!(
                fail.msg.contains("--look"),
                "{what}: message names the option: {}",
                fail.msg
            );
            assert!(
                fail.msg.contains("scope") && fail.msg.contains("oracle"),
                "{what}: message lists both looks: {}",
                fail.msg
            );
            assert_exit(run(&argv), 2);
        }
        assert!(!out.exists(), "a bad --look must not write a PNG");
    }

    #[test]
    fn sim_look_scope_video_is_an_rgb_mp4() {
        if !ffmpeg_available() {
            eprintln!("skipping sim_look_scope_video_is_an_rgb_mp4: no ffmpeg");
            return;
        }
        let mut scratch = Scratch::new("look-video");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        let mp4 = scratch.path("mp4");
        write_test_wav(&wav, 24_000, 3, 400);

        let summary = execute(&args(&[
            wav.to_str().unwrap(),
            "--fps",
            "60",
            "--out",
            out.to_str().unwrap(),
            "--video",
            mp4.to_str().unwrap(),
        ]))
        .expect("--video with the default look must encode");

        assert_eq!(summary.processed, 3, "three RGB frames go to the encoder");
        read_png(&out);
        let bytes = read_mp4(&mp4);
        assert!(
            bytes.len() > 1_000,
            "the RGB MP4 must carry encoded frames, got {} bytes",
            bytes.len()
        );
    }

    #[test]
    fn issue_60_sim_refuses_to_overwrite_its_input() {
        // `owb sim x.wav --out x.wav` replaced the input WAV with a PNG and exited 0
        // (issue #60): the picture (and the video) must never be written over the source.
        let mut scratch = Scratch::new("clobber");
        let wav = scratch.path("wav");
        let other = scratch.path("png");
        write_test_wav(&wav, 24_000, 1, 400);
        let before = std::fs::read(&wav).expect("the test WAV reads");
        let w = wav.to_str().unwrap().to_string();
        let o = other.to_str().unwrap().to_string();

        for (what, argv) in [
            ("--out", args(&[&w, "--out", &w])),
            ("--video", args(&[&w, "--out", &o, "--video", &w])),
        ] {
            let fail = execute(&argv).expect_err("an output equal to the input must be refused");
            assert_eq!(fail.code, 2, "{what}: a usage error, not a write");
            assert!(
                fail.msg.contains("would overwrite the input file") && fail.msg.contains(&w),
                "{what}: the message names the option and the source: {}",
                fail.msg
            );
            assert_exit(run(&argv), 2);
        }

        assert_eq!(
            std::fs::read(&wav).expect("the source still reads"),
            before,
            "the input WAV must be untouched"
        );
        assert!(
            !other.exists(),
            "a refused run must not write the other output"
        );
    }

    // ---- issues #83 / #84: the summary pluralises, the usage brackets optionals ----

    #[test]
    fn issue_83_sim_summary_pluralises_the_frame_count() {
        // `owb sim` printed "1 frames of 1600 samples" for a one-frame file (issue #83).
        let mut scratch = Scratch::new("plural");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        write_test_wav(&wav, 48_000, 1, 800);

        let summary = execute(&args(&[
            wav.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("a one-frame WAV must simulate");
        assert_eq!((summary.processed, summary.total), (1, 1));
        let text = summary.to_string();
        assert!(
            text.contains("1/1 frame of 800 samples"),
            "one frame reads as `1/1 frame of …`: {text}"
        );
        assert!(
            !text.contains("frame s"),
            "no space before the plural: {text}"
        );

        // Two frames keep the plural.
        let wav2 = scratch.path("wav");
        let out2 = scratch.path("png");
        write_test_wav(&wav2, 48_000, 3, 800);
        let two = execute(&args(&[
            wav2.to_str().unwrap(),
            "--out",
            out2.to_str().unwrap(),
            "--frames",
            "2",
        ]))
        .expect("--frames 2 must simulate");
        assert!(
            two.to_string().contains("2/3 frames of 800 samples"),
            "many frames read as `2/3 frames of …`: {two}"
        );
    }

    #[test]
    fn issue_84_usage_brackets_the_optional_flags() {
        // `usage: owb sim <wav> --profile <name> --fps <hz> --out <file.png>` claimed two
        // optional flags were mandatory, while the options block below it says both have
        // defaults (issue #84). Every command brackets what it may default.
        let text = usage();
        assert!(
            text.contains("owb sim <wav> [--profile <name>] [--fps <hz>] --out <file.png>"),
            "the usage line brackets --profile and --fps: {text}"
        );
        assert!(
            !text.contains("<wav> --profile"),
            "no optional flag may sit un-bracketed after <wav>: {text}"
        );
        // The options block still documents both defaults, so the usage line and the
        // details cannot drift apart again.
        assert!(text.contains("default ideal-dc"), "{text}");
        assert!(text.contains("default 60"), "{text}");
        // `--out` is genuinely required and stays un-bracketed.
        assert!(!text.contains("[--out"), "the PNG is required: {text}");
        // And the file really renders with neither flag given.
        let mut scratch = Scratch::new("usage-optional");
        let wav = scratch.path("wav");
        let out = scratch.path("png");
        write_test_wav(&wav, 24_000, 1, 400);
        execute(&args(&[
            wav.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ]))
        .expect("the bracketed flags really are optional");
    }
}
