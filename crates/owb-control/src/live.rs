//! Live OSC over UDP.
//!
//! The byte codec lives in [`crate::osc`] (`decode`, `encode`, `to_event`); this module
//! adds the transport: a UDP socket that turns datagrams into `Event`s on an
//! [`EventQueue`], plus the matching senders in the `/owb/...` namespace.
//!
//! Threading model: the listener owns its socket and is the sole producer of its
//! [`EventQueue`] (SPSC — see [`crate::queue`]), so the audio side may pop from the
//! queue while this thread pushes. `stop` sets a flag that the reader loop checks
//! between datagrams and joins the thread; the socket carries a short read timeout so
//! a quiet network never delays the join by more than that timeout.
//!
//! Namespace, symmetric with [`crate::osc::to_event`]:
//! `/owb/<path> <f32>` -> `Param`, `/owb/scene/<name>` -> `Scene`,
//! `/owb/cue/<name>` -> `Cue`, `/owb/transport <i32 0|1>` -> `Transport`.
//! `Transport::beat` has no wire form, so it comes back as `None`.
//!
//! Robustness: a malformed datagram, an address outside `/owb/...`, a full queue and a
//! socket error all fail quietly — the reader never blocks the socket for the audio
//! thread and never panics on input it did not send itself.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use crate::event::{Event, EventKind};
use crate::osc::{self, OscArg, OscMessage};
use crate::queue::EventQueue;

/// Read timeout of the listener socket. Between datagrams the reader parks in
/// `recv_from` for at most this long, which is what bounds the `stop` join.
const READ_TIMEOUT: Duration = Duration::from_millis(50);

/// Largest possible UDP payload (65535 bytes minus the 8-byte UDP header).
const MAX_DATAGRAM: usize = 65_507;

/// Datagrams handled by one [`drain`] call, so a flood on the socket cannot make a
/// non-blocking drain spin for an unbounded time.
const DRAIN_BATCH: usize = 1024;

/// Consecutive per-datagram errors after which the reader gives up instead of
/// retrying forever (a persistent error would otherwise burn a core).
const MAX_CONSECUTIVE_ERRORS: u32 = 256;

/// A background OSC listener: binds a UDP socket, decodes `/owb/...` datagrams into
/// events stamped with `clock()` (the caller's sample time), and pushes them into the
/// queue. One producer thread owns the socket; `stop` joins it.
pub struct OscListener {
    pub(crate) addr: SocketAddr,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) join: Option<JoinHandle<()>>,
}

impl OscListener {
    /// Bind `bind` (e.g. `"127.0.0.1:8099"`, port 0 = ephemeral) and start the reader
    /// thread. `clock` is called once per received datagram to stamp its event.
    pub fn spawn(
        bind: &str,
        queue: Arc<EventQueue>,
        clock: Box<dyn Fn() -> u64 + Send>,
    ) -> io::Result<Self> {
        let sock = UdpSocket::bind(bind)?;
        let addr = sock.local_addr()?;
        sock.set_read_timeout(Some(READ_TIMEOUT))?;

        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let join = std::thread::Builder::new()
            .name("owb-osc-live".to_string())
            .spawn(move || reader_loop(sock, &queue, clock.as_ref(), &flag))?;

        Ok(Self {
            addr,
            stop,
            join: Some(join),
        })
    }

    /// The bound address (useful with port 0 in tests).
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.addr)
    }

    /// Signal the thread to stop and join it. Idempotent-ish: consumes self.
    pub fn stop(self) {
        let Self { stop, join, .. } = self;
        stop.store(true, Ordering::Release);
        if let Some(handle) = join {
            // The reader reports nothing of interest; a panic inside it must not make
            // shutting the listener down a panic of its own.
            let _ = handle.join();
        }
    }
}

/// "No datagram this time": the read timeout fired, or the socket is non-blocking and
/// empty. Not a reason to give up on the socket.
fn is_no_data(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Errors caused by *traffic* rather than by a broken socket: an interrupted syscall,
/// or an ICMP error delivered in reply to an earlier datagram. Worth retrying, but a
/// long run of them must not spin.
fn is_per_datagram(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
    )
}

/// Decode one datagram and push it as an event. Returns whether an event was pushed:
/// malformed datagrams and addresses outside `/owb/...` are dropped silently, and a
/// full queue drops the event (the reader must never wait for the audio side).
fn push_datagram(datagram: &[u8], queue: &EventQueue, clock: &dyn Fn() -> u64) -> bool {
    let Some(msg) = osc::decode(datagram) else {
        return false;
    };
    let Some(kind) = osc::to_event(&msg) else {
        return false;
    };
    queue.push(Event {
        sample: clock(),
        kind,
    })
}

