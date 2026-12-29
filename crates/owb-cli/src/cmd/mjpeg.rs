//! The HTTP MJPEG preview server `owb view` and `owb scope` share.
//!
//! Both commands render frames on a background thread and publish the newest JPEG into a
//! latest-frame slot; this module owns that slot ([`Shared`]), the JPEG encoder and the
//! hand-rolled HTTP server on `std::net::TcpListener` with its three routes:
//!
//! - `GET /` — the command's own preview page (`<img src="/stream.mjpg">`, a `/frame.jpg`
//!   fallback and the fullscreen toggle on `owb scope`), built by [`PreviewSite::index_html`];
//! - `GET /stream.mjpg` — `multipart/x-mixed-replace`, one part per new frame;
//! - `GET /frame.jpg` — the latest frame as a single JPEG (`200 OK`, `image/jpeg`, or
//!   `503` when no frame has been published within [`FIRST_FRAME_WAIT`]).
//!
//! Every connection is handled on its own thread; a malformed request gets a short error
//! status, and a client that disconnects mid-stream only ends its own handler (the write
//! fails, the thread returns). The accept loop polls a stop flag so the server joins
//! promptly once [`Shared::stop`] is called. The two commands differ only in the page and
//! the thread names, so those live behind one small [`PreviewSite`] impl per command.

use std::io::{self, Read, Write};
use std::marker::PhantomData;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;

/// JPEG quality of a published frame: visually clean for a 1-px trace, cheap to encode.
pub(crate) const JPEG_QUALITY: u8 = 85;

/// MIME boundary of the `multipart/x-mixed-replace` stream.
pub(crate) const BOUNDARY: &str = "owbframe";

/// Longest request line accepted; anything longer is truncated (the route then 404s).
const MAX_REQUEST_LINE: usize = 8192;

/// How long a `/frame.jpg` request waits for the render thread's first frame.
pub(crate) const FIRST_FRAME_WAIT: Duration = Duration::from_secs(2);

/// Read timeout on a client connection: browsers open speculative sockets and idle.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Write timeout: a stalled client must not pin its handler thread forever.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Accept-loop poll interval (the listener is non-blocking so the stop flag is seen).
const ACCEPT_POLL: Duration = Duration::from_millis(5);

/// Condvar wait slice: bounds how long a stream handler takes to notice a stop.
const STOP_SLICE: Duration = Duration::from_millis(100);

/// What differs between the two preview commands: the `/` page and the thread names.
pub(crate) trait PreviewSite: Send + Sync + 'static {
    /// The command's preview page for a `res × res` raster at `fps`.
    fn index_html(res: u32, fps: f64) -> String;

    /// Prefix of the server and connection thread names (`<name>-http`, `<name>-conn`).
    fn thread_name() -> &'static str;
}

/// Encode one raster (`res × res`) as a baseline JPEG: RGB8 or L8 per `color`.
///
/// `res == 0` or a byte count that does not match `color` is an `InvalidInput` error naming
/// the raster and its expected size; an encoder failure is `InvalidData`.
pub(crate) fn encode_jpeg(
    res: u32,
    image: &[u8],
    color: ExtendedColorType,
    quality: u8,
) -> io::Result<Vec<u8>> {
    let (channels, what) = match color {
        ExtendedColorType::Rgb8 => (3usize, "RGB"),
        ExtendedColorType::L8 => (1usize, "gray"),
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("a preview frame is RGB8 or L8, not {other:?}"),
            ))
        }
    };
    let want = channels * (res as usize) * (res as usize);
    if res == 0 || image.len() != want {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "a {res}x{res} {what} frame needs {want} bytes, got {}",
                image.len()
            ),
        ));
    }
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

/// One encoded frame, tagged with the generation that produced it.
#[derive(Debug, Clone)]
pub(crate) struct Published {
    /// Monotonic publication counter; waiters ask for something strictly newer.
    pub(crate) generation: u64,
    /// JPEG bytes, shared so a slow stream client costs no copy.
    pub(crate) jpeg: Arc<Vec<u8>>,
}

/// The latest-frame slot plus the shutdown flag: everything the HTTP side needs.
pub(crate) struct Shared<P: PreviewSite> {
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
    /// The command this slot serves (page and thread names).
    _site: PhantomData<fn() -> P>,
}

impl<P: PreviewSite> Shared<P> {
    pub(crate) fn new(res: u32, fps: f64) -> Self {
        Self {
            latest: Mutex::new(None),
            condvar: Condvar::new(),
            stop: AtomicBool::new(false),
            res,
            fps,
            error: Mutex::new(None),
            _site: PhantomData,
        }
    }

    /// The lock, recovered even if another thread panicked while holding it.
    pub(crate) fn slot(&self) -> MutexGuard<'_, Option<Published>> {
        self.latest.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Publish `jpeg` as the newest frame and wake every waiting stream handler.
    pub(crate) fn publish(&self, jpeg: Vec<u8>) {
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
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.condvar.notify_all();
    }

    /// Has `stop` been set?
    pub(crate) fn is_stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Record the first failure that stopped the render thread.
    pub(crate) fn fail(&self, message: String) {
        let mut slot = self.error.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(message);
        }
    }

    /// The recorded render failure, if any.
    pub(crate) fn take_error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Block until a frame newer than `after` exists; `None` when stopping.
    pub(crate) fn wait_newer(&self, after: u64) -> Option<Published> {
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
    pub(crate) fn wait_for_first(&self, timeout: Duration) -> Option<Published> {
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
fn stream_multipart<P: PreviewSite>(stream: &mut TcpStream, shared: &Shared<P>) -> io::Result<()> {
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
fn handle_conn<P: PreviewSite>(mut stream: TcpStream, shared: Arc<Shared<P>>) {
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
            let body = P::index_html(shared.res, shared.fps);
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
pub(crate) fn serve<P: PreviewSite>(
    listener: TcpListener,
    shared: Arc<Shared<P>>,
) -> io::Result<JoinHandle<()>> {
    listener.set_nonblocking(true)?;
    thread::Builder::new()
        .name(format!("{}-http", P::thread_name()))
        .spawn(move || {
            while !shared.is_stopping() {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        let shared = Arc::clone(&shared);
                        // A failed spawn drops the connection; it is one client, not the server.
                        let _ = thread::Builder::new()
                            .name(format!("{}-conn", P::thread_name()))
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
pub(crate) fn sleep_until<P: PreviewSite>(shared: &Shared<P>, deadline: Instant) {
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
