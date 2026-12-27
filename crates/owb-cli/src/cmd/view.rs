//! `owb view` — live CRT preview over HTTP (MJPEG).
//!
//! ```text
//! owb view <wav> [--profile NAME] [--fps 30] [--res 512] [--port 8099] [--bind 127.0.0.1]
//! ```
//!
//! The WAV is cut into `n = round(fs / fps)`-sample frames (the `FrameSpec::n` rule,
//! same as `owb sim`) and a background thread renders them through the photoreal CRT
//! look at the stream's own real-time rate, encoding every frame to JPEG. The latest
//! JPEG lives in a `Mutex<Option<Published>>` with a condvar and a generation counter;
//! a hand-rolled HTTP server on `std::net::TcpListener` publishes it three ways:
//!
//! - `GET /` — a dark page with the tube bezel and `<img src="/stream.mjpg">`;
//! - `GET /stream.mjpg` — `multipart/x-mixed-replace`, one part per new frame;
//! - `GET /frame.jpg` — the latest frame as a single JPEG.
//!
//! No display and no external crate: the host can be headless and the tube is watched
//! from any machine on the LAN. Every connection is handled on its own thread; a
//! malformed request gets a short error status, and a client that disconnects
//! mid-stream only ends its own handler (the write fails, the thread returns).
//!
//! Exit codes: `0` success (`--help`; the server otherwise runs until the process is
//! stopped), `2` bad command line, `1` I/O or unknown profile.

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
use owb_sim::{CrtLook, ScopeProfile, ScopeSim};

use crate::wav::read_wav;

use super::args::{
    frame_len, option_value, parse_bind, parse_port, parse_rate, parse_res_in, Fail,
};

/// Stream rate when `--fps` is not given.
const DEFAULT_FPS: f64 = 30.0;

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
    "usage: owb view <wav> [--profile NAME] [--fps 30] [--res 512] [--port 8099] [--bind 127.0.0.1]\n\n\
     Renders a stereo WAV (left = X, right = Y) through the photoreal CRT look in real\n\
     time, looping forever, and serves the frames over HTTP.\n\n\
     options:\n  \
     --profile <name>  scope preset, default ideal-dc\n  \
     --fps <hz>        stream frame rate, default 30\n  \
     --res <px>        raster edge, default 512 (16..=4096)\n  \
     --port <port>     TCP port, default 8099 (0 = ephemeral)\n  \
     --bind <ip>       interface to listen on, default 127.0.0.1\n\n\
     routes: /  ·  /stream.mjpg  ·  /frame.jpg"
}

/// Parsed command line.
#[derive(Debug)]
struct Args {
    wav: PathBuf,
    profile: String,
    fps: f64,
    res: u32,
    port: u16,
    bind: IpAddr,
}

fn parse_args(args: &[String]) -> Result<Args, Fail> {
    let mut wav: Option<PathBuf> = None;
    let mut profile: Option<String> = None;
    let mut fps = DEFAULT_FPS;
    let mut res = DEFAULT_RES;
    let mut port = DEFAULT_PORT;
    let mut bind = DEFAULT_BIND;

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
            "--profile" => profile = Some(option_value(args, &mut i, inline, "--profile")?),
            "--fps" => {
                let v = option_value(args, &mut i, inline, "--fps")?;
                fps = parse_rate(&v, "--fps")?;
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

    Ok(Args {
        wav,
        profile: profile.unwrap_or_else(|| ScopeProfile::ideal_dc().name),
        fps,
        res,
        port,
        bind,
    })
}

/// Sample rate from a WAV header, without decoding the samples.
///
/// The frame size is `round(fs / fps)` and `read_wav` needs it up front, so the rate
/// has to be known before the read (`hound` is already a dependency of the CLI).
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
    /// Set once when the server shuts down (the tests' clean stop).
    stop: AtomicBool,
    /// Raster edge, for the preview page's `<img>` size.
    res: u32,
    /// Stream rate, for the preview page's caption.
    fps: f64,
}

impl Shared {
    fn new(res: u32, fps: f64) -> Self {
        Self {
            latest: Mutex::new(None),
            condvar: Condvar::new(),
            stop: AtomicBool::new(false),
            res,
            fps,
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

/// Encode an RGB8 raster (`res × res`, `3·res·res` bytes) as a baseline JPEG.
fn encode_jpeg(res: u32, rgb: &[u8], quality: u8) -> io::Result<Vec<u8>> {
    let want = 3 * (res as usize) * (res as usize);
    if res == 0 || rgb.len() != want {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "a {res}x{res} RGB frame needs {want} bytes, got {}",
                rgb.len()
            ),
        ));
    }
    let mut buf = Vec::new();
    {
        let mut encoder = JpegEncoder::new_with_quality(&mut buf, quality);
        encoder
            .encode(rgb, res, res, ExtendedColorType::Rgb8)
            .map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("JPEG encoding failed: {err}"),
                )
            })?;
    }
    Ok(buf)
}