/// Reader loop of [`OscListener`]: park on the socket, push `/owb/...` events, and
/// return when `stop` is set or the socket fails in a way retrying cannot fix.
fn reader_loop(sock: UdpSocket, queue: &EventQueue, clock: &dyn Fn() -> u64, stop: &AtomicBool) {
    let mut buf = [0u8; MAX_DATAGRAM];
    let mut consecutive_errors = 0u32;
    while !stop.load(Ordering::Acquire) {
        match sock.recv_from(&mut buf) {
            Ok((n, _peer)) => {
                consecutive_errors = 0;
                push_datagram(buf.get(..n).unwrap_or(&[]), queue, clock);
            }
            Err(err) if is_no_data(&err) => continue,
            Err(err) if is_per_datagram(&err) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

/// One-shot, non-blocking drain of whatever is already queued on `sock`: every datagram
/// that decodes to an `/owb/...` event is pushed with `clock()` as its sample time.
/// Returns the number of events pushed. `sock` should be non-blocking (or have a read
/// timeout) — this never waits for data.
///
/// The socket is switched to non-blocking for the call and left that way: a drain is a
/// pull, and a blocking socket would make the next call wait for a datagram that may
/// never come.
pub fn drain(sock: &UdpSocket, queue: &EventQueue, clock: &dyn Fn() -> u64) -> usize {
    // Best effort: if this fails, the socket's own read timeout still ends the loop at
    // the first empty receive.
    let _ = sock.set_nonblocking(true);

    let mut buf = [0u8; MAX_DATAGRAM];
    let mut pushed = 0usize;
    for _ in 0..DRAIN_BATCH {
        match sock.recv_from(&mut buf) {
            Ok((n, _peer)) => {
                if push_datagram(buf.get(..n).unwrap_or(&[]), queue, clock) {
                    pushed += 1;
                }
            }
            Err(err) if is_no_data(&err) => break,
            Err(err) if is_per_datagram(&err) => continue,
            Err(_) => break,
        }
    }
    pushed
}

/// Send one OSC message (encoded by [`crate::osc::encode`]) to `addr`.
pub fn send_message(addr: &str, msg: &OscMessage) -> io::Result<usize> {
    let bytes = osc::encode(msg);
    // One ephemeral socket per call: these sends are one-shot and fire-and-forget, so
    // there is no state worth keeping between calls.
    let sock = UdpSocket::bind(("0.0.0.0", 0))?;
    sock.send_to(&bytes, addr)
}

/// Send an [`Event`] in the `/owb/...` namespace, symmetric with [`crate::osc::to_event`]:
/// `Param` -> `/owb/<path>` f32 value; `Scene` -> `/owb/scene/<name>`; `Cue` ->
/// `/owb/cue/<name>`; `Transport` -> `/owb/transport` i32 0|1.
///
/// Events the namespace cannot express are rejected with `InvalidInput` rather than sent
/// as a datagram that would decode to a different event: an empty or absolute `Param`
/// path, an empty `Scene`/`Cue` name, and the three shapes `/owb/` reserves for the
/// other variants (`transport`, `scene/...`, `cue/...`).
pub fn send_event(addr: &str, ev: &Event) -> io::Result<usize> {
    let msg = message_for(&ev.kind)?;
    send_message(addr, &msg)
}

/// The `/owb/...` message that [`crate::osc::to_event`] maps back to `kind`.
fn message_for(kind: &EventKind) -> io::Result<OscMessage> {
    match kind {
        EventKind::Param { path, value } => {
            // A leading '/' would produce `/owb//...`, and the reserved names are
            // claimed by the other variants before `to_event` reaches its Param arm.
            let unrepresentable = path.is_empty()
                || path.starts_with('/')
                || path == "transport"
                || path.starts_with("scene/")
                || path.starts_with("cue/");
            if unrepresentable {
                return Err(invalid(&format!(
                    "param path {path:?} is not representable under /owb/"
                )));
            }
            Ok(OscMessage {
                address: format!("/owb/{path}"),
                args: vec![OscArg::F32(f64::from(*value as f32))],
            })
        }
        EventKind::Scene { name } => {
            if name.is_empty() {
                return Err(invalid("scene name must not be empty"));
            }
            Ok(OscMessage {
                address: format!("/owb/scene/{name}"),
                args: Vec::new(),
            })
        }
        EventKind::Cue { name } => {
            if name.is_empty() {
                return Err(invalid("cue name must not be empty"));
            }
            Ok(OscMessage {
                address: format!("/owb/cue/{name}"),
                args: Vec::new(),
            })
        }
        // `beat` is local transport state, not a command: it is not sent.
        EventKind::Transport { playing, .. } => Ok(OscMessage {
            address: "/owb/transport".to_string(),
            args: vec![OscArg::I32(if *playing { 1 } else { 0 })],
        }),
    }
}

/// Build the `InvalidInput` error that [`send_event`] returns for an event the
/// namespace cannot carry.
fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osc::{decode, encode, to_event};
    use std::thread;
    use std::time::{Duration, Instant};

    /// The sample time every clock closure in these tests reports.
    const FIXED: u64 = 1234;

    fn scene_msg(name: &str) -> OscMessage {
        OscMessage {
            address: format!("/owb/scene/{name}"),
            args: Vec::new(),
        }
    }

    /// One representative of every [`EventKind`] variant (values that survive the
    /// 32-bit float wire unchanged, so round-trips compare exactly).
    fn every_kind() -> Vec<EventKind> {
        vec![
            EventKind::Param {
                path: "fit.margin".to_string(),
                value: 0.25,
            },
            EventKind::Scene {
                name: "intro".to_string(),
            },
            EventKind::Cue {
                name: "drop".to_string(),
            },
            EventKind::Transport {
                playing: true,
                beat: None,
            },
            EventKind::Transport {
                playing: false,
                beat: None,
            },
        ]
    }

    fn rx_socket() -> (UdpSocket, SocketAddr) {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind loopback receiver");
        sock.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout");
        let addr = sock.local_addr().expect("receiver addr");
        (sock, addr)
    }

    #[test]
    fn drain_pushes_only_owb_events() {
        let (rx, target) = rx_socket();
        let tx = UdpSocket::bind("127.0.0.1:0").expect("bind sender");

        // A malformed datagram, an address outside the namespace, then the good one.
        tx.send_to(b"\x00\x01garbage-not-osc", target)
            .expect("send garbage");
        let other = OscMessage {
            address: "/other/x".to_string(),
            args: vec![OscArg::F32(1.0)],
        };
        tx.send_to(&encode(&other), target).expect("send /other/");
        tx.send_to(&encode(&scene_msg("intro")), target)
            .expect("send /owb/scene/intro");

        let queue = EventQueue::new(8);
        let clock = || FIXED;

        // Bounded poll: `drain` is non-blocking, so retry until the datagrams land.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut pushed = 0usize;
        while pushed == 0 {
            pushed += drain(&rx, &queue, &clock);
            assert!(
                Instant::now() < deadline,
                "no /owb/ event was drained within 2 s"
            );
            if pushed == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }

        // The rejected datagrams were sent first, so once the good one is through they
        // have been consumed too: only ever one event may appear.
        let quiesce = Instant::now() + Duration::from_millis(100);
        loop {
            pushed += drain(&rx, &queue, &clock);
            assert_eq!(pushed, 1, "only the /owb/ datagram may produce an event");
            assert_eq!(queue.len(), 1, "the queue holds exactly one event");
            if Instant::now() >= quiesce {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(
            queue.pop(),
            Some(Event {
                sample: FIXED,
                kind: EventKind::Scene {
                    name: "intro".to_string()
                },
            })
        );
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn drain_on_an_idle_socket_pushes_nothing() {
        let (rx, _) = rx_socket();
        let queue = EventQueue::new(4);
        let clock = || FIXED;
        assert_eq!(drain(&rx, &queue, &clock), 0);
        assert!(queue.is_empty());
        assert_eq!(drain(&rx, &queue, &clock), 0);
        assert!(queue.is_empty());
    }

    #[test]
    fn drain_stamps_each_event_with_the_clock() {
        let (rx, target) = rx_socket();
        let tx = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
        tx.send_to(&encode(&scene_msg("one")), target)
            .expect("send one");
        tx.send_to(&encode(&scene_msg("two")), target)
            .expect("send two");

        let queue = EventQueue::new(8);
        // A clock that advances by one per stamped event.
        let tick = std::cell::Cell::new(100u64);
        let clock = || {
            let now = tick.get();
            tick.set(now + 1);
            now
        };

        let deadline = Instant::now() + Duration::from_secs(2);
        while queue.len() < 2 {
            drain(&rx, &queue, &clock);
            assert!(Instant::now() < deadline, "two events within 2 s");
            thread::sleep(Duration::from_millis(1));
        }

        let mut samples: Vec<u64> = std::iter::from_fn(|| queue.pop())
            .map(|e| e.sample)
            .collect();
        samples.sort_unstable();
        assert_eq!(samples, vec![100, 101], "one clock call per pushed event");
        assert_eq!(tick.get(), 102, "clock is not called for ignored datagrams");
    }

    #[test]
    fn send_message_roundtrips_through_the_codec() {
        let (rx, target) = rx_socket();
        let msg = OscMessage {
            address: "/owb/fit.margin".to_string(),
            args: vec![OscArg::F32(0.25)],
        };
        let sent = send_message(&target.to_string(), &msg).expect("send_message");
        assert_eq!(sent, encode(&msg).len(), "byte count is the encoded length");

        let mut buf = [0u8; MAX_DATAGRAM];
        let (n, _) = rx.recv_from(&mut buf).expect("receive the message");
        assert_eq!(n, sent);
        assert_eq!(decode(&buf[..n]), Some(msg));
    }

    #[test]
    fn send_event_roundtrips_every_kind() {
        let (rx, target) = rx_socket();
        let addr = target.to_string();
        let mut buf = [0u8; MAX_DATAGRAM];

        for kind in every_kind() {
            let ev = Event {
                sample: 7,
                kind: kind.clone(),
            };
            let sent = send_event(&addr, &ev).expect("send_event");
            let (n, _) = rx.recv_from(&mut buf).expect("receive the event datagram");
            assert_eq!(sent, n, "byte count for {kind:?}");
            let msg = decode(&buf[..n]).expect("an encoded event must decode");
            assert_eq!(to_event(&msg), Some(kind), "round trip via {msg:?}");
        }
    }

    #[test]
    fn send_event_rejects_unrepresentable_events() {
        let rejected = [
            EventKind::Param {
                path: String::new(),
                value: 1.0,
            },
            EventKind::Param {
                path: "/owb/x".to_string(),
                value: 1.0,
            },
            EventKind::Param {
                path: "transport".to_string(),
                value: 1.0,
            },
            EventKind::Param {
                path: "scene/wide".to_string(),
                value: 1.0,
            },
            EventKind::Param {
                path: "cue/1".to_string(),
                value: 1.0,
            },
            EventKind::Scene {
                name: String::new(),
            },
            EventKind::Cue {
                name: String::new(),
            },
        ];
        for kind in rejected {
            let err = send_event(
                "127.0.0.1:9",
                &Event {
                    sample: 0,
                    kind: kind.clone(),
                },
            )
            .expect_err("must be rejected before any datagram is sent");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "for {kind:?}");
        }
    }

    #[test]
    fn sends_report_bad_addresses_instead_of_panicking() {
        let msg = OscMessage {
            address: "/owb/x".to_string(),
            args: vec![OscArg::F32(1.0)],
        };
        assert!(send_message("300.0.0.1:9", &msg).is_err());
        assert!(send_message("not-a-socket-addr", &msg).is_err());
        let ev = Event {
            sample: 0,
            kind: EventKind::Scene {
                name: "wide".to_string(),
            },
        };
        assert!(send_event("300.0.0.1:9", &ev).is_err());
    }

    #[test]
    fn listener_spawns_delivers_and_stops() {
        let queue = Arc::new(EventQueue::new(8));
        let listener = OscListener::spawn("127.0.0.1:0", Arc::clone(&queue), Box::new(|| FIXED))
            .expect("spawn listener");
        let addr = listener.local_addr().expect("listener addr");
        assert_ne!(addr.port(), 0, "ephemeral port is reported");

        let msg = OscMessage {
            address: "/owb/cue/drop".to_string(),
            args: Vec::new(),
        };
        assert!(send_message(&addr.to_string(), &msg).expect("send cue") > 0);

        let deadline = Instant::now() + Duration::from_secs(2);
        let ev = loop {
            if let Some(ev) = queue.pop() {
                break ev;
            }
            assert!(
                Instant::now() < deadline,
                "the listener delivered no event within 2 s"
            );
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(
            ev,
            Event {
                sample: FIXED,
                kind: EventKind::Cue {
                    name: "drop".to_string()
                },
            }
        );
        assert_eq!(queue.pop(), None);

        // `stop` joins the reader thread; the read timeout bounds the join.
        let started = Instant::now();
        listener.stop();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stop took {:?}",
            started.elapsed()
        );

        // The socket is closed with the thread, so nothing more arrives.
        let _ = send_message(&addr.to_string(), &msg);
        thread::sleep(Duration::from_millis(50));
        assert!(queue.is_empty(), "a stopped listener must not push events");
    }

    #[test]
    fn spawn_reports_bind_errors_without_panicking() {
        let queue = Arc::new(EventQueue::new(4));
        assert!(
            OscListener::spawn("300.1.1.1:0", Arc::clone(&queue), Box::new(|| 0)).is_err(),
            "an unparsable address is an error, not a panic"
        );

        // A port already bound by this process is an error too.
        let held = UdpSocket::bind("127.0.0.1:0").expect("hold a port");
        let addr = held.local_addr().expect("held addr");
        assert!(
            OscListener::spawn(&addr.to_string(), Arc::clone(&queue), Box::new(|| 0)).is_err(),
            "binding a port that is in use must fail"
        );
        assert!(queue.is_empty());
    }
}
