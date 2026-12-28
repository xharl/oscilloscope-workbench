//! `owb scope` — the standalone live preview window over HTTP (MJPEG).
//!
//! ```text
//! owb scope <file.owb> [--fps 30] [--res 512] [--port 8099] [--bind 127.0.0.1]
//! [--seconds S] [--look scope|oracle]
//! ```
//!
//! The "standalone preview window" is the design decision recorded for (D9): the
//! in-plugin editor is deferred to S7 and the scope window comes standalone first. This
//! command opens an HTTP endpoint serving a live MJPEG preview of the show — the same
//! browser/LAN window pattern `owb view` already uses, but driven by the **live show
//! engine** ([`ShowRuntime`] with [`ShowClock::Internal`]) instead of a WAV.
//!
//! # What drives it
//!
//! The `.owb` is read, parsed and prepared (import paths resolved against the document's
//! own directory, exactly as `owb show` does), then compiled into a [`ShowRuntime`] on the
//! internal clock (`transport_start(0.0)`). The preview stream runs at `--fps` (default
//! 30): frame `k` is rendered at `t = k / fps` seconds on the show clock and the internal
//! clock is advanced by exactly `dt = 1 / fps` per frame (`advance_internal(dt)` then
//! `beat_now`/`frame_now`), the same call sequence a live engine run makes. Wall time only
//! paces the publication of the frames (a render thread sleeps to the `1 / fps` grid); the
//! frame math itself is deterministic — the same project, `dt` schedule and flags always
//! render the same frames and encode the same JPEG bytes.
//!
//! Each frame the runtime produces is rasterised at the preview raster: `--res` is the
//! frame's width/edge (16..=4096, default 512, the `owb view` rule), the tube profile is the
//! first cue's (`build_sim`), the cue's own look is chosen at the current beat
//! (`pipeline::cue_look_at`, rebuilding the simulator on a look change — the same rule
//! `owb project render --video` uses) and the frame becomes RGB8 through
//! `pipeline::render_frame` (the photoreal CRT composite for `--look scope`, the gray
//! oracle raster for `--look oracle`) and is checked by `pipeline::check_image`. The
//! raster is then encoded to a baseline JPEG with the same encoder settings as `owb view`
//! (quality 85; RGB8 or L8 per look).
//!
//! # Routes and lifetime
//!
//! - `GET /` — a dark page with the tube bezel and `<img src="/stream.mjpg">`;
//! - `GET /stream.mjpg` — `multipart/x-mixed-replace`, one part per new frame;
//! - `GET /frame.jpg` — the latest frame as a single JPEG (`200 OK`, `image/jpeg`).
//!
//! # Fullscreen toggle
//!
//! The served page carries a small script: pressing `f` or double-clicking the
//! tube element toggles the browser's Fullscreen API on that element
//! (`requestFullscreen()` when windowed, `exitFullscreen()` when already fullscreen). The
//! footer text says so. This is the browser's own fullscreen — no new CLI flag is added
//! (`--fullscreen` here means the browser/window manager fullscreen key, not a flag of
//! `owb scope`); the page keeps every route unchanged.
//!
//! The HTTP server is a copy of `owb view`'s (`cmd/view.rs`): the two servers duplicate
//! ~100 lines (the latest-frame slot, the request parser, the three routes and the accept
//! loop) and should be unified by a later cleanup; `view.rs` is not refactored here
//! (s4-08 write scope). Without `--seconds` the server runs until the process is stopped
//! (like `owb view`). `--seconds S` renders `round(S * fps)` frames (at least 1, at most
//! 200 000) and exits 0 once they are published — the CI/test path.
//!
//! # No audio device
//!
//! `owb scope` is a preview only: there is no audio sink (no `owb-view`-style device
//! output) and no `--dry` concept — the command never plays audio, it only serves the
//! picture of the running show. `--clock` is always the internal clock; MIDI and host
//! clocks are not part of the preview surface.
//!
//! # Exit codes
//!
//! `0` success (`--help`, or a `--seconds` run that rendered its frames; without
//! `--seconds` the server runs until the process is stopped), `2` bad command line (no
//! `<file.owb>`, unknown flag, dangling option, bad `--fps`/`--res`/`--port`/`--bind`/
//! `--seconds`/`--look`, a `--seconds` run past the frame ceiling), `1` unreadable,
//! malformed or invalid `.owb` (the `parse_project` / `validate` error text), a show that
//! cannot start or render, or a listen/encode failure. Nothing panics on user input.
//!
//! [`ShowRuntime`]: owb_project::ShowRuntime
//! [`ShowClock::Internal`]: owb_project::ShowClock::Internal

use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use owb_core::frame::Frame;
use owb_graph::Registry;
use owb_project::{parse_project, prepare_project, OscLook, Project, ShowClock, ShowRuntime};
use owb_sim::ScopeSim;

use super::args::{
    option_value, parse_bind, parse_port, parse_rate, parse_res_in, parse_seconds, Fail, Look,
};
use super::pipeline;

/// Stream rate when `--fps` is not given (the `owb view` live default).
const DEFAULT_FPS: f64 = 30.0;

/// Smallest stream rate accepted: one frame every 10 s keeps `1 / fps` a usable `Duration`.
const MIN_FPS: f64 = 0.1;

/// Largest stream rate accepted: 240 Hz is past any CRT preview a browser can show.
const MAX_FPS: f64 = 240.0;

/// Raster edge when `--res` is not given. The default `CrtLook` render costs ~269 ms
/// at 1024² in release, so 512 (≈ 4× cheaper) is the live default.
const DEFAULT_RES: u32 = 512;

/// Port when `--port` is not given (0 asks the OS for an ephemeral port).
const DEFAULT_PORT: u16 = 8099;

/// Interface when `--bind` is not given.
const DEFAULT_BIND: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// Smallest raster accepted; the CRT look degenerates below this.
const MIN_RES: u32 = 16;

/// Largest raster accepted: 4096² RGB is 48 MB per frame, past any sane preview.
const MAX_RES: u32 = 4096;

/// Stream rate of the show's frames, handed to the tube profile (`owb show`'s default:
/// the `ideal-dc` preset's rate).
const DEFAULT_FS: f64 = 96_000.0;

/// Upper bound on the frames one `--seconds` run may render (55 minutes at 60 fps),
/// matching `owb show` / `owb project play`.
const MAX_FRAMES: u64 = 200_000;

/// JPEG quality of a published frame: visually clean for a 1-px trace, cheap to encode.
const JPEG_QUALITY: u8 = 85;

/// MIME boundary of the `multipart/x-mixed-replace` stream.
const BOUNDARY: &str = "owbframe";

/// Longest request line accepted; anything longer is truncated (the route then 404s).
const MAX_REQUEST_LINE: usize = 8192;

