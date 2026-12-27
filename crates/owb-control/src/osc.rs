//! OSC 1.0 message encode/decode + address mapping.
//!
//! Pure bytes — no sockets, no external crate. A message is
//! `<address-string><type-tag-string><args>`; every string is NUL-terminated and
//! zero-padded to a multiple of 4 bytes (the NUL included), numbers big-endian.
//!
//! Addresses: [`to_event`] maps the legacy `/owb/<path>`, `/owb/scene/<name>`,
//! `/owb/cue/<name>` and `/owb/transport` forms onto [`EventKind`]; [`to_param`] parses
//! the registry route `/owb/param/<group>/<name>`, where a dot in a
//! parameter id is a slash in the path (`/owb/param/xform/rz` -> `xform.rz`); [`to_session`]
//! parses the live session verbs `/owb/session/next|prev|hold|resume` and
//! `/owb/session/scene/<name>`. The param routes meet: a well-formed param
//! write becomes the same [`EventKind::Param`] the dotted legacy form produces, so the
//! listener layer needs no new message type.
use std::fmt;

use owb_params::{table, ParamSpec};

use crate::event::EventKind;

#[derive(Debug, Clone, PartialEq)]
pub enum OscArg {
    F32(f64),
    I32(i32),
    Str(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct OscMessage {
    pub address: String,
    pub args: Vec<OscArg>,
}

/// Length of an OSC-string block: bytes including the NUL, rounded up to a multiple of 4.
fn padded_len(len_with_nul: usize) -> usize {
    len_with_nul.div_ceil(4) * 4
}

/// Read one OSC-string at `*off`, advance `*off` past its padding.
/// Returns `None` when the NUL terminator or the padding is missing, or when the
/// string is not valid UTF-8.
fn read_string(bytes: &[u8], off: &mut usize) -> Option<String> {
    let start = *off;
    let tail = bytes.get(start..)?;
    let nul = tail.iter().position(|&b| b == 0)?;
    let text = std::str::from_utf8(tail.get(..nul)?).ok()?;
    let end = start.checked_add(padded_len(nul + 1))?;
    if end > bytes.len() {
        return None;
    }
    *off = end;
    Some(text.to_string())
}

/// Read one big-endian payload word (`i32`/`f32`) at `*off`.
fn read_word(bytes: &[u8], off: &mut usize) -> Option<[u8; 4]> {
    let start = *off;
    let end = start.checked_add(4)?;
    let mut word = [0u8; 4];
    word.copy_from_slice(bytes.get(start..end)?);
    *off = end;
    Some(word)
}

/// Read one big-endian double (`d`, 8 payload bytes) at `*off`.
fn read_double(bytes: &[u8], off: &mut usize) -> Option<f64> {
    let start = *off;
    let end = start.checked_add(8)?;
    let mut word = [0u8; 8];
    word.copy_from_slice(bytes.get(start..end)?);
    *off = end;
    Some(f64::from_be_bytes(word))
}

/// Decode one OSC 1.0 message from a datagram (None when malformed or not a message).
pub fn decode(bytes: &[u8]) -> Option<OscMessage> {
    if bytes.is_empty() || bytes.starts_with(b"#bundle") {
        return None;
    }

    let mut off = 0usize;
    let address = read_string(bytes, &mut off)?;
    // An address pattern is a non-empty path beginning with '/'.
    if !address.starts_with('/') {
        return None;
    }

    // A message without a type-tag string carries no arguments.
    if off == bytes.len() {
        return Some(OscMessage {
            address,
            args: Vec::new(),
        });
    }

    // Tolerate up to three stray NUL bytes between the address and the type-tag
    // string: some senders pad the address block to a full 4 bytes on top of its
    // terminator. A well-formed message has none.
    if bytes.get(off) != Some(&b',') {
        let mut skipped = 0u8;
        while skipped < 3 && bytes.get(off) == Some(&0) {
            off += 1;
            skipped += 1;
        }
        // Trailing NULs with no tag string behind them are not a message.
        if skipped == 0 || bytes.get(off) != Some(&b',') {
            return None;
        }
    }

    let tags = read_string(bytes, &mut off)?;
    let mut args = Vec::new();
    for &tag in tags.as_bytes().iter().skip(1) {
        match tag {
            b'i' => args.push(OscArg::I32(i32::from_be_bytes(read_word(bytes, &mut off)?))),
            b'f' => args.push(OscArg::F32(
                f32::from_be_bytes(read_word(bytes, &mut off)?) as f64
            )),
            // OSC 1.1's 64-bit double carries an f64 already; the numeric variant stores
            // f64, so the value survives exactly without a new `OscArg` variant (which
            // would break exhaustive matches in downstream crates).
            b'd' => args.push(OscArg::F32(read_double(bytes, &mut off)?)),
            b's' => args.push(OscArg::Str(read_string(bytes, &mut off)?)),
            // OSC 1.0 "true"/"false" carry no payload bytes.
            b'T' => args.push(OscArg::I32(1)),
            b'F' => args.push(OscArg::I32(0)),
            // Unknown or unsupported tags (h/b/c/r/m, arrays) are malformed here.
            _ => return None,
        }
    }

    // Trailing bytes mean the datagram is not exactly one OSC message.
    if off != bytes.len() {
        return None;
    }
    Some(OscMessage { address, args })
}

/// Encode one OSC 1.0 message (4-byte aligned, big-endian).
pub fn encode(msg: &OscMessage) -> Vec<u8> {
    let mut out = Vec::new();
    write_string(&mut out, &msg.address);

    // Always emit a type-tag string; for no arguments it is the bare ",".
    let mut tags = String::with_capacity(msg.args.len() + 1);
    tags.push(',');
    for arg in &msg.args {
        tags.push(match arg {
            OscArg::F32(_) => 'f',
            OscArg::I32(_) => 'i',
            OscArg::Str(_) => 's',
        });
    }
    write_string(&mut out, &tags);

    for arg in &msg.args {
        match arg {
            OscArg::F32(v) => out.extend_from_slice(&(*v as f32).to_be_bytes()),
            OscArg::I32(v) => out.extend_from_slice(&v.to_be_bytes()),
            OscArg::Str(s) => write_string(&mut out, s),
        }
    }
    out
}

/// Append one OSC-string: bytes, NUL terminator, zero padding to a multiple of 4.
fn write_string(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(s.as_bytes());
    out.push(0);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

/// Numeric argument as f64 (`i` widened, `f` kept, strings ignored).
fn numeric(arg: &OscArg) -> Option<f64> {
    match arg {
        OscArg::F32(v) => Some(*v),
        OscArg::I32(v) => Some(*v as f64),
        OscArg::Str(_) => None,
    }
}

// ---------------------------------------------------------- /owb/param route (s1-06)

/// A resolved parameter write: the registry entry it targets and the value to apply.
///
/// `value` has already gone through [`ParamSpec::resolve`], so it is inside the spec's
/// range (or the spec's default when the argument was not finite). A stepped parameter's
/// value is its 0-based index — the resolver clamps it, the applying consumer rounds.
#[derive(Debug, Clone, PartialEq)]
pub struct ParamMsg {
    pub param: &'static ParamSpec,
    pub value: f64,
}

/// What a `/owb/param/<group>/<name>` address parsed to.
#[derive(Debug, Clone, PartialEq)]
pub enum ParamRoute {
    /// `… <value>`: a write of the resolved value.
    Set(ParamMsg),
    /// No argument: a query for the parameter's current value. The parse only names the
    /// entry; reading the live value is the replying layer's job (the listener in
    /// [`crate::live`] cannot reply, so [`to_event`] drops the query form).
    Query(&'static ParamSpec),
}

/// Why a `/owb/param/...` message was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamError {
    /// The address names no id (`/owb/param`, `/owb/param/`).
    MissingId,
    /// The path names an id the registry does not have.
    UnknownId { id: String },
    /// A write takes exactly one argument; this message carried more.
    TooManyArgs { count: usize },
    /// The single argument is not a number (a string, or an unsupported tag).
    NotNumeric,
}

impl fmt::Display for ParamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParamError::MissingId => f.write_str("/owb/param needs a <group>/<name> parameter id"),
            ParamError::UnknownId { id } => write!(f, "unknown parameter id {id:?}"),
            ParamError::TooManyArgs { count } => {
                write!(f, "/owb/param takes one value, got {count} arguments")
            }
            ParamError::NotNumeric => f.write_str("/owb/param value must be a number"),
        }
    }
}