/// The dark preview page: a bezel around the live stream, plus a single-frame fallback.
const INDEX_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>owb live</title>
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
a { color: #64d29a; text-decoration: none; border-bottom: 1px dotted #2f6b4c; }
</style>
</head>
<body>
<main>
  <div class="tube"><img src="/stream.mjpg" width="{{RES}}" height="{{RES}}" alt="live CRT trace"></div>
  <footer>owb live · {{RES}}×{{RES}} · {{FPS}} fps &nbsp;·&nbsp; <a href="/frame.jpg">single frame</a></footer>
  <noscript><p><img src="/frame.jpg" width="{{RES}}" height="{{RES}}" alt="latest CRT frame"></p></noscript>
</main>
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
        .name("owb-view-http".into())
        .spawn(move || {
            while !shared.is_stopping() {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        let shared = Arc::clone(&shared);
                        // A failed spawn drops the connection; it is one client, not the server.
                        let _ = thread::Builder::new()
                            .name("owb-view-conn".into())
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

/// Render the WAV through the CRT look in real time, publishing a JPEG per frame.
fn spawn_render(
    shared: Arc<Shared>,
    mut sim: ScopeSim,
    frames: Vec<Frame>,
    fps: f64,
) -> io::Result<JoinHandle<()>> {
    if frames.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no audio frames to render",
        ));
    }
    let period = Duration::from_secs_f64(1.0 / fps);
    thread::Builder::new()
        .name("owb-view-render".into())
        .spawn(move || {
            let mut next = Instant::now();
            let mut index = 0usize;
            let mut encode_warned = false;
            while !shared.is_stopping() {
                let frame = &frames[index];
                index += 1;
                if index == frames.len() {
                    index = 0;
                }
                let rgb = sim.render_rgb(frame);
                match encode_jpeg(sim.res, &rgb, JPEG_QUALITY) {
                    Ok(jpeg) => shared.publish(jpeg),
                    Err(err) => {
                        // The look produced a raster of the wrong size: a bug, not a
                        // reason to kill the preview. Report once and keep the last frame.
                        if !encode_warned {
                            encode_warned = true;
                            eprintln!("owb view: cannot encode a JPEG frame: {err}");
                        }
                    }
                }
                // Frame k covers `period` of audio: pace to real time, and when a slow
                // `--res` falls behind, drop the backlog instead of sprinting.
                next += period;
                sleep_until(&shared, next);
                let now = Instant::now();
                if now.duration_since(next) > period {
                    next = now;
                }
            }
        })
}

/// Do the work; `Err` carries the exit code and the message.
fn execute(args: &[String]) -> Result<(), Fail> {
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

    // The look, not the profile, owns the live raster: the beam, the bloom and the
    // graticule all run at `--res`, while the analog chain keeps the profile's model
    // of the input stage, fed the WAV's real stream rate.
    profile.fs = fs;
    profile.res = args.res;
    let look = CrtLook {
        res: args.res,
        ..CrtLook::default()
    };
    let sim = ScopeSim::with_look(&profile, look);

    let listener = TcpListener::bind((args.bind, args.port))
        .map_err(|e| Fail::failed(format!("cannot listen on {}:{}: {e}", args.bind, args.port)))?;
    let bound = listener
        .local_addr()
        .map_err(|e| Fail::failed(format!("cannot read the listening address: {e}")))?;

    let shared = Arc::new(Shared::new(args.res, args.fps));
    let renderer = spawn_render(Arc::clone(&shared), sim, frames, args.fps)
        .map_err(|e| Fail::failed(format!("cannot start the render thread: {e}")))?;
    let server = serve(listener, Arc::clone(&shared))
        .map_err(|e| Fail::failed(format!("cannot start the HTTP server: {e}")))?;

    println!("owb view: http://{bound}/");
    let _ = io::stdout().flush();

    // The preview runs until the process is stopped; `serve` only returns on shutdown.
    let _ = server.join();
    shared.stop();
    let _ = renderer.join();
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
            eprintln!("owb view: {}", fail.msg);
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
    use std::net::SocketAddr;
    use std::sync::mpsc;

    /// JPEG SOI / EOI markers.
    const SOI: [u8; 2] = [0xFF, 0xD8];
    const EOI: [u8; 2] = [0xFF, 0xD9];

    /// A tiny frame: a 1 kHz circle at 0.8 full scale, `n` samples at 48 kHz.
    fn circle_frame(n: u32) -> Frame {
        let fs = 48_000.0f64;
        let mut xy = Vec::with_capacity(2 * n as usize);
        for i in 0..n as usize {
            let a = std::f64::consts::TAU * 1000.0 * (i as f64 / fs);
            xy.push((0.8 * a.cos()) as f32);
            xy.push((0.8 * a.sin()) as f32);
        }
        Frame::from_xy(0, n, xy)
    }

    /// Render one frame through the CRT look and encode it exactly as the render loop
    /// does; the result is the frame every route test publishes.
    fn sample_jpeg(res: u32) -> Vec<u8> {
        let mut profile = ScopeProfile::by_name("ideal-dc").expect("the ideal-dc preset exists");
        profile.fs = 48_000.0;
        profile.res = res;
        let mut sim = ScopeSim::with_look(
            &profile,
            CrtLook {
                res,
                ..CrtLook::default()
            },
        );
        let rgb = sim.render_rgb(&circle_frame(400));
        assert_eq!(
            rgb.len(),
            3 * (res * res) as usize,
            "render_rgb raster size"
        );
        encode_jpeg(res, &rgb, JPEG_QUALITY).expect("encode the sample frame")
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

    /// `true` when `buf` holds a complete JPEG (SOI followed by EOI).
    fn has_jpeg(buf: &[u8]) -> bool {
        match buf.windows(2).position(|w| w == SOI) {
            Some(start) => buf[start + 2..].windows(2).any(|w| w == EOI),
            None => false,
        }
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
            let mut sock = TcpStream::connect(self.addr).expect("connect to the view server");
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
                eprintln!("owb view test: the server did not stop within 5 s");
            }
        }
    }

    #[test]
    fn view_serves_frame_jpeg() {
        let jpeg = sample_jpeg(64);
        let server = TestServer::start(Some(jpeg.clone()));

        let raw = server.get("/frame.jpg");
        let (head, body) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        assert!(
            head.to_ascii_lowercase()
                .contains("content-type: image/jpeg"),
            "{head}"
        );
        assert!(body.len() >= 4, "body is {} bytes", body.len());
        assert_eq!(&body[..2], &SOI, "body must start with the JPEG SOI");
        assert_eq!(&body[body.len() - 2..], &EOI, "body must end with the EOI");
        assert_eq!(body, jpeg.as_slice(), "the response is the published frame");
    }

    #[test]
    fn view_index_page_has_stream_img() {
        let server = TestServer::start(Some(sample_jpeg(64)));

        let raw = server.get("/");
        let (head, body) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        assert!(
            head.to_ascii_lowercase()
                .contains("content-type: text/html"),
            "{head}"
        );
        let html = String::from_utf8_lossy(body);
        assert!(
            html.contains(r#"src="/stream.mjpg""#),
            "the page must point the live <img> at /stream.mjpg: {html}"
        );
        assert!(
            html.contains("/frame.jpg"),
            "the page must link the single-frame fallback: {html}"
        );
        assert!(html.contains("owb live"), "the page title is owb live");
    }

    #[test]
    fn view_stream_sends_multipart_parts() {
        let jpeg = sample_jpeg(64);
        let server = TestServer::start(Some(jpeg.clone()));

        let mut sock = TcpStream::connect(server.addr).expect("connect to the stream");
        sock.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set the client read timeout");
        write!(sock, "GET /stream.mjpg HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .expect("send the stream request");
        sock.flush().expect("flush the stream request");

        // Read until one complete part (headers + a full JPEG) has arrived. The head may
        // itself arrive split across reads, so only parse once the blank line is in.
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        while raw.len() < 1 << 20 {
            match sock.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&chunk[..n]);
                    let complete = raw.windows(4).any(|w| w == b"\r\n\r\n");
                    if complete {
                        let (_, body) = split_response(&raw);
                        let boundary = body.windows(BOUNDARY.len() + 2).any(|w| w == b"--owbframe");
                        if boundary && has_jpeg(body) {
                            break;
                        }
                    }
                }
                Err(ref err)
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.kind() == io::ErrorKind::TimedOut =>
                {
                    break
                }
                Err(err) => panic!("reading the multipart stream failed: {err}"),
            }
        }

        let (head, body) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        let lower = head.to_ascii_lowercase();
        assert!(
            lower.contains("multipart/x-mixed-replace"),
            "stream content type: {head}"
        );
        assert!(
            lower.contains("boundary=owbframe"),
            "stream boundary: {head}"
        );
        assert!(
            body.starts_with(b"--owbframe\r\n"),
            "the body must open a part with --owbframe"
        );
        for needle in [&b"Content-Type: image/jpeg"[..], &b"Content-Length: "[..]] {
            assert!(
                body.windows(needle.len()).any(|w| w == needle),
                "each part declares {:?}: {}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&body[..body.len().min(120)])
            );
        }
        assert!(has_jpeg(body), "the part must carry a whole JPEG");

        // Dropping the socket mid-stream disconnects the client; the server must keep
        // serving everyone else.
        drop(sock);
        let raw = server.get("/frame.jpg");
        let (head, body) = split_response(&raw);
        assert!(
            head.starts_with("HTTP/1.1 200 OK"),
            "the server must survive a mid-stream disconnect: {head}"
        );
        assert!(has_jpeg(body));
    }

    #[test]
    fn view_renders_a_frame_to_jpeg() {
        let jpeg = sample_jpeg(64);
        assert_eq!(&jpeg[..2], &SOI, "a JPEG starts with FFD8");
        assert_eq!(&jpeg[jpeg.len() - 2..], &EOI, "a JPEG ends with FFD9");

        let img = image::load_from_memory(&jpeg).expect("the encoded frame decodes");
        assert_eq!(
            (img.width(), img.height()),
            (64, 64),
            "the JPEG decodes to res x res"
        );
        let rgb = img.to_rgb8();
        let mut green = 0usize;
        let mut bright = 0usize;
        for px in rgb.pixels() {
            let [r, g, b] = px.0;
            if g > 40 {
                bright += 1;
            }
            if g > r && g > b && g > 16 {
                green += 1;
            }
        }
        assert!(bright > 0, "the CRT look must light the trace");
        assert!(
            green >= 8,
            "the trace must decode as P31 green, found {green} green pixels of {}",
            64 * 64
        );
    }

    #[test]
    fn view_bad_route_is_404() {
        let server = TestServer::start(Some(sample_jpeg(64)));
        let raw = server.get("/nope");
        let (head, body) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 404 Not Found"), "{head}");
        assert!(!body.is_empty(), "404 must carry a short body");
    }

    #[test]
    fn view_defaults_are_30fps_512_and_8099() {
        let args = parse_args(&["scope.wav".to_string()]).expect("the bare path parses");
        assert_eq!(args.wav, PathBuf::from("scope.wav"));
        assert_eq!(args.profile, "ideal-dc");
        assert_eq!(args.fps, 30.0);
        assert_eq!(args.res, 512);
        assert_eq!(args.port, 8099);
        assert_eq!(args.bind, IpAddr::V4(Ipv4Addr::LOCALHOST));

        let args = parse_args(&[
            "scope.wav".to_string(),
            "--profile=tek-2205-like".to_string(),
            "--fps".to_string(),
            "60".to_string(),
            "--res=256".to_string(),
            "--port".to_string(),
            "0".to_string(),
            "--bind=0.0.0.0".to_string(),
        ])
        .expect("the full command line parses");
        assert_eq!(args.profile, "tek-2205-like");
        assert_eq!(args.fps, 60.0);
        assert_eq!(args.res, 256);
        assert_eq!(args.port, 0);
        assert_eq!(args.bind, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    }

    #[test]
    fn view_bad_arguments_exit_2() {
        let wav = "scope.wav";
        let cases: [(&str, Vec<String>); 7] = [
            ("missing <wav>", Vec::new()),
            ("unknown option", vec![wav.into(), "--bogus".into()]),
            ("extra positional", vec![wav.into(), "other.wav".into()]),
            ("--fps 0", vec![wav.into(), "--fps".into(), "0".into()]),
            (
                "--res too big",
                vec![wav.into(), "--res".into(), "8192".into()],
            ),
            (
                "--port not a number",
                vec![wav.into(), "--port".into(), "http".into()],
            ),
            (
                "--bind not an ip",
                vec![wav.into(), "--bind".into(), "tube".into()],
            ),
        ];
        for (what, argv) in cases {
            let fail = parse_args(&argv).expect_err(what);
            assert_eq!(fail.code, 2, "{what} must be a usage error: {fail:?}");
        }
    }
}