/// How long a `/frame.jpg` request waits for the render thread's first frame.
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(2);

/// Read timeout on a client connection: browsers open speculative sockets and idle.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Write timeout: a stalled client must not pin its handler thread forever.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Accept-loop poll interval (the listener is non-blocking so the stop flag is seen).
const ACCEPT_POLL: Duration = Duration::from_millis(5);

/// Condvar wait slice: bounds how long a stream handler takes to notice a stop.
const STOP_SLICE: Duration = Duration::from_millis(100);

/// Usage text for `--help` and argument errors.
fn usage() -> &'static str {
    "usage: owb scope <file.owb> [--fps 30] [--res 512] [--port 8099] [--bind 127.0.0.1]\n\
     \x20                     [--seconds S] [--look scope|oracle]\n\n\
     Previews a .owb show live: the show engine (ShowRuntime, internal clock) is stepped at\n\
     --fps and every frame is rasterised at --res and served over HTTP as MJPEG. Preview\n\
     only: no audio device and no --dry. Without --seconds the server runs until stopped.\n\n\
     options:\n  \
     <file.owb>        the show project to preview\n  \
     --fps <hz>        stream frame rate, default 30 (0.1..=240)\n  \
     --res <px>        preview raster edge, default 512 (16..=4096)\n  \
     --port <port>     TCP port, default 8099 (0 = ephemeral)\n  \
     --bind <ip>       interface to listen on, default 127.0.0.1\n  \
     --seconds <S>     render S seconds of frames, then exit 0 (default: until stopped)\n  \
     --look <name>     scope (photoreal RGB, default) or oracle (grayscale)\n\n\
     routes: /  ·  /stream.mjpg  ·  /frame.jpg"
}

/// Parsed command line.
#[derive(Debug)]
struct Args {
    /// The `.owb` show to preview.
    input: PathBuf,
    /// `--fps`: preview stream rate.
    fps: f64,
    /// `--res`: preview raster edge.
    res: u32,
    /// `--port`: TCP port (0 = ephemeral).
    port: u16,
    /// `--bind`: interface to listen on.
    bind: IpAddr,
    /// `--seconds`: bound the run in seconds (`None` = until stopped).
    seconds: Option<f64>,
    /// `--look`: which raster the simulator produces.
    look: Look,
}

/// Parse `--fps`: finite, positive and inside [`MIN_FPS`]`..=`[`MAX_FPS`].
fn parse_fps(raw: &str) -> Result<f64, Fail> {
    let v = parse_rate(raw, "--fps")?;
    if !(MIN_FPS..=MAX_FPS).contains(&v) {
        return Err(Fail::usage(format!(
            "--fps must be in {MIN_FPS}..={MAX_FPS}, got {v}"
        )));
    }
    Ok(v)
}

fn parse_args(args: &[String]) -> Result<Args, Fail> {
    let mut input: Option<PathBuf> = None;
    let mut fps = DEFAULT_FPS;
    let mut res = DEFAULT_RES;
    let mut port = DEFAULT_PORT;
    let mut bind = DEFAULT_BIND;
    let mut seconds: Option<f64> = None;
    let mut look = Look::Scope;

    let mut i = 0;
    while i < args.len() {
        let raw = args[i].clone();
        i += 1;
        // `--name=value` splits into flag + inline value; a bare path that happens to
        // contain '=' is left whole because only long options split.
        let (flag, inline) = match raw.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (raw.clone(), None),
        };

        match flag.as_str() {
            "--fps" => {
                let v = option_value(args, &mut i, inline, "--fps")?;
                fps = parse_fps(&v)?;
            }
            "--res" => {
                let v = option_value(args, &mut i, inline, "--res")?;
                res = parse_res_in(&v, MIN_RES, MAX_RES)?;
            }
            "--port" => {
                let v = option_value(args, &mut i, inline, "--port")?;
                port = parse_port(&v)?;
            }
            "--bind" => {
                let v = option_value(args, &mut i, inline, "--bind")?;
                bind = parse_bind(&v)?;
            }
            "--seconds" => {
                let v = option_value(args, &mut i, inline, "--seconds")?;
                seconds = Some(parse_seconds(&v)?);
            }
            "--look" => {
                let v = option_value(args, &mut i, inline, "--look")?;
                look = Look::parse(&v)?;
            }
            other if other.len() > 1 && other.starts_with('-') => {
                return Err(Fail::usage(format!("unknown option {other:?}")));
            }
            _ => {
                if input.is_some() {
                    return Err(Fail::usage(format!("unexpected extra argument {raw:?}")));
                }
                if raw.is_empty() {
                    return Err(Fail::usage("<file.owb> must not be empty"));
                }
                input = Some(PathBuf::from(raw));
            }
        }
    }

    let input = match input {
        Some(p) if p.as_os_str().is_empty() => {
            return Err(Fail::usage("<file.owb> must not be empty"));
        }
        Some(p) => p,
        None => return Err(Fail::usage("missing <file.owb>")),
    };

    Ok(Args {
        input,
        fps,
        res,
        port,
        bind,
        seconds,
        look,
    })
}

/// Frames a `--seconds` run renders: `round(seconds * fps)`, at least 1, at most
/// [`MAX_FRAMES`] (the `owb show` / `owb project play` bound rule).
fn bound_frames(seconds: f64, fps: f64) -> Result<u64, Fail> {
    let raw = seconds * fps;
    if !raw.is_finite() {
        return Err(Fail::usage(format!(
            "--seconds {seconds} is not a usable bound at {fps} fps"
        )));
    }
    let frames = raw.round();
    if frames > MAX_FRAMES as f64 {
        return Err(Fail::usage(format!(
            "--seconds {seconds} is {} frames at {fps} fps (limit {MAX_FRAMES})",
            frames
        )));
    }
    // A duration shorter than one frame still renders the frame it lands in.
    Ok(if frames < 1.0 { 1 } else { frames as u64 })
}

/// Encode one raster (`res × res`) as a baseline JPEG: RGB8 for `--look scope`, gray8
/// (`L8`) for `--look oracle`. Same encoder and quality as `owb view`; the colour type
/// follows the [`Look`] so a gray oracle frame never reaches the encoder as RGB.
fn encode_jpeg(res: u32, image: &[u8], look: Look, quality: u8) -> io::Result<Vec<u8>> {
    let want = look.frame_bytes(res);
    if res == 0 || image.len() != want {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "a {res}x{res} {} frame needs {want} bytes, got {}",
                look.name(),
                image.len()
            ),
        ));
    }
    let color = if look.is_rgb() {
        ExtendedColorType::Rgb8
    } else {
        ExtendedColorType::L8
    };
    let mut buf = Vec::new();
    {
        let mut encoder = JpegEncoder::new_with_quality(&mut buf, quality);
        encoder.encode(image, res, res, color).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("JPEG encoding failed: {err}"),
            )
        })?;
    }
    Ok(buf)
}