impl std::error::Error for ParamError {}

/// Parse the registry route `/owb/param/<group>/<name>`: slashes in the
/// path are dots in the id (`/owb/param/xform/rz` -> `xform.rz`), the id is looked up in
/// the built-in [`table::registry`], and a numeric argument is clamped through
/// [`ParamSpec::resolve`].
///
/// `None` when the address is outside the `/owb/param` subtree. `Some(Err(..))` when it
/// is inside but malformed — a missing or unknown id, more than one argument, or a
/// non-numeric value: the subtree is reserved, so no malformed route falls through to
/// the legacy `/owb/<path>` mapping. Zero arguments is the query form, not an error.
///
/// A write accepts the OSC `f` (float), `i` (int) and `d` (double) argument types; the
/// first of those is the only argument a well-formed message may carry.
pub fn to_param(msg: &OscMessage) -> Option<Result<ParamRoute, ParamError>> {
    let rest = if msg.address == "/owb/param" {
        ""
    } else {
        msg.address.strip_prefix("/owb/param/")?
    };
    if rest.is_empty() {
        return Some(Err(ParamError::MissingId));
    }
    let id = rest.replace('/', ".");
    let Some(param) = table::registry().get(&id) else {
        return Some(Err(ParamError::UnknownId { id }));
    };
    match msg.args.as_slice() {
        [] => Some(Ok(ParamRoute::Query(param))),
        [arg] => match numeric(arg) {
            Some(value) => Some(Ok(ParamRoute::Set(ParamMsg {
                param,
                value: param.resolve(value),
            }))),
            None => Some(Err(ParamError::NotNumeric)),
        },
        args => Some(Err(ParamError::TooManyArgs { count: args.len() })),
    }
}