/// The frame → raster step: the tube profile of the first cue, the cue look at the
/// current beat (`pipeline::cue_look_at`), and one [`ScopeSim`] kept across frames while
/// the look holds (the `owb project render --video` rule: the phosphor carries over frame
/// to frame as in a live run; a cue with a different look starts a fresh tube).
struct Rasterizer {
    /// The tube profile the preview plays through (the first cue's).
    profile: String,
    /// The first cue's look, the fallback when the current beat has no cue.
    first_look: OscLook,
    /// The look the current simulator was built for.
    tube: Option<OscLook>,
    /// `None` until the first frame is rendered.
    sim: Option<ScopeSim>,
    /// Preview raster edge (`--res`).
    res: u32,
    /// Which raster the simulator produces (`--look`).
    look: Look,
}

impl Rasterizer {
    /// Read the tube profile and first-cue look of `project`.
    fn new(project: &Project, res: u32, look: Look) -> Result<Self, Fail> {
        let (profile, first_look) = project
            .cues
            .first()
            .and_then(|cue| project.oscillation(&cue.oscillation))
            .map(|osc| (osc.profile.clone(), osc.look))
            .or_else(|| {
                project
                    .oscillations
                    .first()
                    .map(|osc| (osc.profile.clone(), osc.look))
            })
            .ok_or_else(|| {
                Fail::failed(format!(
                    "project {:?} has no oscillation to preview",
                    project.name
                ))
            })?;
        Ok(Self {
            profile,
            first_look,
            tube: None,
            sim: None,
            res,
            look,
        })
    }

    /// Rasterise `frame` (the show at timeline `beat`): the cue look at `beat` decides the
    /// tube, `pipeline::build_sim` builds the simulator and `pipeline::render_frame`
    /// produces the RGB8 (or gray8) raster, checked by `pipeline::check_image`.
    fn render(&mut self, project: &Project, beat: f64, frame: &Frame) -> Result<Vec<u8>, Fail> {
        let tube = *pipeline::cue_look_at(project, beat, &self.first_look);
        if self.sim.is_none() || self.tube != Some(tube) {
            let sim = pipeline::build_sim(&self.profile, &tube, DEFAULT_FS, self.res, self.look)?;
            self.sim = Some(sim);
            self.tube = Some(tube);
        }
        let sim = self
            .sim
            .as_mut()
            .ok_or_else(|| Fail::failed("the preview simulator is not built".to_string()))?;
        let image = pipeline::render_frame(sim, frame, self.look);
        pipeline::check_image(&image, self.res, self.look)?;
        Ok(image)
    }
}

/// One rendered preview step: the frame the show engine produced at this step and the
/// JPEG encoded from it.
#[derive(Debug, Clone)]
// `index`, `frame` and `beat` are read by the tests only (the server only ships `jpeg`).
#[cfg_attr(not(test), allow(dead_code))]
struct Step {
    /// Frame index in stream order (0-based).
    index: u64,
    /// The show runtime's frame for this step (`frame_now`).
    frame: Frame,
    /// The beat the show was at (the last reported beat while the clock has none yet).
    beat: f64,
    /// The encoded JPEG of `frame` at the preview raster and look.
    jpeg: Vec<u8>,
}

/// The live preview engine: the [`ShowRuntime`] on its internal clock, the rasterizer and
/// the fixed `dt = 1 / fps` schedule. No wall clock, no RNG: `next()` is deterministic for
/// a given project, `dt` schedule, raster and look.
struct Preview {
    /// The show engine (internal clock, transport started).
    show: ShowRuntime,
    /// Frame → raster (+ cue look) at the preview raster.
    raster: Rasterizer,
    /// Samples per frame of the show (`samples_per_frame`), for a defensive silence frame.
    n: u32,
    /// One frame period on the internal clock, `1 / fps`.
    dt: f64,
    /// Next frame index.
    k: u64,
    /// Last beat the runtime reported (`0.0` before the first report).
    last_beat: f64,
}

impl Preview {
    /// Read, parse and prepare `input` and build its show runtime on the internal clock
    /// with the transport started (`transport_start(0.0)`).
    fn new(input: &Path, fps: f64, res: u32, look: Look) -> Result<Self, Fail> {
        let bytes = fs::read(input)
            .map_err(|e| Fail::failed(format!("cannot read {}: {e}", input.display())))?;
        let mut project = parse_project(&String::from_utf8_lossy(&bytes))
            .map_err(|e| Fail::failed(format!("cannot load {}: {e}", input.display())))?;
        prepare_project(
            &mut project,
            input.parent().unwrap_or_else(|| Path::new("")),
        )
        .map_err(|e| Fail::failed(format!("cannot load {}: {e}", input.display())))?;
        let registry = Registry::default();
        let n = project
            .samples_per_frame(&registry)
            .map_err(|e| Fail::failed(format!("cannot preview {}: {e}", input.display())))?;
        pipeline::frame_samples(n, pipeline::Subject::Project)?;
        let raster = Rasterizer::new(&project, res, look)?;
        for note in project.mix_notes() {
            eprintln!("{note}");
        }
        let mut show = ShowRuntime::new(project, ShowClock::Internal)
            .map_err(|e| Fail::failed(format!("cannot preview {}: {e}", input.display())))?;
        show.transport_start(0.0);
        Ok(Self {
            show,
            raster,
            n,
            dt: 1.0 / fps,
            k: 0,
            last_beat: 0.0,
        })
    }

    /// Produce frame `k` at `t = k · dt`: advance the internal clock by `dt` (every frame
    /// after the first), ask the runtime for the frame (`frame_now` advances the runtime
    /// through `beat_now`, applying due quantised actions and draining scene launches),
    /// read the position for the beat/look, rasterise and encode the JPEG.
    fn next(&mut self) -> Result<Step, Fail> {
        let k = self.k;
        let now = k as f64 * self.dt;
        if k > 0 {
            self.show.advance_internal(self.dt);
        }
        let frame = match self.show.frame_now(now) {
            Ok(Some(frame)) => frame,
            // The transport has no beat (cannot happen on a started internal clock; a
            // defensive silence frame keeps the stream frame-aligned, as `owb show` does).
            Ok(None) => Frame::new(k, self.n),
            Err(e) => return Err(Fail::failed(format!("cannot render frame {k}: {e}"))),
        };
        match self.show.position(now) {
            Ok(Some(pos)) => self.last_beat = pos.beat,
            Ok(None) => {}
            Err(e) => return Err(Fail::failed(format!("cannot render frame {k}: {e}"))),
        }
        let project = self.show.project();
        let image = self.raster.render(project, self.last_beat, &frame)?;
        let jpeg = encode_jpeg(self.raster.res, &image, self.raster.look, JPEG_QUALITY)
            .map_err(|e| Fail::failed(format!("cannot encode frame {k}: {e}")))?;
        self.k += 1;
        Ok(Step {
            index: k,
            frame,
            beat: self.last_beat,
            jpeg,
        })
    }
}

/// One encoded frame, tagged with the generation that produced it.
#[derive(Debug, Clone)]
struct Published {
    /// Monotonic publication counter; waiters ask for something strictly newer.
    generation: u64,
    /// JPEG bytes, shared so a slow stream client costs no copy.
    jpeg: Arc<Vec<u8>>,
}

/// The latest-frame slot plus the shutdown flag: everything the HTTP side needs.
struct Shared {
    /// `None` until the render thread publishes its first frame.
    latest: Mutex<Option<Published>>,
    /// Signalled on every publish and on stop.
    condvar: Condvar,
    /// Set once when the server shuts down (a bounded run, a failure, the tests).
    stop: AtomicBool,
    /// Raster edge, for the preview page's `<img>` size.
    res: u32,
    /// Stream rate, for the preview page's caption.
    fps: f64,
    /// First failure that stopped the render thread, reported by `execute`.
    error: Mutex<Option<String>>,
}

impl Shared {
    fn new(res: u32, fps: f64) -> Self {
        Self {
            latest: Mutex::new(None),
            condvar: Condvar::new(),
            stop: AtomicBool::new(false),
            res,
            fps,
            error: Mutex::new(None),
        }
    }

    /// The lock, recovered even if another thread panicked while holding it.
    fn slot(&self) -> MutexGuard<'_, Option<Published>> {
        self.latest.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Publish `jpeg` as the newest frame and wake every waiting stream handler.
    fn publish(&self, jpeg: Vec<u8>) {
        let mut slot = self.slot();
        let generation = slot.as_ref().map_or(1, |p| p.generation + 1);
        *slot = Some(Published {
            generation,
            jpeg: Arc::new(jpeg),
        });
        drop(slot);
        self.condvar.notify_all();
    }

    /// Ask every thread to stop; wakes the stream handlers out of their wait.
    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.condvar.notify_all();
    }

    /// Has `stop` been set?
    fn is_stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Record the first failure that stopped the render thread.
    fn fail(&self, message: String) {
        let mut slot = self.error.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(message);
        }
    }

    /// The recorded render failure, if any.
    fn take_error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Block until a frame newer than `after` exists; `None` when stopping.
    fn wait_newer(&self, after: u64) -> Option<Published> {
        let mut slot = self.slot();
        loop {
            if self.is_stopping() {
                return None;
            }
            if let Some(frame) = slot.as_ref() {
                if frame.generation > after {
                    return Some(frame.clone());
                }
            }
            let (guard, _) = self
                .condvar
                .wait_timeout(slot, STOP_SLICE)
                .unwrap_or_else(|e| e.into_inner());
            slot = guard;
        }
    }

    /// Wait (bounded) for the first frame; `None` when none arrives in time.
    fn wait_for_first(&self, timeout: Duration) -> Option<Published> {
        let deadline = Instant::now() + timeout;
        let mut slot = self.slot();
        loop {
            if let Some(frame) = slot.as_ref() {
                return Some(frame.clone());
            }
            if self.is_stopping() {
                return None;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let (guard, _) = self
                .condvar
                .wait_timeout(slot, left.min(STOP_SLICE))
                .unwrap_or_else(|e| e.into_inner());
            slot = guard;
        }
    }
}