// ------------------------------------------------------- /owb/session route (s2-06)

/// What a live-session address parsed to.
///
/// The session verbs have no argument of their own (the jump verbs take their quantise from
/// the caller of `Session::on_osc`), so the route is pure data the session can dispatch
/// directly. A scene's name travels in the path, like the legacy `/owb/scene/<name>` route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRoute {
    /// `/owb/session/scene/<name>`: switch to the scene called `name`.
    Scene(String),
    /// `/owb/session/next`.
    Next,
    /// `/owb/session/prev`.
    Prev,
    /// `/owb/session/hold`.
    Hold,
    /// `/owb/session/resume`.
    Resume,
}

/// Why a `/owb/session/...` message was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRouteError {
    /// The scene path names no scene (`/owb/session/scene`, `/owb/session/scene/`).
    MissingSceneName,
    /// The path names a scene the project does not have (reported by the session, which
    /// owns the project's scene table).
    UnknownScene { name: String },
}

impl fmt::Display for SessionRouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionRouteError::MissingSceneName => {
                f.write_str("/owb/session/scene needs a <name> scene path")
            }
            SessionRouteError::UnknownScene { name } => write!(f, "unknown scene {name:?}"),
        }
    }
}

impl std::error::Error for SessionRouteError {}

/// Parse the live-session verbs `/owb/session/next`, `/owb/session/prev`,
/// `/owb/session/hold`, `/owb/session/resume` and `/owb/session/scene/<name>` (task
/// `s2-06`).
///
/// Returns `None` when the address is not one of those five verbs — the other session
/// addresses (`goto`, `transport`, `tempo`) and everything outside the `/owb/session/…`
/// subtree belong to `Session::on_osc`'s own dispatch and the legacy mappings. `Some(Err(..))`
/// when the address is a scene path with no name: like `/owb/param`, the scene subtree is
/// reserved, so a malformed path never falls through to another mapping.
pub fn to_session(msg: &OscMessage) -> Option<Result<SessionRoute, SessionRouteError>> {
    let rest = msg.address.strip_prefix("/owb/session/")?;
    let route = match rest {
        "next" => Ok(SessionRoute::Next),
        "prev" => Ok(SessionRoute::Prev),
        "hold" => Ok(SessionRoute::Hold),
        "resume" => Ok(SessionRoute::Resume),
        "scene" => Err(SessionRouteError::MissingSceneName),
        _ => match rest.strip_prefix("scene/") {
            Some("") => Err(SessionRouteError::MissingSceneName),
            Some(name) => Ok(SessionRoute::Scene(name.to_string())),
            None => return None,
        },
    };
    Some(route)
}