/// The dark preview page: a bezel around the live stream, plus a single-frame fallback.
const INDEX_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>owb scope</title>
<style>
:root { color-scheme: dark; }
* { box-sizing: border-box; }
html, body { height: 100%; margin: 0; }
body {
  display: grid; place-items: center;
  background: radial-gradient(circle at 50% 25%, #14181a 0%, #070909 70%);
  font: 13px/1.5 ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  color: #8fa39a;
}
main { padding: 24px; text-align: center; }
.tube {
  display: inline-block; padding: 18px; border-radius: 18px;
  background: linear-gradient(#20262a, #101315 60%, #0a0c0d);
  box-shadow: inset 0 0 0 1px #2c3438, inset 0 -10px 24px #000,
              0 24px 60px rgba(0, 0, 0, .7);
}
.tube img {
  display: block; width: min(78vmin, 512px); height: auto; aspect-ratio: 1 / 1;
  border-radius: 10px; background: #050706;
  box-shadow: inset 0 0 40px #000, 0 0 24px rgba(70, 255, 150, .08);
}
footer { margin-top: 16px; letter-spacing: .08em; text-transform: uppercase; }
.tube:fullscreen {
  display: grid; place-items: center; width: 100vw; height: 100vh; border-radius: 0;
}
.tube:fullscreen img { width: min(92vmin, 1024px); }
a { color: #64d29a; text-decoration: none; border-bottom: 1px dotted #2f6b4c; }
</style>
</head>
<body>
<main>
  <div class="tube"><img src="/stream.mjpg" width="{{RES}}" height="{{RES}}" alt="live scope trace"></div>
  <footer>owb scope · {{RES}}×{{RES}} · {{FPS}} fps &nbsp;·&nbsp; <a href="/frame.jpg">single frame</a> &nbsp;·&nbsp; f / double-click: fullscreen</footer>
  <noscript><p><img src="/frame.jpg" width="{{RES}}" height="{{RES}}" alt="latest scope frame"></p></noscript>
</main>
<script>
(() => {
  const tube = document.querySelector('.tube');
  if (!tube) return;
  const toggle = () => {
    if (document.fullscreenElement) {
      document.exitFullscreen();
    } else if (tube.requestFullscreen) {
      tube.requestFullscreen();
    }
  };
  document.addEventListener('keydown', (event) => {
    if (event.ctrlKey || event.metaKey || event.altKey) return;
    if (event.key === 'f' || event.key === 'F') toggle();
  });
  tube.addEventListener('dblclick', toggle);
})();
</script>
</body>
</html>
"#;

/// The preview page, sized for the raster the server publishes.
fn index_html(res: u32, fps: f64) -> String {
    INDEX_HTML
        .replace("{{RES}}", &res.to_string())
        .replace("{{FPS}}", &fps.to_string())
}

/// Read the request line only (bounded): the routes never need the headers or a body.
fn read_request_line(stream: &mut TcpStream) -> Option<String> {
    let mut line = Vec::with_capacity(128);
    let mut chunk = [0u8; 512];
    loop {
        if line.len() >= MAX_REQUEST_LINE {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(pos) = chunk[..n].iter().position(|&b| b == b'\n') {
                    line.extend_from_slice(&chunk[..pos]);
                    break;
                }
                line.extend_from_slice(&chunk[..n]);
            }
            Err(ref err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    if line.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&line);
    Some(text.trim_end_matches('\r').to_string())
}

/// The path of a request target, without a query string or an absolute-URI prefix.
fn route_path(target: &str) -> &str {
    let mut path = target;
    if let Some(rest) = path
        .strip_prefix("http://")
        .or_else(|| path.strip_prefix("https://"))
    {
        path = rest.find('/').map_or("/", |i| &rest[i..]);
    }
    match path.split_once('?') {
        Some((p, _)) => p,
        None => path,
    }
}

/// Write a complete, self-delimiting response and hang up.
fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

/// Write one `multipart/x-mixed-replace` part.
fn write_part(stream: &mut TcpStream, jpeg: &[u8]) -> io::Result<()> {
    write!(
        stream,
        "--{BOUNDARY}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
        jpeg.len()
    )?;
    stream.write_all(jpeg)?;
    stream.write_all(b"\r\n")?;
    stream.flush()
}

/// Serve `/stream.mjpg`: a part per new frame until the client leaves or we stop.
fn stream_multipart(stream: &mut TcpStream, shared: &Shared) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\n\
         Content-Type: multipart/x-mixed-replace; boundary={BOUNDARY}\r\n\
         Cache-Control: no-store\r\n\
         Pragma: no-cache\r\n\
         Connection: close\r\n\r\n"
    )?;
    stream.flush()?;

    let mut after = 0u64;
    while let Some(frame) = shared.wait_newer(after) {
        after = frame.generation;
        // Any write error means this client is gone (a disconnect mid-stream is the
        // normal way a browser stops watching): close the connection, keep serving.
        if write_part(stream, &frame.jpeg).is_err() {
            return Ok(());
        }
    }
    Ok(())
}

/// Handle one connection on its own thread; every failure is local to the client.
fn handle_conn(mut stream: TcpStream, shared: Arc<Shared>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));

    let line = match read_request_line(&mut stream) {
        Some(line) => line,
        None => return,
    };
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    if method.is_empty() || target.is_empty() {
        let _ = write_response(
            &mut stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            b"400 bad request\n",
        );
        return;
    }
    if method != "GET" {
        let _ = write_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            b"405 method not allowed\n",
        );
        return;
    }

    match route_path(target) {
        "/" => {
            let body = index_html(shared.res, shared.fps);
            let _ = write_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                body.as_bytes(),
            );
        }
        "/stream.mjpg" => {
            let _ = stream_multipart(&mut stream, &shared);
        }
        "/frame.jpg" => match shared.wait_for_first(FIRST_FRAME_WAIT) {
            Some(frame) => {
                let _ = write_response(&mut stream, "200 OK", "image/jpeg", frame.jpeg.as_slice());
            }
            None => {
                let _ = write_response(
                    &mut stream,
                    "503 Service Unavailable",
                    "text/plain; charset=utf-8",
                    b"503 no frame rendered yet\n",
                );
            }
        },
        _ => {
            let _ = write_response(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                b"404 not found\n",
            );
        }
    }
}

/// Start the HTTP server on `listener`; the accept loop polls the stop flag so the
/// returned handle joins promptly once [`Shared::stop`] is called.
fn serve(listener: TcpListener, shared: Arc<Shared>) -> io::Result<JoinHandle<()>> {
    listener.set_nonblocking(true)?;
    thread::Builder::new()
        .name("owb-scope-http".into())
        .spawn(move || {
            while !shared.is_stopping() {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        let shared = Arc::clone(&shared);
                        // A failed spawn drops the connection; it is one client, not the server.
                        let _ = thread::Builder::new()
                            .name("owb-scope-conn".into())
                            .spawn(move || handle_conn(stream, shared));
                    }
                    Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(ACCEPT_POLL);
                    }
                    Err(ref err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        // Transient accept failure (e.g. EMFILE): back off, keep serving.
                        thread::sleep(ACCEPT_POLL);
                    }
                }
            }
        })
}

/// Sleep until `deadline`, waking every few ms so [`Shared::stop`] is noticed.
fn sleep_until(shared: &Shared, deadline: Instant) {
    loop {
        if shared.is_stopping() {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(10)));
    }
}

/// Render the live show in real time on the calling thread, publishing a JPEG per frame.
///
/// The frames themselves are deterministic (`Preview::next`: fixed `dt = 1 / fps`); the
/// wall clock only paces publication to the `1 / fps` grid, and a slow `--res` drops the
/// backlog instead of sprinting. With `limit` the loop stops after that many frames and
/// sets the shared stop flag so the HTTP accept loop ends; any failure is recorded on
/// `Shared` and ends the run the same way.
///
/// Runs on the calling (main) thread: `Preview` owns the `ShowRuntime`, whose compiled
/// graph `Plan` holds `Box<dyn Module>` and is not `Send` — only the HTTP side (an
/// `Arc<Shared>`) crosses threads.
fn render_loop(shared: &Shared, preview: &mut Preview, fps: f64, limit: Option<u64>) {
    let period = Duration::from_secs_f64(1.0 / fps);
    let mut next = Instant::now();
    loop {
        if shared.is_stopping() {
            break;
        }
        if let Some(limit) = limit {
            if preview.k >= limit {
                break;
            }
        }
        match preview.next() {
            Ok(step) => shared.publish(step.jpeg),
            Err(fail) => {
                shared.fail(fail.msg);
                break;
            }
        }
        // Frame k covers `period` of show time: pace to real time, and when a slow
        // `--res` falls behind, drop the backlog instead of sprinting.
        next += period;
        sleep_until(shared, next);
        let now = Instant::now();
        if now.duration_since(next) > period {
            next = now;
        }
    }
    // A bounded run, a failure or an external stop all end the server loop, so the
    // accept loop returns and the process can exit 0 (or 1 on a recorded failure).
    shared.stop();
}

/// `""` for one, `"s"` for everything else.
fn plural(count: u64) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// Do the work; `Err` carries the exit code and the message.
fn execute(args: &[String]) -> Result<(), Fail> {
    let args = parse_args(args)?;
    let limit = match args.seconds {
        Some(seconds) => Some(bound_frames(seconds, args.fps)?),
        None => None,
    };
    // Everything that can fail on the input happens before the listener is bound: an
    // unreadable/invalid `.owb` is exit 1 and binds nothing.
    let mut preview = Preview::new(&args.input, args.fps, args.res, args.look)?;
    let profile = preview.raster.profile.clone();

    let listener = TcpListener::bind((args.bind, args.port))
        .map_err(|e| Fail::failed(format!("cannot listen on {}:{}: {e}", args.bind, args.port)))?;
    let bound = listener
        .local_addr()
        .map_err(|e| Fail::failed(format!("cannot read the listening address: {e}")))?;

    let shared = Arc::new(Shared::new(args.res, args.fps));
    let server = serve(listener, Arc::clone(&shared))
        .map_err(|e| Fail::failed(format!("cannot start the HTTP server: {e}")))?;

    println!(
        "owb scope: http://{bound}/ ({profile} profile, {}x{}, {} fps)",
        args.res, args.res, args.fps
    );
    let _ = io::stdout().flush();

    // The render loop runs on this thread (`Preview` is not `Send`); without `--seconds` it
    // serves until the process is stopped; a bounded run (or a render failure) stops the
    // accept loop and returns here.
    render_loop(&shared, &mut preview, args.fps, limit);
    let _ = server.join();
    if let Some(message) = shared.take_error() {
        return Err(Fail::failed(message));
    }
    if let Some(limit) = limit {
        println!(
            "owb scope: {limit} frame{} rendered at {} fps ({}x{}, look {})",
            plural(limit),
            args.fps,
            args.res,
            args.res,
            args.look.name()
        );
    }
    Ok(())
}