/// `/owb/<path> <value>` -> EventKind::Param { path, value }; `/owb/param/<group>/<name>
/// <value>` -> the same Param event with the registry id as its path (the route of
/// [`to_param`], clamped through the registry); `/owb/scene/<name>` -> Scene;
/// `/owb/cue/<name>` -> Cue; `/owb/transport <0|1>` -> Transport. None otherwise —
/// including a `/owb/param/...` query (this layer cannot reply), a malformed param route
/// (its structured error is [`to_param`]'s to report) and the `/owb/session/...` verbs
/// (they are read by `owb-project::Session::on_osc`, via [`to_session`], and are not
/// legacy [`EventKind`] values).
pub fn to_event(msg: &OscMessage) -> Option<EventKind> {
    // The registry route owns the `/owb/param` subtree: a write is a Param event in the
    // legacy shape, so every consumer of `to_event` sees it without a new message type.
    if msg.address == "/owb/param" || msg.address.starts_with("/owb/param/") {
        return match to_param(msg) {
            Some(Ok(ParamRoute::Set(ParamMsg { param, value }))) => Some(EventKind::Param {
                path: param.id.to_string(),
                value,
            }),
            Some(Ok(ParamRoute::Query(_))) | Some(Err(_)) | None => None,
        };
    }

    let rest = msg.address.strip_prefix("/owb/")?;

    if let Some(name) = rest.strip_prefix("scene/") {
        return if name.is_empty() {
            None
        } else {
            Some(EventKind::Scene {
                name: name.to_string(),
            })
        };
    }
    if let Some(name) = rest.strip_prefix("cue/") {
        return if name.is_empty() {
            None
        } else {
            Some(EventKind::Cue {
                name: name.to_string(),
            })
        };
    }
    if rest == "transport" {
        return match msg.args.first() {
            Some(OscArg::I32(0)) => Some(EventKind::Transport {
                playing: false,
                beat: None,
            }),
            Some(OscArg::I32(1)) => Some(EventKind::Transport {
                playing: true,
                beat: None,
            }),
            _ => None,
        };
    }
    if rest.is_empty() {
        return None;
    }

    let value = msg.args.iter().find_map(numeric)?;
    Some(EventKind::Param {
        path: rest.to_string(),
        value,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(address: &str, args: Vec<OscArg>) -> OscMessage {
        OscMessage {
            address: address.to_string(),
            args,
        }
    }

    /// The f64 value a 32-bit wire float decodes back to.
    fn f32_of(v: f64) -> f64 {
        v as f32 as f64
    }

    /// The registry entry with `id`, to compare a parsed route against the table.
    fn spec(id: &str) -> &'static ParamSpec {
        table::registry().get(id).expect("id is in the registry")
    }

    /// Build and decode one message carrying the OSC 1.1 `d` (double) tag: the encoder
    /// only emits `f`, so the wire form is assembled from the same padding rule.
    fn double_msg(address: &str, value: f64) -> OscMessage {
        let mut bytes = Vec::new();
        write_string(&mut bytes, address);
        write_string(&mut bytes, ",d");
        bytes.extend_from_slice(&value.to_be_bytes());
        decode(&bytes).expect("double message decodes")
    }

    /// The [`ParamMsg`] of a parsed write, or a panic naming what came back instead.
    fn set_of(route: Option<Result<ParamRoute, ParamError>>) -> ParamMsg {
        match route {
            Some(Ok(ParamRoute::Set(p))) => p,
            other => panic!("expected a Set route, got {other:?}"),
        }
    }

    #[test]
    fn roundtrip_param_message() {
        let m = msg("/owb/fit.margin", vec![OscArg::F32(0.1)]);
        let bytes = encode(&m);
        let back = decode(&bytes).expect("well-formed message decodes");
        assert_eq!(back.address, "/owb/fit.margin");
        assert_eq!(back.args, vec![OscArg::F32(f32_of(0.1))]);
        // Byte-for-byte stable re-encode.
        assert_eq!(encode(&back), bytes);
    }

    #[test]
    fn roundtrip_scene_message() {
        let m = msg("/owb/scene/wide", vec![OscArg::Str("wide".to_string())]);
        let bytes = encode(&m);
        let back = decode(&bytes).expect("scene message decodes");
        assert_eq!(back, m);
        assert_eq!(encode(&back), bytes);
    }

    #[test]
    fn roundtrip_no_arg_message() {
        let m = msg("/owb/transport", Vec::new());
        let bytes = encode(&m);
        let back = decode(&bytes).expect("no-arg message decodes");
        assert_eq!(back, m);
        assert_eq!(encode(&back), bytes);
        // No-arg messages may also arrive without any type-tag string at all.
        let bare = b"/owb/transport\0\0".to_vec();
        assert_eq!(decode(&bare), Some(m));
    }

    #[test]
    fn roundtrip_unaligned_address_and_strings() {
        // Address length 6 (2 pad bytes) plus strings of length 4 and 0.
        let m = msg(
            "/owb/x",
            vec![OscArg::Str("abcd".to_string()), OscArg::Str(String::new())],
        );
        let bytes = encode(&m);
        assert_eq!(bytes.len() % 4, 0, "encoded message stays 4-byte aligned");
        let back = decode(&bytes).expect("unaligned message decodes");
        assert_eq!(back, m);
    }

    #[test]
    fn roundtrip_i32_and_mixed_args() {
        let m = msg(
            "/owb/x",
            vec![OscArg::I32(-7), OscArg::F32(1.5), OscArg::Str("s".into())],
        );
        let back = decode(&encode(&m)).expect("mixed message decodes");
        assert_eq!(back, m);
    }

    #[test]
    fn accepts_true_false_tags() {
        let bytes = b"/owb/x\0\0,TF\0".to_vec();
        let m = decode(&bytes).expect("T/F tags decode");
        assert_eq!(m.args, vec![OscArg::I32(1), OscArg::I32(0)]);
    }

    #[test]
    fn decode_accepts_double_tag() {
        // OSC 1.1 `d`: eight payload bytes, big-endian. The exact f64 survives (no
        // f32 rounding) in the numeric variant.
        let m = double_msg("/owb/x", 0.1);
        assert_eq!(m.address, "/owb/x");
        assert_eq!(m.args, vec![OscArg::F32(0.1)]);
        let big = double_msg("/owb/x", 123_456_789.125);
        assert_eq!(big.args, vec![OscArg::F32(123_456_789.125)]);
        // Truncated payload is malformed, like any other tag.
        let mut cut = b"/owb/x\0\0,d\0\0".to_vec();
        cut.extend_from_slice(&1.5f64.to_be_bytes()[..7]);
        assert_eq!(decode(&cut), None);
    }

    #[test]
    fn decode_acceptance_literal_to_param() {
        // The literal from the brief, plus the big-endian f32 payload 0.1.
        let mut bytes = b"/owb/fit.margin\0\0\0\0,f\0\0".to_vec();
        bytes.extend_from_slice(&0.1f32.to_be_bytes());
        let m = decode(&bytes).expect("acceptance literal decodes");
        assert_eq!(m.address, "/owb/fit.margin");
        match to_event(&m) {
            Some(EventKind::Param { path, value }) => {
                assert_eq!(path, "fit.margin");
                assert!((value - 0.1).abs() < 1e-6, "value was {value}");
            }
            other => panic!("expected Param, got {other:?}"),
        }
    }

    #[test]
    fn to_event_param_from_f32() {
        // Wire floats are f32, so the decoded value is the f32-rounded one.
        let on_wire = f32_of(0.1);
        let m = msg("/owb/fit.margin", vec![OscArg::F32(on_wire)]);
        assert_eq!(
            to_event(&m),
            Some(EventKind::Param {
                path: "fit.margin".to_string(),
                value: on_wire
            })
        );
        // A Param built from a raw f64 keeps the wider value untouched.
        match to_event(&msg("/owb/fit.margin", vec![OscArg::F32(0.1)])) {
            Some(EventKind::Param { path, value }) => {
                assert_eq!(path, "fit.margin");
                assert!((value - 0.1).abs() < 1e-9);
            }
            other => panic!("expected Param, got {other:?}"),
        }
    }

    #[test]
    fn to_event_param_from_i32() {
        let m = msg("/owb/scan.lines", vec![OscArg::I32(480)]);
        assert_eq!(
            to_event(&m),
            Some(EventKind::Param {
                path: "scan.lines".into(),
                value: 480.0
            })
        );
    }

    #[test]
    fn to_event_scene_and_cue() {
        let s = msg("/owb/scene/wide", Vec::new());
        assert_eq!(
            to_event(&s),
            Some(EventKind::Scene {
                name: "wide".to_string()
            })
        );
        let c = msg("/owb/cue/4", Vec::new());
        assert_eq!(
            to_event(&c),
            Some(EventKind::Cue {
                name: "4".to_string()
            })
        );
        // Names are required.
        assert_eq!(to_event(&msg("/owb/scene/", Vec::new())), None);
        assert_eq!(to_event(&msg("/owb/cue/", Vec::new())), None);
    }

    #[test]
    fn to_event_transport() {
        let on = msg("/owb/transport", vec![OscArg::I32(1)]);
        assert_eq!(
            to_event(&on),
            Some(EventKind::Transport {
                playing: true,
                beat: None
            })
        );
        let off = msg("/owb/transport", vec![OscArg::I32(0)]);
        assert_eq!(
            to_event(&off),
            Some(EventKind::Transport {
                playing: false,
                beat: None
            })
        );
        // Only i32 0/1 is a transport command.
        assert_eq!(to_event(&msg("/owb/transport", vec![OscArg::I32(2)])), None);
        assert_eq!(
            to_event(&msg("/owb/transport", vec![OscArg::F32(1.0)])),
            None
        );
        assert_eq!(to_event(&msg("/owb/transport", Vec::new())), None);
    }

    #[test]
    fn to_event_rejects_other_addresses() {
        assert_eq!(to_event(&msg("/other/x", vec![OscArg::F32(1.0)])), None);
        assert_eq!(to_event(&msg("/owbx/param", vec![OscArg::F32(1.0)])), None);
        assert_eq!(to_event(&msg("/owb", vec![OscArg::F32(1.0)])), None);
        assert_eq!(to_event(&msg("/owb/", vec![OscArg::F32(1.0)])), None);
        // A path with no numeric argument is not a Param.
        assert_eq!(
            to_event(&msg("/owb/fit.margin", vec![OscArg::Str("x".into())])),
            None
        );
        assert_eq!(to_event(&msg("/owb/fit.margin", Vec::new())), None);
    }

    // ---- /owb/param (task s1-06) ---------------------------------------------------

    #[test]
    fn to_param_continuous_write() {
        let p = set_of(to_param(&msg(
            "/owb/param/xform/rz",
            vec![OscArg::F32(30.0)],
        )));
        // The slashes in the path are the dots in the id.
        assert_eq!(p.param.id, "xform.rz");
        assert_eq!(p.param, spec("xform.rz"));
        assert_eq!(p.value, 30.0);
        // An `i` argument names the same parameter.
        let i = set_of(to_param(&msg("/owb/param/morph/t", vec![OscArg::I32(1)])));
        assert_eq!(i.param, spec("morph.t"));
        assert_eq!(i.value, 1.0);
    }

    #[test]
    fn to_param_stepped_index() {
        let p = set_of(to_param(&msg(
            "/owb/param/motion/preset",
            vec![OscArg::I32(2)],
        )));
        assert_eq!(p.param.id, "motion.preset");
        assert!(p.param.is_stepped());
        assert_eq!(p.value, 2.0);
        // An index past the last value clamps to it (the resolver clamps, the caller
        // rounds).
        let last = set_of(to_param(&msg(
            "/owb/param/motion/preset",
            vec![OscArg::F32(99.0)],
        )));
        assert_eq!(last.value, p.param.max);
    }

    #[test]
    fn to_param_resolves_every_registry_id() {
        for param in table::registry().specs() {
            let address = format!("/owb/param/{}", param.id.replace('.', "/"));
            assert_eq!(
                to_param(&msg(&address, Vec::new())),
                Some(Ok(ParamRoute::Query(param))),
                "{address}"
            );
        }
    }

    #[test]
    fn to_param_query_form() {
        assert_eq!(
            to_param(&msg("/owb/param/xform/rz", Vec::new())),
            Some(Ok(ParamRoute::Query(spec("xform.rz"))))
        );
    }

    #[test]
    fn to_param_unknown_id_is_structured() {
        assert_eq!(
            to_param(&msg("/owb/param/xform/nope", vec![OscArg::F32(1.0)])),
            Some(Err(ParamError::UnknownId {
                id: "xform.nope".to_string()
            }))
        );
        // A group without a name is not an id either.
        assert_eq!(
            to_param(&msg("/owb/param/xform", Vec::new())),
            Some(Err(ParamError::UnknownId {
                id: "xform".to_string()
            }))
        );
        // Ids are lower-case: the lookup is exact.
        assert_eq!(
            to_param(&msg("/owb/param/Xform/rz", vec![OscArg::F32(1.0)])),
            Some(Err(ParamError::UnknownId {
                id: "Xform.rz".to_string()
            }))
        );
    }

    #[test]
    fn to_param_missing_id() {
        for address in ["/owb/param", "/owb/param/"] {
            assert_eq!(
                to_param(&msg(address, Vec::new())),
                Some(Err(ParamError::MissingId)),
                "{address}"
            );
        }
    }

    #[test]
    fn to_param_clamps_through_resolve() {
        // Above xform.rz's 3600° maximum.
        let high = set_of(to_param(&msg(
            "/owb/param/xform/rz",
            vec![OscArg::F32(99_999.0)],
        )));
        assert_eq!(high.value, spec("xform.rz").max);
        // Below morph.t's 0 minimum.
        let low = set_of(to_param(&msg("/owb/param/morph/t", vec![OscArg::I32(-7)])));
        assert_eq!(low.value, spec("morph.t").min);
        // Inside the range the value is left alone.
        let mid = set_of(to_param(&msg(
            "/owb/param/morph/t",
            vec![OscArg::F32(0.25)],
        )));
        assert_eq!(mid.value, 0.25);
    }

    #[test]
    fn to_param_wrong_arity() {
        // Two arguments: a write takes exactly one (extra arguments are not ignored).
        assert_eq!(
            to_param(&msg(
                "/owb/param/morph/t",
                vec![OscArg::F32(0.2), OscArg::F32(0.3)]
            )),
            Some(Err(ParamError::TooManyArgs { count: 2 }))
        );
        // The id is resolved before the arity is judged: an unknown id stays unknown.
        assert_eq!(
            to_param(&msg(
                "/owb/param/nope/nope",
                vec![OscArg::F32(0.2), OscArg::F32(0.3)]
            )),
            Some(Err(ParamError::UnknownId {
                id: "nope.nope".into()
            }))
        );
    }

    #[test]
    fn to_param_non_numeric_argument() {
        assert_eq!(
            to_param(&msg("/owb/param/morph/t", vec![OscArg::Str("0.2".into())])),
            Some(Err(ParamError::NotNumeric))
        );
    }

    #[test]
    fn to_param_non_finite_falls_back_to_default() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let p = set_of(to_param(&msg("/owb/param/morph/t", vec![OscArg::F32(bad)])));
            assert_eq!(p.value, spec("morph.t").default, "{bad}");
        }
    }

    #[test]
    fn to_param_double_argument() {
        let m = double_msg("/owb/param/morph/t", 0.25);
        assert_eq!(
            m.args,
            vec![OscArg::F32(0.25)],
            "a `d` argument decodes as a number"
        );
        let p = set_of(to_param(&m));
        assert_eq!(p.param, spec("morph.t"));
        assert_eq!(p.value, 0.25);
    }

    #[test]
    fn to_param_ignores_other_addresses() {
        for address in [
            "/owb/fit.margin",
            "/owb/scene/wide",
            "/owb/paramx/y",
            "/other/param/x",
            "/owb",
        ] {
            assert_eq!(
                to_param(&msg(address, vec![OscArg::F32(1.0)])),
                None,
                "{address}"
            );
        }
    }

    #[test]
    fn to_event_param_route() {
        // A well-formed write becomes the same Param event the dotted legacy path
        // produces, so every consumer of `to_event` keeps working.
        assert_eq!(
            to_event(&msg("/owb/param/xform/rz", vec![OscArg::F32(45.0)])),
            Some(EventKind::Param {
                path: "xform.rz".to_string(),
                value: 45.0
            })
        );
        // Clamped through the registry on the way in.
        assert_eq!(
            to_event(&msg("/owb/param/xform/rz", vec![OscArg::F32(4000.0)])),
            Some(EventKind::Param {
                path: "xform.rz".to_string(),
                value: 3600.0
            })
        );
        // The query form has no event (this layer cannot reply), and a malformed route
        // is dropped: its structured error is `to_param`'s to report.
        assert_eq!(to_event(&msg("/owb/param/xform/rz", Vec::new())), None);
        assert_eq!(
            to_event(&msg("/owb/param/xform/nope", vec![OscArg::F32(1.0)])),
            None
        );
        assert_eq!(to_event(&msg("/owb/param", vec![OscArg::F32(1.0)])), None);
    }

    #[test]
    fn param_route_roundtrips_wire_message() {
        // Encoder -> decoder -> route, in the style of the session-path round trips:
        // the wire float is f32, so the routed value is the f32-rounded one.
        let wire = encode(&msg("/owb/param/fit/margin", vec![OscArg::F32(0.1)]));
        let back = decode(&wire).expect("param message decodes");
        let p = set_of(to_param(&back));
        assert_eq!(p.param.id, "fit.margin");
        assert_eq!(p.value, f32_of(0.1));
        // And the same datagram feeds the event stream with the registry id as its path.
        assert_eq!(
            to_event(&back),
            Some(EventKind::Param {
                path: "fit.margin".to_string(),
                value: f32_of(0.1)
            })
        );
    }

    // ---- /owb/session (task s2-06) --------------------------------------------------

    /// The [`SessionRoute`] of a parsed route, or a panic naming what came back instead.
    fn session_route_of(route: Option<Result<SessionRoute, SessionRouteError>>) -> SessionRoute {
        match route {
            Some(Ok(route)) => route,
            other => panic!("expected a session route, got {other:?}"),
        }
    }

    #[test]
    fn to_session_each_verb() {
        for (address, want) in [
            ("/owb/session/next", SessionRoute::Next),
            ("/owb/session/prev", SessionRoute::Prev),
            ("/owb/session/hold", SessionRoute::Hold),
            ("/owb/session/resume", SessionRoute::Resume),
            (
                "/owb/session/scene/intro",
                SessionRoute::Scene("intro".into()),
            ),
            (
                "/owb/session/scene/wide",
                SessionRoute::Scene("wide".into()),
            ),
        ] {
            assert_eq!(
                session_route_of(to_session(&msg(address, Vec::new()))),
                want,
                "{address}"
            );
        }
        // The verb names are exact; arguments are the session's business, not the route's.
        assert_eq!(
            to_session(&msg("/owb/session/next", vec![OscArg::I32(1)])),
            Some(Ok(SessionRoute::Next))
        );
        // A scene name is the whole remainder of the path, slashes included.
        assert_eq!(
            to_session(&msg("/owb/session/scene/act/two", Vec::new())),
            Some(Ok(SessionRoute::Scene("act/two".into())))
        );
    }

    #[test]
    fn to_session_missing_scene_name() {
        for address in ["/owb/session/scene", "/owb/session/scene/"] {
            assert_eq!(
                to_session(&msg(address, Vec::new())),
                Some(Err(SessionRouteError::MissingSceneName)),
                "{address}"
            );
        }
    }

    #[test]
    fn to_session_ignores_other_addresses() {
        for address in [
            "/owb/session/goto",
            "/owb/session/transport",
            "/owb/session/tempo",
            "/owb/session/quantise",
            "/owb/session",
            "/owb/session/",
            "/owb/session/next/",
            "/owb/session/nextt",
            "/owb/session/scenes/wide",
            "/OWB/session/next",
            "/owb/scene/wide",
            "/other/session/next",
        ] {
            assert_eq!(to_session(&msg(address, Vec::new())), None, "{address}");
        }
    }

    #[test]
    fn to_session_route_roundtrips_wire_message() {
        for (address, want) in [
            ("/owb/session/next", SessionRoute::Next),
            ("/owb/session/prev", SessionRoute::Prev),
            ("/owb/session/hold", SessionRoute::Hold),
            ("/owb/session/resume", SessionRoute::Resume),
            (
                "/owb/session/scene/intro",
                SessionRoute::Scene("intro".into()),
            ),
        ] {
            let wire = encode(&msg(address, Vec::new()));
            let back = decode(&wire).expect("a session message decodes");
            assert_eq!(session_route_of(to_session(&back)), want, "{address}");
            // The session verbs are not legacy EventKind values: to_event leaves them alone.
            assert_eq!(to_event(&back), None, "{address}");
        }
    }

    #[test]
    fn session_route_error_display() {
        assert_eq!(
            SessionRouteError::MissingSceneName.to_string(),
            "/owb/session/scene needs a <name> scene path"
        );
        assert_eq!(
            SessionRouteError::UnknownScene {
                name: "ghost".into()
            }
            .to_string(),
            "unknown scene \"ghost\""
        );
    }

    #[test]
    fn decode_rejects_bundles() {
        let mut bundle = b"#bundle\0".to_vec();
        bundle.extend_from_slice(&0u64.to_be_bytes());
        assert_eq!(decode(&bundle), None);
    }

    #[test]
    fn decode_rejects_malformed() {
        let good = encode(&msg("/owb/fit.margin", vec![OscArg::F32(0.1)]));
        // Truncation at assorted lengths below the full message.
        for cut in [0usize, 4, 8, 15, 17, 19, good.len() - 4, good.len() - 1] {
            assert_eq!(
                decode(&good[..cut.min(good.len())]),
                None,
                "prefix {cut} must not decode"
            );
        }
        // Address with no NUL terminator.
        assert_eq!(decode(b"/owb/no-nul"), None);
        // Empty datagram.
        assert_eq!(decode(b""), None);
        // Junk before an otherwise valid tag string.
        assert_eq!(decode(b"hello\0\0\0,i\0\0\0\0\0\0"), None);
        // Type tags without their payload.
        assert_eq!(decode(b"/owb/x\0\0,i\0\0"), None);
        // Unsupported type tag (64-bit int).
        let mut big = b"/owb/x\0\0,h\0\0".to_vec();
        big.extend_from_slice(&1i64.to_be_bytes());
        assert_eq!(decode(&big), None);
        // Missing comma / wrong separator.
        assert_eq!(decode(b"/owb/x\0\0i\0\0\0\0\0\0\0\0"), None);
        // Invalid UTF-8 in the address.
        assert_eq!(decode(&[b'/', 0xff, 0xfe, 0, b',', 0, 0, 0]), None);
        // Trailing garbage after a complete message.
        let mut trailing = good.clone();
        trailing.push(0);
        assert_eq!(decode(&trailing), None);
    }

    #[test]
    fn decode_never_panics_on_arbitrary_bytes() {
        // Deterministic sweep over short byte strings (no RNG dependency).
        for len in 0..64usize {
            let mut buf = Vec::with_capacity(len);
            let mut state = 0x9e37_79b9u32 ^ len as u32;
            for _ in 0..len {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                buf.push((state >> 16) as u8);
            }
            let _ = decode(&buf);
            let _ = decode(&buf[..len / 2]);
        }
        // Every possible type-tag byte after a valid-looking prefix.
        for tag in 0u8..=255 {
            let mut buf = b"/owb/x\0\0,".to_vec();
            buf.push(tag);
            buf.push(0);
            buf.extend_from_slice(&[0; 8]);
            let _ = decode(&buf);
        }
    }
}