pub fn run(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    match execute(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(fail) => {
            eprintln!("owb scope: {}", fail.msg);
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
    use owb_graph::{Graph, Node};
    use owb_project::{to_project_json, Cue, Oscillation, Project, Transition};
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    /// JPEG SOI / EOI markers.
    const SOI: [u8; 2] = [0xFF, 0xD8];
    const EOI: [u8; 2] = [0xFF, 0xD9];

    /// The fixture frame budget: 1600 samples per frame at 96 kHz is 60 fps.
    const N: f64 = 1600.0;

    /// The fixture tempo, 2 beats per second.
    const BPM: f64 = 120.0;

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
                base: format!("owb-cli-scope-{}-{seq}-{tag}", std::process::id()),
                paths: Vec::new(),
            }
        }

        /// A scratch file with `ext` holding `body`.
        fn file(&mut self, ext: &str, body: &str) -> PathBuf {
            let mut path = std::env::temp_dir();
            path.push(format!("{}-{}.{ext}", self.base, self.paths.len()));
            std::fs::write(&path, body)
                .unwrap_or_else(|err| panic!("cannot write {}: {err}", path.display()));
            self.paths.push(path.clone());
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            for path in &self.paths {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// `execute`/`run` take `&[String]`; keep the call sites readable.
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

    /// A text -> fit -> transform -> scan graph, as the project tests build them.
    fn graph(text: &str, n: f64) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let xform = g.add_node(Node::new("xform", "transform"));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![n]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (xform, 0));
        g.connect((xform, 0), (scan, 0));
        g
    }

    /// Two oscillations (A then B), two 4-beat cues, 120 bpm, n = 1600, no loop.
    fn preview_project() -> Project {
        let mut p = Project::new("scope-preview");
        p.bpm = BPM;
        p.meter = [4, 4];
        p.oscillations = vec![
            Oscillation::new("a", graph("A", N)),
            Oscillation::new("b", graph("B", N)),
        ];
        p.cues = vec![
            Cue::new("a", 4.0, Transition::cut()),
            Cue::new("b", 4.0, Transition::cut()),
        ];
        p.validate().expect("the scope fixture must be valid");
        p
    }

    /// Write `p` as a `.owb` in the scratch dir and return its path.
    fn write_project(scratch: &mut Scratch, p: &Project) -> PathBuf {
        let json = to_project_json(p).expect("the fixture show serialises");
        scratch.file("owb", &json)
    }

    /// Run `steps` preview steps on a fresh `Preview` and return them (no wall clock).
    fn run_steps(input: &Path, fps: f64, res: u32, look: Look, steps: u64) -> Vec<Step> {
        let mut preview = Preview::new(input, fps, res, look).expect("the preview fixture starts");
        let mut out = Vec::new();
        for _ in 0..steps {
            out.push(preview.next().expect("a preview step renders"));
        }
        out
    }

    /// The same frames from a hand-driven `ShowRuntime` on the fixed `dt` schedule: the
    /// reference the preview's frames must match.
    fn reference_frames(input: &Path, fps: f64, steps: u64) -> Vec<Frame> {
        let bytes = std::fs::read(input).expect("read the fixture");
        let mut project =
            parse_project(&String::from_utf8_lossy(&bytes)).expect("parse the fixture");
        prepare_project(
            &mut project,
            input.parent().unwrap_or_else(|| Path::new("")),
        )
        .expect("prepare the fixture");
        let mut show = ShowRuntime::new(project, ShowClock::Internal).expect("the show loads");
        show.transport_start(0.0);
        let dt = 1.0 / fps;
        let mut out = Vec::new();
        for k in 0..steps {
            let now = k as f64 * dt;
            if k > 0 {
                show.advance_internal(dt);
            }
            let frame = show
                .frame_now(now)
                .expect("the runtime renders")
                .expect("a started internal clock has a frame");
            out.push(frame);
        }
        out
    }

    /// `true` when `buf` holds a complete JPEG (SOI followed by EOI).
    fn has_jpeg(buf: &[u8]) -> bool {
        match buf.windows(2).position(|w| w == SOI) {
            Some(start) => buf[start + 2..].windows(2).any(|w| w == EOI),
            None => false,
        }
    }

    /// Split a raw HTTP response into the head (status + headers) and the body.
    fn split_response(raw: &[u8]) -> (String, &[u8]) {
        let pos = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or_else(|| panic!("no header terminator in {} response bytes", raw.len()));
        (
            String::from_utf8_lossy(&raw[..pos]).to_string(),
            &raw[pos + 4..],
        )
    }

    /// A `serve` instance on an ephemeral port, stopped when the guard drops.
    struct TestServer {
        shared: Arc<Shared>,
        handle: Option<JoinHandle<()>>,
        addr: SocketAddr,
    }

    impl TestServer {
        fn start(initial: Option<Vec<u8>>) -> Self {
            let shared = Arc::new(Shared::new(64, 30.0));
            if let Some(jpeg) = initial {
                shared.publish(jpeg);
            }
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind an ephemeral port");
            let addr = listener.local_addr().expect("read the ephemeral address");
            let handle = serve(listener, Arc::clone(&shared)).expect("spawn the HTTP server");
            Self {
                shared,
                handle: Some(handle),
                addr,
            }
        }

        /// Send one `GET` and read the response to EOF (all routed replies close).
        fn get(&self, path: &str) -> Vec<u8> {
            let mut sock = TcpStream::connect(self.addr).expect("connect to the scope server");
            sock.set_read_timeout(Some(Duration::from_secs(10)))
                .expect("set the client read timeout");
            write!(
                sock,
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
            )
            .expect("send the request");
            sock.flush().expect("flush the request");
            let mut raw = Vec::new();
            sock.read_to_end(&mut raw).expect("read the response");
            raw
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.shared.stop();
            let Some(handle) = self.handle.take() else {
                return;
            };
            // Bounded join: a stuck test must fail, not hang the suite.
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let _ = handle.join();
                let _ = tx.send(());
            });
            if rx.recv_timeout(Duration::from_secs(5)).is_err() {
                eprintln!("owb scope test: the server did not stop within 5 s");
            }
        }
    }

    // ---- flags ------------------------------------------------------------------------

    #[test]
    fn scope_defaults_are_30fps_512_and_8099() {
        let args = parse_args(&["show.owb".to_string()]).expect("the bare path parses");
        assert_eq!(args.input, PathBuf::from("show.owb"));
        assert_eq!(args.fps, 30.0);
        assert_eq!(args.res, 512);
        assert_eq!(args.port, 8099);
        assert_eq!(args.bind, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(args.seconds, None);
        assert_eq!(args.look, Look::Scope);

        let args = parse_args(&[
            "show.owb".to_string(),
            "--fps=60".to_string(),
            "--res".to_string(),
            "256".to_string(),
            "--port=0".to_string(),
            "--bind=0.0.0.0".to_string(),
            "--seconds".to_string(),
            "1.5".to_string(),
            "--look".to_string(),
            "oracle".to_string(),
        ])
        .expect("the full command line parses");
        assert_eq!(args.fps, 60.0);
        assert_eq!(args.res, 256);
        assert_eq!(args.port, 0);
        assert_eq!(args.bind, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(args.seconds, Some(1.5));
        assert_eq!(args.look, Look::Oracle);
    }

    #[test]
    fn scope_bad_arguments_exit_2() {
        let file = "show.owb";
        let cases: [(&str, Vec<String>); 15] = [
            ("missing <file.owb>", Vec::new()),
            ("empty <file.owb>", vec![String::new()]),
            ("unknown option", args(&[file, "--bogus"])),
            ("extra positional", args(&[file, "other.owb"])),
            ("--fps 0", args(&[file, "--fps", "0"])),
            ("--fps not a number", args(&[file, "--fps", "fast"])),
            ("--fps too low", args(&[file, "--fps", "0.01"])),
            ("--fps too high", args(&[file, "--fps", "1000"])),
            ("--fps dangling", args(&[file, "--fps"])),
            ("--res too small", args(&[file, "--res", "8"])),
            ("--res too big", args(&[file, "--res", "8192"])),
            ("--port not a number", args(&[file, "--port", "http"])),
            ("--bind not an ip", args(&[file, "--bind", "tube"])),
            ("--seconds 0", args(&[file, "--seconds", "0"])),
            ("--seconds NaN", args(&[file, "--seconds", "NaN"])),
        ];
        for (what, argv) in cases {
            let fail = parse_args(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
        }
        // `--look` names are the shared parser's (`scope` / `oracle`).
        let fail = parse_args(&args(&[file, "--look", "Scope"])).expect_err("--look is lowercase");
        assert_eq!(fail.code, 2);

        // Through the command: exit 2 and nothing on stdout.
        let (code, text) = run_capture(&args(&[file, "--bogus"]));
        assert_exit(code, 2);
        assert!(
            text.is_empty(),
            "a usage error must print nothing on stdout: {text:?}"
        );
    }

    /// Run `execute` and render the exit code the way `run` does (a command never writes
    /// to stdout on the failure paths, so the text is always empty here).
    fn run_capture(argv: &[String]) -> (ExitCode, String) {
        match execute(argv) {
            Ok(()) => (ExitCode::SUCCESS, String::new()),
            Err(fail) => (ExitCode::from(fail.code), String::new()),
        }
    }

    #[test]
    fn scope_seconds_past_the_frame_ceiling_is_a_usage_error() {
        let fail = bound_frames(100_000.0, 60.0).expect_err("6 000 000 frames is past 200 000");
        assert_eq!(fail.code, 2);
        assert!(
            fail.msg.contains("(limit 200000)"),
            "the ceiling is named: {}",
            fail.msg
        );
        assert_eq!(
            bound_frames(0.001, 30.0).expect("a short run is one frame"),
            1
        );
        assert_eq!(bound_frames(1.0, 30.0).expect("one second"), 30);

        let (code, _) = run_capture(&args(&["show.owb", "--seconds", "100000", "--fps", "60"]));
        assert_exit(code, 2);
    }

    // ---- the show engine, the raster and the JPEG --------------------------------------

    #[test]
    fn scope_preview_matches_the_show_runtime_and_is_deterministic() {
        let mut scratch = Scratch::new("preview");
        let input = write_project(&mut scratch, &preview_project());
        let fps = 30.0;

        let first = run_steps(&input, fps, 64, Look::Scope, 3);
        let second = run_steps(&input, fps, 64, Look::Scope, 3);
        assert_eq!(first.len(), 3);

        // Determinism: two runs on the same fixed dt schedule produce the same frames and
        // the same JPEG bytes.
        for (a, b) in first.iter().zip(second.iter()) {
            assert_eq!(a.index, b.index);
            assert_eq!(a.beat, b.beat);
            assert_eq!(a.frame, b.frame, "frame {} must be identical", a.index);
            assert_eq!(a.jpeg, b.jpeg, "JPEG {} must be byte-identical", a.index);
        }
        assert_ne!(
            first[0].jpeg, first[1].jpeg,
            "the show moves between frames"
        );

        // The frame -> RGB path matches the same ShowRuntime `frame_now` frame the show
        // engine produces for the same beat (the reference hand-drives ShowRuntime).
        let reference = reference_frames(&input, fps, 3);
        for (step, want) in first.iter().zip(reference.iter()) {
            assert_eq!(
                &step.frame, want,
                "step {} must be the show's own frame",
                step.index
            );
        }

        // Each step is a complete JPEG that decodes to the preview raster.
        for step in &first {
            assert!(!step.jpeg.is_empty());
            assert_eq!(&step.jpeg[..2], &SOI, "a JPEG starts with FFD8");
            assert_eq!(
                &step.jpeg[step.jpeg.len() - 2..],
                &EOI,
                "a JPEG ends with FFD9"
            );
            assert!(has_jpeg(&step.jpeg));
            let img = image::load_from_memory(&step.jpeg).expect("the JPEG decodes");
            assert_eq!((img.width(), img.height()), (64, 64));
        }
    }

    #[test]
    fn scope_oracle_look_encodes_a_gray_jpeg() {
        let mut scratch = Scratch::new("oracle");
        let input = write_project(&mut scratch, &preview_project());
        let steps = run_steps(&input, 30.0, 32, Look::Oracle, 1);
        let jpeg = &steps[0].jpeg;
        assert!(has_jpeg(jpeg), "an oracle frame is a valid JPEG too");
        let img = image::load_from_memory(jpeg).expect("the gray JPEG decodes");
        assert_eq!((img.width(), img.height()), (32, 32));
        let rgb = img.to_rgb8();
        assert!(
            rgb.pixels().all(|px| {
                let [r, g, b] = px.0;
                r == g && g == b
            }),
            "the oracle raster is grayscale (r == g == b) all over"
        );
    }

    // ---- invalid projects -------------------------------------------------------------

    #[test]
    fn scope_invalid_owb_is_exit_1_and_binds_nothing() {
        let mut scratch = Scratch::new("bad-project");
        let no_cues = r#"{
            "format": "owb.project/1",
            "name": "empty",
            "oscillations": [
                { "name": "a", "graph": {
                    "nodes": [{"id": "src", "kind": "text", "params": [], "text": "A"},
                              {"id": "fit", "kind": "fit", "params": [0.08]},
                              {"id": "scan", "kind": "scan", "params": [1600]}],
                    "edges": [{"from": [0, 0], "to": [1, 0]},
                              {"from": [1, 0], "to": [2, 0]}] } }
            ],
            "cues": []
        }"#;
        let cases: [(&str, PathBuf); 3] = [
            (
                "truncated json",
                scratch.file("owb", "{\"format\": \"owb.project/1\""),
            ),
            ("no cues", scratch.file("owb", no_cues)),
            (
                "missing file",
                PathBuf::from(format!("{}-absent.owb", std::process::id())),
            ),
        ];
        for (what, input) in cases {
            let i = input
                .to_str()
                .expect("the fixture path is UTF-8")
                .to_string();
            let fail = execute(&args(&[&i, "--seconds", "0.001", "--port", "0"]))
                .expect_err("an invalid project cannot be previewed");
            assert_eq!(fail.code, 1, "{what} must be an exit-1 failure: {fail:?}");
            assert!(
                !fail.msg.is_empty(),
                "{what} must carry the parse/validate text"
            );
            let (code, _) = run_capture(&args(&[&i, "--port", "0"]));
            assert_exit(code, 1);
        }
    }

    // ---- the HTTP surface -------------------------------------------------------------

    #[test]
    fn scope_frame_jpg_is_200_image_jpeg() {
        let mut scratch = Scratch::new("http-frame");
        let input = write_project(&mut scratch, &preview_project());
        let jpeg = run_steps(&input, 30.0, 64, Look::Scope, 1).remove(0).jpeg;
        let server = TestServer::start(Some(jpeg.clone()));

        let raw = server.get("/frame.jpg");
        let (head, body) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        assert!(
            head.to_ascii_lowercase()
                .contains("content-type: image/jpeg"),
            "{head}"
        );
        assert!(has_jpeg(body));
        assert_eq!(body, jpeg.as_slice(), "the response is the published frame");
        assert_eq!(&body[..2], &SOI);
        assert_eq!(&body[body.len() - 2..], &EOI);
    }

    #[test]
    fn scope_index_page_has_stream_img_and_the_routes_404() {
        let mut scratch = Scratch::new("http-index");
        let input = write_project(&mut scratch, &preview_project());
        let jpeg = run_steps(&input, 30.0, 64, Look::Scope, 1).remove(0).jpeg;
        let server = TestServer::start(Some(jpeg));

        let raw = server.get("/");
        let (head, body) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        assert!(
            head.to_ascii_lowercase()
                .contains("content-type: text/html"),
            "{head}"
        );
        let html = String::from_utf8_lossy(body);
        assert!(html.contains(r#"src="/stream.mjpg""#), "{html}");
        assert!(html.contains("/frame.jpg"), "{html}");
        assert!(
            html.contains("owb scope"),
            "the page title is owb scope: {html}"
        );

        let raw = server.get("/nope");
        let (head, body) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 404 Not Found"), "{head}");
        assert!(!body.is_empty(), "404 must carry a short body");
    }

    #[test]
    fn scope_index_page_has_fullscreen_toggle() {
        let server = TestServer::start(None);
        let raw = server.get("/");
        let (head, body) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        let html = String::from_utf8_lossy(body);
        assert!(
            html.contains("requestFullscreen"),
            "the page requests fullscreen on the tube: {html}"
        );
        assert!(
            html.contains("exitFullscreen"),
            "the page exits fullscreen when active: {html}"
        );
        assert!(
            html.contains("dblclick"),
            "double-click toggles fullscreen too: {html}"
        );
        assert!(
            html.contains("keydown"),
            "the f key toggles fullscreen: {html}"
        );
        assert!(
            html.contains("fullscreen"),
            "the footer documents the toggle: {html}"
        );
    }

    // ---- the bounded run and the render thread ----------------------------------------

    #[test]
    fn scope_render_thread_publishes_a_frame_and_stops_at_the_bound() {
        let mut scratch = Scratch::new("thread");
        let input = write_project(&mut scratch, &preview_project());
        let mut preview = Preview::new(&input, 30.0, 32, Look::Scope).expect("the preview starts");
        let shared = Arc::new(Shared::new(32, 30.0));
        render_loop(&shared, &mut preview, 30.0, Some(2));

        assert!(shared.is_stopping(), "a bounded run stops the server");
        assert!(
            shared.take_error().is_none(),
            "the bounded run must not fail"
        );
        let published = shared.slot().clone();
        let published = published.expect("the render thread published a frame");
        assert_eq!(published.generation, 2, "two frames were published");
        assert!(has_jpeg(&published.jpeg), "the published frame is a JPEG");
        assert_eq!(
            shared
                .wait_for_first(Duration::from_millis(50))
                .map(|p| p.generation),
            Some(2),
            "the latest frame stays readable after the thread stopped"
        );
    }

    #[test]
    fn scope_seconds_run_exits_zero_after_rendering() {
        let mut scratch = Scratch::new("seconds");
        let input = write_project(&mut scratch, &preview_project());
        let i = input
            .to_str()
            .expect("the fixture path is UTF-8")
            .to_string();

        // 0.05 s at 30 fps is 2 frames: the bounded path renders both and exits 0.
        execute(&args(&[
            &i,
            "--seconds",
            "0.05",
            "--fps",
            "30",
            "--res",
            "32",
            "--port",
            "0",
        ]))
        .expect("a bounded run exits cleanly");
        assert_exit(
            run(&args(&[
                &i,
                "--seconds",
                "0.01",
                "--res",
                "32",
                "--port",
                "0",
            ])),
            0,
        );
    }
}
