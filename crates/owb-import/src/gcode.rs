//! G-code trajectory importer.
//!
//! A modal state machine over lines: the trajectory a CNC machine would draw,
//! with the feed turned into a time weight (architecture §9.1/§9.2). Order is
//! preserved — the file already encodes the travel — so the scanner runs
//! `OrderMode::Preserve` on the result.
//!
//! ## Words
//!
//! A line is scanned for words `LETTER number` (whitespace between words is
//! optional, so `G1X10Y5` is three words). Letters are case-insensitive.
//! Comments are removed first: `(` … `)` (the extent may span lines) and `;`
//! to end of line. A `*` checksum suffix aborts the line — everything after it
//! is redundant. `N` line numbers, `S`/`T` words and any letter this importer
//! does not use are ignored.
//!
//! Numbers are plain decimal (`10`, `-2.5`, `.5`, `5.`); exponent notation is
//! not part of G-code and is not supported. A letter with no parseable number
//! is skipped, never an error: **malformed input is never a panic and only a
//! file that holds no recognisable word at all is `Err`**.
//!
//! "Recognisable" means the word is part of G-code, whether or not it is
//! modelled: `G54`, `G43`, `G40`, `G80`, `M8` and a bare `M` all count, so a
//! program made only of ignored words is `Ok` with an empty `Geo` (nothing to
//! draw), never an error.
//!
//! ## Modal state
//!
//! | Words | Meaning |
//! |---|---|
//! | `G0` `G1` `G2` `G3` | rapid, linear, clockwise arc, counter-clockwise arc — modal, default `G0` |
//! | `G17` `G18` `G19` | XY / XZ / YZ plane for arcs — modal, default `G17` |
//! | `G20` `G21` | inch (×25.4) / millimetre units — modal, default `G21` |
//! | `G90` `G91` | absolute / incremental distance mode — modal, default `G90` |
//! | `G54`–`G59`, `G53`, `G43`, `G90.1`, … | ignored (no work offsets) |
//! | `M6` | tool change: `group += 1` (saturating) |
//! | `F` | feed, converted to **mm/min** with the units in force |
//! | `X` `Y` `Z` | position, converted to **mm**; an absent axis holds |
//! | `I` `J` `K` | arc centre offsets from the start, in the current units |
//! | `R` | arc radius (alternative to `I/J/K`) |
//!
//! Settings are applied before the motion of the same line (so `G20 G0 X1`
//! reads `X1` in inches), and an `M6` starts a new group before that line's
//! move. Units and distance mode are evaluated *per move*: a `G20` halfway
//! through a file rescales only the moves after it. `F` is stored in mm/min at
//! the moment it is read, so a later `G20`/`G21` does not reinterpret it.
//!
//! A line moves the machine only when it carries at least one axis word, so
//! `G1 F600` on its own is a feed change and produces no stroke.
//!
//! ## Motion and strokes
//!
//! * `G0` → `Kind::Rapid`; `G1`/`G2`/`G3` → `Kind::Cut`.
//! * `G1` appends a straight segment; `G2`/`G3` tessellate an arc into a
//! polyline at a chord tolerance of `opts.tolerance` **in mm** (geometry is
//! still in file units at import time — `geom::fit` normalises later).
//! `G2` is clockwise seen from the positive normal of the active plane.
//! * Arcs accept `I/J/K` (centre = start + offset) or `R`. For `R`, a positive
//! value selects the minor arc (≤ 180°) and a negative one the major arc.
//! An end point equal to the start with `I/J/K` is a full circle. A radius
//! that cannot span the chord is clamped to a semicircle instead of failing,
//! and a degenerate centre (zero radius) degrades to a straight line — the
//! trajectory always ends on the programmed point.
//! * The arc lies in the plane selected by `G17`/`G18`/`G19`; the out-of-plane
//! axis interpolates linearly from start to end, which makes helical moves
//! (`G2 … Z-2`) come out right. Offsets are always `I` = X, `J` = Y, `K` = Z;
//! the plane picks which two of them are the in-plane centre offsets.
//!
//! Consecutive moves with the same (rapid/cut kind, feed, group) are merged
//! into **one** stroke, so a chain of `G1`s at one feed is a single polyline.
//! A dropped rapid (`opts.keep_rapids == false`) breaks the chain: without that
//! flush the two cut strokes either side of a travel would be joined by a
//! phantom straight cut.
//!
//! ## Weights and identity
//!
//! * Cut stroke: `weight = 1000 / feed` (feed in mm/min, so 1000 → 1.0; half
//! the feed costs twice the scan budget).
//! * Rapid stroke: `weight = 0.01` — the beam-physics "fast = dim" retrace.
//! * No `F` before the first cut, and a non-finite or `<= 0` `F` value, leave
//! the feed at the previous value (initially 1000 mm/min).
//! * `group` = tool number: 0 until the first `M6`.
//! * Coordinates are mm, `z` is kept, strokes are never `closed` (a full circle
//! comes out as an open polyline whose ends coincide), ids are sequential
//! from `GeoBuilder`, `version` is 1.
//!
//! ## Degenerate input
//!
//! An empty, whitespace-only or comment-only file imports as an empty `Geo`.
//! A file with text but no recognisable G-code word is `Err` (nothing parsed);
//! a file of recognised-but-ignored words (`G54`, `M8`) is `Ok` with an empty
//! `Geo` — there is a valid program, it simply has no motion in it.
//! A first `G0 X0 Y0` against the implicit `(0, 0, 0)` start position is a
//! zero-length rapid stroke: stroke count and order are part of the contract,
//! and `keep_rapids = false` is the switch that removes it.

use crate::{ImportError, ImportOptions, ImportResult};
use owb_core::geo::{Geo, GeoBuilder, P3};

/// Feed when no `F` word has been seen yet — mm/min, so the weight is `1.0`.
const DEFAULT_FEED: f64 = 1000.0;

/// `weight = FEED_SCALE / feed` (1000 mm/min → 1.0).
const FEED_SCALE: f64 = 1000.0;

/// Weight of a rapid (G0) stroke: a dim, fast retrace.
const RAPID_WEIGHT: f32 = 0.01;

/// G20: one inch in millimetres.
const INCH_MM: f64 = 25.4;

/// Fallback tessellation tolerance when `opts.tolerance` is unusable (mm).
const DEFAULT_TOLERANCE: f64 = 0.002;

/// Floor on the tessellation tolerance, so an arc cannot ask for unbounded
/// detail from a non-physical setting.
const MIN_TOLERANCE: f64 = 1e-6;

/// Hard cap on segments per arc. At this point the requested chord tolerance is
/// unreachable (a radius of hundreds of metres at a micrometre of tolerance);
/// the arc is drawn with the cap instead of allocating an unbounded polyline.
const MAX_ARC_SEGMENTS: usize = 4096;

/// Two coordinates closer than this are the same point (mm).
const EPS: f64 = 1e-9;

/// The plane arcs live in. The axis triple is a *cyclic* permutation of
/// `(X, Y, Z)`, so `(u, v)` is right-handed about `+w` and "clockwise seen from
/// `+w`" is simply a decreasing angle in `(u, v)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plane {
    Xy,
    Xz,
    Yz,
}

impl Plane {
    /// `([u, v], w)` — indices into an `xyz` point.
    fn axes(self) -> ([usize; 2], usize) {
        match self {
            // G17: u = X, v = Y, w = Z.
            Plane::Xy => ([0, 1], 2),
            // G18: u = Z, v = X, w = Y (G18 arcs are X/Z; Z first keeps it
            // right-handed about +Y).
            Plane::Xz => ([2, 0], 1),
            // G19: u = Y, v = Z, w = X.
            Plane::Yz => ([1, 2], 0),
        }
    }

    /// `([u, v], w)` — indices into the `I, J, K` centre offsets.
    fn offset_axes(self) -> ([usize; 2], usize) {
        match self {
            Plane::Xy => ([0, 1], 2), // I, J (K unused)
            Plane::Xz => ([2, 0], 1), // K, I (J unused)
            Plane::Yz => ([1, 2], 0), // J, K (I unused)
        }
    }
}

/// What a motion does to a stroke's weight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Rapid,
    Cut,
}

/// Modal motion mode (G0/G1/G2/G3). The default at program start is `G0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Motion {
    Rapid,
    Linear,
    Cw,
    Ccw,
}

impl Motion {
    fn from_code(code: i64) -> Option<Self> {
        match code {
            0 => Some(Motion::Rapid),
            1 => Some(Motion::Linear),
            2 => Some(Motion::Cw),
            3 => Some(Motion::Ccw),
            _ => None,
        }
    }

    fn kind(self) -> Kind {
        match self {
            Motion::Rapid => Kind::Rapid,
            _ => Kind::Cut,
        }
    }
}

/// One line, decoded into values. Every field is "last word on the line wins".
#[derive(Debug, Default)]
struct Words {
    motion: Option<Motion>,
    plane: Option<Plane>,
    /// Millimetres per unit: `1.0` for G21, `INCH_MM` for G20.
    scale: Option<f64>,
    absolute: Option<bool>,
    /// Raw feed value, in the units in force when it is applied.
    feed: Option<f64>,
    /// Number of `M6` words on the line.
    tool_changes: u8,
    /// Raw X, Y, Z values, in the units in force.
    axis: [Option<f64>; 3],
    /// Raw I, J, K values.
    offset: [Option<f64>; 3],
    /// Raw R value.
    radius: Option<f64>,
    /// At least one word this importer recognises was found (modelled or not).
    any: bool,
}

/// Modal machine state between lines.
struct Machine {
    plane: Plane,
    scale: f64,
    absolute: bool,
    motion: Motion,
    /// Feed in mm/min.
    feed: f64,
    /// Current position in mm.
    pos: P3,
    group: u16,
    tolerance: f64,
    keep_rapids: bool,
}

impl Machine {
    fn new(tolerance: f64, keep_rapids: bool) -> Self {
        Self {
            plane: Plane::Xy,
            scale: 1.0,
            absolute: true,
            motion: Motion::Rapid,
            feed: DEFAULT_FEED,
            pos: [0.0; 3],
            group: 0,
            tolerance,
            keep_rapids,
        }
    }

    /// Apply the modal settings of one line, in execution order.
    fn apply(&mut self, w: &Words) {
        if let Some(p) = w.plane {
            self.plane = p;
        }
        if let Some(s) = w.scale {
            self.scale = s;
        }
        if let Some(a) = w.absolute {
            self.absolute = a;
        }
        if let Some(m) = w.motion {
            self.motion = m;
        }
        if let Some(f) = w.feed {
            // A zero / negative / non-finite feed would make the stroke weight
            // infinite or negative: ignore it and keep the previous feed.
            if f.is_finite() && f > 0.0 {
                self.feed = f * self.scale;
            }
        }
        for _ in 0..w.tool_changes {
            self.group = self.group.saturating_add(1);
        }
    }

    /// The programmed end position in mm, or `None` when the line moves nothing.
    fn target(&self, w: &Words) -> Option<P3> {
        if !w.axis.iter().any(Option::is_some) {
            // No axis word: a bare `G1`/`F`/`M6` line does not move the machine.
            return None;
        }
        let mut end = self.pos;
        for (k, raw) in w.axis.iter().enumerate() {
            if let Some(raw) = raw {
                let v = raw * self.scale;
                end[k] = if self.absolute { v } else { self.pos[k] + v };
            }
        }
        if end.iter().any(|v| !v.is_finite()) {
            return None;
        }
        Some(end)
    }

    /// Execute one motion to `end`, merging it into `pen` when it fits.
    fn take_move(&mut self, pen: &mut Option<Pen>, out: &mut GeoBuilder, end: P3, w: &Words) {
        if self.motion == Motion::Rapid && !self.keep_rapids {
            // The rapid is dropped, but it still breaks the chain: without the
            // flush the cut strokes either side would be joined by a phantom
            // straight cut across the travel.
            if let Some(p) = pen.take() {
                p.flush(out);
            }
            self.pos = end;
            return;
        }
        let pts = match self.motion {
            Motion::Rapid | Motion::Linear => vec![self.pos, end],
            Motion::Cw | Motion::Ccw => arc_points(
                self.plane,
                self.pos,
                end,
                w.offset,
                w.radius,
                self.motion == Motion::Cw,
                self.tolerance,
            ),
        };
        pen_append(pen, out, self.motion.kind(), self.feed, self.group, &pts);
        self.pos = end;
    }
}

/// A stroke being accumulated. Merged moves append points to `pts`.
struct Pen {
    kind: Kind,
    feed: f64,
    group: u16,
    pts: Vec<P3>,
}

impl Pen {
    fn flush(self, out: &mut GeoBuilder) {
        if self.pts.len() < 2 {
            // A stroke needs a segment; cannot happen in practice, but never
            // hand downstream a single-point path.
            return;
        }
        let weight = match self.kind {
            Kind::Rapid => RAPID_WEIGHT,
            Kind::Cut => {
                let w = FEED_SCALE / self.feed;
                if w.is_finite() && w > 0.0 {
                    w as f32
                } else {
                    1.0
                }
            }
        };
        out.stroke(self.pts, weight, self.group);
    }
}

/// Append a move's points to the open pen, or open a new one.
fn pen_append(
    pen: &mut Option<Pen>,
    out: &mut GeoBuilder,
    kind: Kind,
    feed: f64,
    group: u16,
    pts: &[P3],
) {
    let continues = match pen {
        Some(p) => p.kind == kind && p.group == group && p.feed == feed,
        None => false,
    };
    if continues {
        if let Some(p) = pen.as_mut() {
            // `pts[0]` is the pen's last point: only the new tail is appended.
            if let Some(tail) = pts.get(1..) {
                p.pts.extend_from_slice(tail);
            }
        }
        return;
    }
    if let Some(p) = pen.take() {
        p.flush(out);
    }
    *pen = Some(Pen {
        kind,
        feed,
        group,
        pts: pts.to_vec(),
    });
}

pub fn import(bytes: &[u8], opts: &ImportOptions) -> ImportResult {
    let tolerance = tolerance_mm(opts.tolerance);
    let raw = String::from_utf8_lossy(bytes);
    // A UTF-8 BOM would otherwise glue itself to the first word.
    let text = raw.trim_start_matches('\u{feff}');
    let cleaned = strip_comments(text);

    let mut out = GeoBuilder::new();
    let mut m = Machine::new(tolerance, opts.keep_rapids);
    let mut pen: Option<Pen> = None;
    let mut saw_word = false;
    let mut saw_content = false;

    for (idx, line) in cleaned.lines().enumerate() {
        if !saw_content && line.chars().any(|c| c.is_ascii_alphanumeric()) {
            saw_content = true;
        }
        let w = scan_line(line, idx + 1)?;
        if !w.any {
            continue;
        }
        saw_word = true;
        m.apply(&w);
        if let Some(end) = m.target(&w) {
            m.take_move(&mut pen, &mut out, end, &w);
        }
    }
    if let Some(p) = pen.take() {
        p.flush(&mut out);
    }

    if !saw_word {
        if saw_content {
            // Text, but no word this importer understands: nothing parsed.
            return Err(ImportError(
                "gcode: no G-code words found in the input".to_string(),
            ));
        }
        return Ok(Geo::new());
    }
    Ok(out.build())
}

/// `opts.tolerance` in mm, clamped so an arc cannot ask for unbounded detail.
fn tolerance_mm(tolerance: f64) -> f64 {
    if !tolerance.is_finite() || tolerance <= 0.0 {
        DEFAULT_TOLERANCE
    } else {
        tolerance.max(MIN_TOLERANCE)
    }
}

/// Remove `;` and `( … )` comments. The parenthesis state spans lines; the
/// newlines themselves are preserved so `str::lines` still sees every line.
fn strip_comments(text: &str) -> String {
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Normal,
        Paren,
        Semi,
    }
    let mut out = String::with_capacity(text.len());
    let mut state = State::Normal;
    for c in text.chars() {
        match state {
            State::Paren => match c {
                ')' => state = State::Normal,
                '\n' => out.push('\n'),
                _ => {}
            },
            State::Semi => {
                if c == '\n' {
                    out.push('\n');
                    state = State::Normal;
                }
            }
            State::Normal => match c {
                '(' => state = State::Paren,
                ';' => state = State::Semi,
                _ => out.push(c),
            },
        }
    }
    out
}

/// Decode one line's words. Anything unrecognised is skipped, never fatal — except a
/// number that is not finite (issue #81): a NaN/inf coordinate used to be dropped (the
/// word simply carried no value) and an overflowing exponent (`X1e400`) was split into
/// `X1` + `E400`, so a corrupt program converted "successfully" and drew a mangled
/// stroke. `waypoints` and `parametric` already refuse a non-finite number; this is the
/// same rule for G-code.
fn scan_line(line: &str, lineno: usize) -> Result<Words, ImportError> {
    let mut w = Words::default();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'*' {
            // Checksum suffix: the rest of the line repeats what was sent.
            break;
        }
        if !c.is_ascii_alphabetic() {
            i += 1;
            continue;
        }
        match take_number(&bytes[i + 1..]) {
            Ok(Some((value, used))) => {
                apply_word(c.to_ascii_uppercase(), value, &mut w);
                i += 1 + used;
            }
            // A letter without a number carries no value.
            Ok(None) => i += 1,
            Err(bad) => {
                let word = format!("{}{}", char::from(c.to_ascii_uppercase()), bad.text);
                return Err(ImportError(format!(
                    "gcode line {lineno}: non-finite number in {word:?}: coordinates, feed \
                     and every other word must be finite"
                )));
            }
        }
    }
    Ok(w)
}

/// A letter word's number that cannot be used, with the text as it was written.
struct RejectedNumber {
    /// `nan`, `1e400`: the number part, without its letter.
    text: String,
}

/// Parse a G-code number at the start of `bytes`; returns the value and the number
/// of bytes consumed.
///
/// `Ok(None)` is "this letter carries no number" (`M6`, `G0`): skipped, as before.
/// `Err` is a number that cannot be used: a non-finite literal (`Xnan`, `Y-inf`) or an
/// exponent that overflows a `f64` (`X1e400`).
///
/// A trailing exponent is otherwise left alone on purpose: G-code has no exponent
/// notation, and compact slicer output such as `X10.5E5.2` means *X 10.5, E 5.2* — two
/// words. Consuming the exponent would read that as one coordinate of 1.05e6.
fn take_number(bytes: &[u8]) -> Result<Option<(f64, usize)>, RejectedNumber> {
    let mut i = 0;
    if matches!(bytes.first(), Some(b'+') | Some(b'-')) {
        i += 1;
    }
    let mut digits = 0;
    while matches!(bytes.get(i), Some(b'0'..=b'9')) {
        i += 1;
        digits += 1;
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        while matches!(bytes.get(i), Some(b'0'..=b'9')) {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        // `Xnan` / `Xinf`: a non-finite literal where a number belongs. Detected rather
        // than skipped, so the program is refused instead of silently losing the axis.
        if let Some(len) = non_finite_len(&bytes[i.min(bytes.len())..]) {
            return Err(RejectedNumber {
                text: String::from_utf8_lossy(&bytes[i..i + len]).into_owned(),
            });
        }
        return Ok(None);
    }
    // An exponent that overflows is a mangled coordinate waiting to happen: `X1e400`
    // would otherwise become `X1` plus an `E400` word.
    if let Some(end) = exponent_end(bytes, i) {
        let whole = String::from_utf8_lossy(&bytes[..end]).into_owned();
        if !whole.parse::<f64>().is_ok_and(f64::is_finite) {
            return Err(RejectedNumber { text: whole });
        }
    }
    let text = std::str::from_utf8(&bytes[..i])
        .ok()
        .ok_or(RejectedNumber {
            text: String::from_utf8_lossy(&bytes[..i]).into_owned(),
        })?;
    let value: f64 = text.parse().map_err(|_| RejectedNumber {
        text: text.to_string(),
    })?;
    if !value.is_finite() {
        return Err(RejectedNumber {
            text: text.to_string(),
        });
    }
    Ok(Some((value, i)))
}

/// Length of a `nan` / `inf` / `infinity` literal at the start of `bytes`, any case.
fn non_finite_len(bytes: &[u8]) -> Option<usize> {
    let lower: Vec<u8> = bytes.iter().take(8).map(u8::to_ascii_lowercase).collect();
    for word in ["infinity", "inf", "nan"] {
        if lower.starts_with(word.as_bytes()) {
            return Some(word.len());
        }
    }
    None
}

/// End of an exponent tail (`e400`, `E-3`) starting at `i`, if `bytes[i]` is the `e`.
fn exponent_end(bytes: &[u8], i: usize) -> Option<usize> {
    if !matches!(bytes.get(i), Some(b'e') | Some(b'E')) {
        return None;
    }
    let mut j = i + 1;
    if matches!(bytes.get(j), Some(b'+') | Some(b'-')) {
        j += 1;
    }
    let start = j;
    while matches!(bytes.get(j), Some(b'0'..=b'9')) {
        j += 1;
    }
    if j == start {
        None
    } else {
        Some(j)
    }
}

/// Fold one `letter value` word into the line.
fn apply_word(letter: u8, value: f64, w: &mut Words) {
    match letter {
        b'G' => {
            // A `G` word is a G-code word whether or not this importer models
            // it: `G54`, `G43`, `G40`, `G80` are recognised and ignored, not
            // text. Only the modal settings below carry a value.
            w.any = true;
            let Some(code) = integral(value) else {
                // G90.1 / G91.1: arc-centre mode, not modelled.
                return;
            };
            match code {
                0..=3 => {
                    if let Some(m) = Motion::from_code(code) {
                        w.motion = Some(m);
                    }
                }
                17 => w.plane = Some(Plane::Xy),
                18 => w.plane = Some(Plane::Xz),
                19 => w.plane = Some(Plane::Yz),
                20 => w.scale = Some(INCH_MM),
                21 => w.scale = Some(1.0),
                90 => w.absolute = Some(true),
                91 => w.absolute = Some(false),
                // G43/G49/G53/G54-G59/G80/…: no offsets, nothing to model.
                _ => {}
            }
        }
        b'M' => {
            // Any `M` word marks a G-code file; only `M6` changes the state.
            w.any = true;
            if integral(value) == Some(6) {
                w.tool_changes = w.tool_changes.saturating_add(1);
            }
        }
        b'X' => {
            w.axis[0] = Some(value);
            w.any = true;
        }
        b'Y' => {
            w.axis[1] = Some(value);
            w.any = true;
        }
        b'Z' => {
            w.axis[2] = Some(value);
            w.any = true;
        }
        b'I' => {
            w.offset[0] = Some(value);
            w.any = true;
        }
        b'J' => {
            w.offset[1] = Some(value);
            w.any = true;
        }
        b'K' => {
            w.offset[2] = Some(value);
            w.any = true;
        }
        b'R' => {
            w.radius = Some(value);
            w.any = true;
        }
        b'F' => {
            w.feed = Some(value);
            w.any = true;
        }
        // Line numbers and spindle/tool words are recognised but unused; they
        // still count as "this is a G-code file".
        b'N' | b'S' | b'T' => w.any = true,
        _ => {}
    }
}

/// Integral value of a word, if it is one (`G1` yes, `G90.1` no).
fn integral(v: f64) -> Option<i64> {
    if !v.is_finite() {
        return None;
    }
    let n = v.round();
    if (v - n).abs() < 1e-9 {
        Some(n as i64)
    } else {
        None
    }
}

/// Tessellate an arc from `start` to `end` into a polyline that begins at
/// `start` and ends exactly on `end`. Falls back to the straight chord when the
/// arc is degenerate (no centre, zero radius, zero sweep).
fn arc_points(
    plane: Plane,
    start: P3,
    end: P3,
    offset: [Option<f64>; 3],
    radius: Option<f64>,
    cw: bool,
    tolerance: f64,
) -> Vec<P3> {
    let ([ua, va], wa) = plane.axes();
    let ([iu, iv], _normal) = plane.offset_axes();

    let s0 = start[ua];
    let t0 = start[va];
    let s1 = end[ua];
    let t1 = end[va];

    let have_offsets = offset[iu].is_some() || offset[iv].is_some();
    let centre = if have_offsets {
        Some((
            s0 + offset[iu].unwrap_or(0.0),
            t0 + offset[iv].unwrap_or(0.0),
        ))
    } else {
        radius.and_then(|r| centre_from_radius(s0, t0, s1, t1, r, cw))
    };
    let (cu, cv) = match centre {
        Some((u, v)) if u.is_finite() && v.is_finite() => (u, v),
        _ => return vec![start, end],
    };

    let r = ((s0 - cu) * (s0 - cu) + (t0 - cv) * (t0 - cv)).sqrt();
    if !r.is_finite() || r <= EPS {
        return vec![start, end];
    }

    let a0 = (t0 - cv).atan2(s0 - cu);
    let dir = if cw { -1.0 } else { 1.0 };
    let coincident = (s1 - s0).abs() <= EPS && (t1 - t0).abs() <= EPS;
    // `sweep_of` wraps into [0, 2pi): a programmed end equal to the start with
    // I/J/K means a full circle, not a zero-length one.
    let sweep = if coincident {
        std::f64::consts::TAU
    } else {
        sweep_of(s0, t0, s1, t1, cu, cv, cw)
    };
    if !sweep.is_finite() || sweep <= 0.0 {
        return vec![start, end];
    }

    let n = segments(r, sweep, tolerance);
    let w0 = start[wa];
    let w1 = end[wa];
    let mut pts = Vec::with_capacity(n + 1);
    pts.push(start);
    for k in 1..n {
        let t = k as f64 / n as f64;
        let ang = a0 + dir * sweep * t;
        let mut p = [0.0f64; 3];
        p[ua] = cu + r * ang.cos();
        p[va] = cv + r * ang.sin();
        // Out-of-plane axis: linear, so a helical arc lands where it was told.
        p[wa] = w0 + (w1 - w0) * t;
        pts.push(p);
    }
    // Honour the programmed end point rather than the idealised arc end.
    pts.push(end);
    pts
}

/// Arc centre from an `R` word: `R > 0` is the minor arc, `R < 0` the major
/// one, and a radius too short for the chord is clamped to a semicircle.
fn centre_from_radius(
    s0: f64,
    t0: f64,
    s1: f64,
    t1: f64,
    r_word: f64,
    cw: bool,
) -> Option<(f64, f64)> {
    let ds = s1 - s0;
    let dt = t1 - t0;
    let d = (ds * ds + dt * dt).sqrt();
    let r = r_word.abs();
    if !d.is_finite() || !r.is_finite() || d <= EPS || r <= EPS {
        return None;
    }
    // Distance from the chord midpoint to the centre (0 when clamped).
    let h = (r * r - 0.25 * d * d).max(0.0).sqrt();
    let mx = 0.5 * (s0 + s1);
    let my = 0.5 * (t0 + t1);
    let (px, py) = (-dt / d, ds / d);
    let first = (mx + h * px, my + h * py);
    let second = (mx - h * px, my - h * py);
    if h <= EPS {
        // Exactly a semicircle: both candidates are the midpoint.
        return Some(first);
    }
    let sweep_first = sweep_of(s0, t0, s1, t1, first.0, first.1, cw);
    let sweep_second = sweep_of(s0, t0, s1, t1, second.0, second.1, cw);
    Some(if r_word > 0.0 {
        if sweep_first <= sweep_second {
            first
        } else {
            second
        }
    } else if sweep_first >= sweep_second {
        first
    } else {
        second
    })
}

/// Sweep from start to end about `(cu, cv)` in the given direction, wrapped
/// into `[0, 2pi)`. Returns 0 when the endpoints share an angle.
fn sweep_of(s0: f64, t0: f64, s1: f64, t1: f64, cu: f64, cv: f64, cw: bool) -> f64 {
    let a0 = (t0 - cv).atan2(s0 - cu);
    let a1 = (t1 - cv).atan2(s1 - cu);
    let dir = if cw { -1.0 } else { 1.0 };
    let tau = std::f64::consts::TAU;
    let raw = (a1 - a0) * dir;
    if !raw.is_finite() {
        return 0.0;
    }
    let mut sweep = raw % tau;
    if sweep < 0.0 {
        sweep += tau;
    }
    // A rounding-level negative sweep is a zero sweep, not a full circle.
    if sweep >= tau - 1e-12 {
        0.0
    } else {
        sweep
    }
}

/// Segments needed so the chord sagitta of an arc stays within `tolerance`:
/// `sagitta = r * (1 - cos(theta / 2))`.
fn segments(radius: f64, sweep: f64, tolerance: f64) -> usize {
    let r = radius.abs();
    let tol = tolerance.max(MIN_TOLERANCE);
    if !r.is_finite() || r <= 0.0 || !sweep.is_finite() || sweep <= 0.0 {
        return 1;
    }
    let theta = if tol < r * 1e-4 {
        // acos(1 - x) loses all its digits for tiny x; the sagitta expansion
        // theta ~ 2 * sqrt(2 tol / r) is accurate to ~1e-8 relative here.
        2.0 * (2.0 * tol / r).sqrt()
    } else {
        2.0 * (1.0 - tol / r).clamp(-1.0, 1.0).acos()
    };
    if !theta.is_finite() || theta <= 0.0 {
        return 1;
    }
    let n = (sweep / theta).ceil();
    if !n.is_finite() {
        return MAX_ARC_SEGMENTS;
    }
    (n as usize).clamp(1, MAX_ARC_SEGMENTS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::StrokeId;

    const PI: f64 = std::f64::consts::PI;

    fn opts() -> ImportOptions {
        ImportOptions::default()
    }

    fn opts_tol(tolerance: f64) -> ImportOptions {
        ImportOptions {
            tolerance,
            ..ImportOptions::default()
        }
    }

    fn opts_no_rapids() -> ImportOptions {
        ImportOptions {
            keep_rapids: false,
            ..ImportOptions::default()
        }
    }

    fn import_str(text: &str) -> ImportResult {
        import(text.as_bytes(), &opts())
    }

    /// Assert a length within a relative tolerance.
    fn assert_len_rel(actual: f64, expect: f64, rel: f64, what: &str) {
        assert!(
            (actual - expect).abs() <= rel * expect.abs(),
            "{what}: length {actual} vs expected {expect} (over {rel} relative)"
        );
    }

    #[test]
    fn gcode_acceptance_modal_program_gives_rapid_and_cut() {
        // Acceptance fixture (tasks/import-gcode.md).
        let geo = import_str("G21 G90\nG0 X0 Y0\nG1 F600 X10\nG1 Y10\n").expect("valid program");
        assert_eq!(geo.strokes.len(), 2, "rapid + cut");

        let rapid = &geo.strokes[0];
        assert_eq!(rapid.weight, 0.01, "rapids get the dim weight");
        assert_eq!(rapid.id, StrokeId(0));
        assert_eq!(rapid.group, 0);

        let cut = &geo.strokes[1];
        assert_eq!(cut.pts.len(), 3, "two segments: (0,0) -> (10,0) -> (10,10)");
        assert_eq!(
            cut.pts,
            vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 10.0, 0.0]]
        );
        assert!((cut.weight - 1000.0 / 600.0).abs() < 1e-5, "{}", cut.weight);
        assert!((cut.weight - 1.6667).abs() < 1e-3);
        assert_eq!(cut.id, StrokeId(1));
        assert_eq!(cut.group, 0);
        assert!(!cut.closed);
        assert_eq!(geo.version, 1);
    }

    #[test]
    fn gcode_arc_semicircle_length_and_direction() {
        let program = "G21 G90\nG0 X0 Y0\nG2 X20 Y0 I10 J0 F300\n";
        let geo = import_str(program).expect("arc");
        let arc = &geo.strokes[1];
        let expect = PI * 10.0;
        assert_len_rel(arc.length(), expect, 0.02, "G2 semicircle");
        assert!((arc.weight - 1000.0 / 300.0).abs() < 1e-5);

        // G2 is clockwise seen from +Z: from (0,0) round the centre (10,0) to
        // (20,0) the arc goes over +y.
        let (lo, hi) = arc.bbox().expect("bbox");
        assert!(hi[1] > 9.9, "G2 apex should be +10, got {hi:?}");
        assert!(lo[1] > -1e-9, "G2 arc must stay above y=0, got {lo:?}");
        assert!(
            lo[0] > -1e-9 && hi[0] < 20.0 + 1e-9,
            "bbox x {lo:?}..{hi:?}"
        );

        // G3 is the mirror image: the same chord swept the other way.
        let geo = import_str("G21 G90\nG0 X0 Y0\nG3 X20 Y0 I10 J0 F300\n").expect("ccw arc");
        let ccw = &geo.strokes[1];
        assert_len_rel(ccw.length(), expect, 0.02, "G3 semicircle");
        let (clo, chi) = ccw.bbox().expect("bbox");
        assert!(clo[1] < -9.9, "G3 apex should be -10, got {clo:?}");
        assert!(chi[1] < 1e-9, "G3 arc must stay below y=0, got {chi:?}");
    }

    #[test]
    fn gcode_arc_starts_where_the_tool_is_and_ends_on_the_programmed_point() {
        let geo = import_str("G21 G90\nG0 X0 Y0\nG1 F300 X-5 Y0\nG2 X20 Y0 I15 J0\n").expect("arc");
        let cut = &geo.strokes[1];
        assert_eq!(cut.pts.first().copied(), Some([0.0, 0.0, 0.0]));
        // The arc leaves from the previous cut position, not from the origin.
        let arc_start = cut.pts.iter().find(|p| p[0] < -4.9).expect("start point");
        assert_eq!(*arc_start, [-5.0, 0.0, 0.0]);
        assert_eq!(cut.pts.last().copied(), Some([20.0, 0.0, 0.0]));
    }

    #[test]
    fn gcode_full_circle_from_ij_closes_on_itself() {
        let geo = import_str("G21 G90\nG0 X10 Y0\nG2 X10 Y0 I-10 J0 F300\n").expect("circle");
        let circle = &geo.strokes[1];
        let expect = 2.0 * PI * 10.0;
        assert_len_rel(circle.length(), expect, 0.01, "full circle");
        assert_eq!(
            circle.pts.first(),
            circle.pts.last(),
            "a full circle returns to its start"
        );
        assert!(circle.pts.len() > 20, "{} points", circle.pts.len());
    }

    #[test]
    fn gcode_r_radius_arcs_match_ij_and_honour_sign() {
        // Semicircle: chord 20 with R 10 (either sign is a semicircle).
        for r_word in ["R10", "R-10"] {
            let program = format!("G21 G90\nG0 X0 Y0\nG2 X20 Y0 {r_word} F300\n");
            let geo = import_str(&program).expect("r arc");
            assert_len_rel(geo.strokes[1].length(), PI * 10.0, 0.02, r_word);
        }

        // Chord 10 with R 10: +R is the 60 degree minor arc, -R the 300 degree
        // major one. Both bulge over the chord; the minor arc's centre is
        // below it (sagitta 10 - sqrt(75) = 1.3397), the major arc's above.
        let sagitta = 10.0 - (100.0f64 - 25.0).sqrt();
        let minor = import_str("G21 G90\nG0 X0 Y0\nG2 X10 Y0 R10 F300\n").expect("minor arc");
        assert_len_rel(
            minor.strokes[1].length(),
            10.0 * PI / 3.0,
            0.02,
            "minor arc",
        );
        let (mlo, mhi) = minor.strokes[1].bbox().expect("bbox");
        assert!(
            (mhi[1] - sagitta).abs() < 0.02,
            "minor arc apex {sagitta}: {mhi:?}"
        );
        assert!(mlo[1] > -1e-9, "minor arc stays on its side: {mlo:?}");
        assert!((mhi[0] - 10.0).abs() < 1e-9 && mlo[0].abs() < 1e-9);

        let major = import_str("G21 G90\nG0 X0 Y0\nG2 X10 Y0 R-10 F300\n").expect("major arc");
        assert_len_rel(
            major.strokes[1].length(),
            10.0 * 5.0 * PI / 3.0,
            0.02,
            "major arc",
        );
        let (xlo, xhi) = major.strokes[1].bbox().expect("bbox");
        let apex = 10.0 + 75.0f64.sqrt(); // centre (5, sqrt 75), r = 10
        assert!(
            (xhi[1] - apex).abs() < 0.02,
            "major arc apex {apex}: {xhi:?}"
        );
        assert!(xlo[0] < -4.9, "major arc extends past the chord: {xlo:?}");
        assert!(
            (xhi[0] - 15.0).abs() < 0.02,
            "major arc reaches x=15: {xhi:?}"
        );
    }

    #[test]
    fn gcode_plane_g18_arc_stays_in_xz() {
        // G18: the arc lives in X/Z, Y is untouched.
        let program = "G21 G90 G18\nG0 X0 Y0 Z0\nG2 X20 Z0 I10 K0 F300\n";
        let geo = import_str(program).expect("xz arc");
        let arc = &geo.strokes[1];
        assert_len_rel(arc.length(), PI * 10.0, 0.02, "G18 semicircle");
        assert!(
            arc.pts.iter().all(|p| p[1].abs() < 1e-12),
            "G18 must not move Y"
        );
        let (lo, hi) = arc.bbox().expect("bbox");
        assert!(
            (hi[2] - lo[2] - 10.0).abs() < 0.2,
            "the arc spans 10 in Z: {lo:?}..{hi:?}"
        );
        assert_eq!(arc.pts.last().copied(), Some([20.0, 0.0, 0.0]));
    }

    #[test]
    fn gcode_inch_mode_scales_moves_and_feed_by_25_4() {
        let geo = import_str("G20 G90\nG1 F10 X1 Y1\n").expect("inch program");
        let cut = &geo.strokes[0];
        assert_eq!(cut.pts[1], [25.4, 25.4, 0.0]);
        // 10 in/min = 254 mm/min -> weight 1000 / 254.
        assert!((cut.weight - 1000.0 / 254.0).abs() < 1e-4, "{}", cut.weight);

        // G21 stays millimetres; a mid-file G20 rescales only later moves, and
        // X1 is 1 inch -> 25.4 mm absolute (not 10 + 25.4).
        let geo = import_str("G21 G90\nG1 F600 X10\nG20\nG1 X1\n").expect("mixed units");
        assert_eq!(geo.strokes.len(), 1, "same kind + feed -> one stroke");
        assert_eq!(
            geo.strokes[0].pts,
            vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [25.4, 0.0, 0.0]]
        );
    }

    #[test]
    fn gcode_m6_increments_group_and_splits_strokes() {
        let geo = import_str("G21 G90\nG1 F600 X10\nM6\nG1 X20\nM6\nG1 X30\n").expect("tools");
        let groups: Vec<u16> = geo.strokes.iter().map(|s| s.group).collect();
        assert_eq!(groups, vec![0, 1, 2], "M6 bumps the tool group");
        assert_eq!(geo.strokes.len(), 3, "a group change starts a new stroke");
        assert_eq!(geo.strokes[1].pts[0], [10.0, 0.0, 0.0]);
        assert_eq!(geo.strokes[2].pts[0], [20.0, 0.0, 0.0]);
    }

    #[test]
    fn gcode_tool_group_saturates_instead_of_wrapping() {
        let mut program = String::from("G21 G90\n");
        for _ in 0..70_000 {
            program.push_str("M6\n");
        }
        program.push_str("G1 F600 X1\n");
        let geo = import_str(&program).expect("many tool changes");
        assert_eq!(geo.strokes[0].group, u16::MAX);
    }

    #[test]
    fn gcode_keep_rapids_false_drops_the_g0_stroke() {
        let program = "G21 G90\nG0 X0 Y0\nG1 F600 X10\nG1 Y10\n";
        let geo = import(program.as_bytes(), &opts_no_rapids()).expect("no rapids");
        assert_eq!(geo.strokes.len(), 1, "the G0 stroke is dropped");
        assert_eq!(geo.strokes[0].pts.len(), 3);
        assert!((geo.strokes[0].weight - 1000.0 / 600.0).abs() < 1e-5);
        assert_eq!(geo.strokes[0].id, StrokeId(0), "ids stay sequential");
    }

    #[test]
    fn gcode_dropped_rapid_still_breaks_the_cut_chain() {
        // Without the flush on a dropped rapid the two cuts would be joined by
        // a phantom straight cut across the travel.
        let program = "G21 G90\nG1 F600 X10\nG0 X50\nG1 X60\n";
        let geo = import(program.as_bytes(), &opts_no_rapids()).expect("travel");
        assert_eq!(geo.strokes.len(), 2, "travel splits the cuts");
        assert_eq!(geo.strokes[0].pts.last().copied(), Some([10.0, 0.0, 0.0]));
        assert_eq!(geo.strokes[1].pts, vec![[50.0, 0.0, 0.0], [60.0, 0.0, 0.0]]);
    }

    #[test]
    fn gcode_g91_incremental_steps_and_z_is_kept() {
        let geo = import_str("G21 G91\nG1 F600 X10 Z-2\nG1 Y10\nG1 X-5 Z0\n").expect("incremental");
        let cut = &geo.strokes[0];
        assert_eq!(
            cut.pts,
            vec![
                [0.0, 0.0, 0.0],
                [10.0, 0.0, -2.0],
                [10.0, 10.0, -2.0],
                [5.0, 10.0, -2.0],
            ]
        );

        // and back to absolute.
        let geo = import_str("G21 G90\nG1 F600 X10\nG91\nG1 X5\nG90\nG1 Y10\n").expect("mixed");
        assert_eq!(
            geo.strokes[0].pts,
            vec![
                [0.0, 0.0, 0.0],
                [10.0, 0.0, 0.0],
                [15.0, 0.0, 0.0],
                [15.0, 10.0, 0.0],
            ]
        );
    }

    #[test]
    fn gcode_modal_motion_applies_to_bare_coordinates() {
        // G1 stays in force for the following coordinate-only lines.
        let geo = import_str("G21 G90 G1 F600\nX10\nY10\n").expect("modal motion");
        assert_eq!(geo.strokes.len(), 1);
        assert_eq!(
            geo.strokes[0].pts,
            vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 10.0, 0.0]]
        );
        // The default motion mode before any G word is a rapid.
        let geo = import_str("G21 G90\nX10\n").expect("default modal motion");
        assert_eq!(geo.strokes[0].weight, 0.01);
    }

    #[test]
    fn gcode_feed_change_splits_the_stroke() {
        let geo = import_str("G21 G90\nG1 F600 X10\nG1 F300 Y10\n").expect("feeds");
        assert_eq!(geo.strokes.len(), 2, "a new feed starts a new stroke");
        assert!((geo.strokes[0].weight - 1000.0 / 600.0).abs() < 1e-5);
        assert!((geo.strokes[1].weight - 1000.0 / 300.0).abs() < 1e-5);
        assert_eq!(
            geo.strokes[1].pts[0],
            [10.0, 0.0, 0.0],
            "the second stroke starts where the first ended"
        );
    }

    #[test]
    fn gcode_default_feed_is_1000_and_bad_feeds_are_ignored() {
        // No F word at all: 1000 mm/min -> weight 1.0.
        let geo = import_str("G21 G90\nG1 X10\n").expect("default feed");
        assert_eq!(geo.strokes[0].weight, 1.0);

        // F0 / F-5 would make the weight infinite or negative: ignored, the
        // previous feed stays in force.
        let geo = import_str("G21 G90\nG1 F600 X10\nF0\nG1 Y10\nF-5\nG1 X20\n").expect("bad feeds");
        assert_eq!(geo.strokes.len(), 1, "one uninterrupted cut");
        assert_eq!(geo.strokes[0].pts.len(), 4);
        assert!((geo.strokes[0].weight - 1000.0 / 600.0).abs() < 1e-5);
    }

    #[test]
    fn gcode_feed_only_line_is_not_a_motion() {
        let geo = import_str("G21 G90\nG1 F600\nG0 X5 Y5\n").expect("feed only");
        assert_eq!(geo.strokes.len(), 1, "only the rapid moved");
        assert_eq!(geo.strokes[0].weight, 0.01);
        assert_eq!(geo.strokes[0].pts, vec![[0.0, 0.0, 0.0], [5.0, 5.0, 0.0]]);
    }

    #[test]
    fn gcode_comments_line_numbers_and_checksums_are_ignored() {
        let program = concat!(
            "(header comment\n",
            " spanning two lines)\n",
            "N10 G21 G90 ; millimetres, absolute\n",
            "N20 G0 X0 Y0 (rapid to origin)\n",
            "N30 G1 F600 X10 *42\n",
            "n40 g1 y10\n",
            "%\n",
        );
        let geo = import_str(program).expect("comments");
        assert_eq!(geo.strokes.len(), 2);
        assert_eq!(
            geo.strokes[1].pts,
            vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 10.0, 0.0]]
        );
        assert!((geo.strokes[1].weight - 1000.0 / 600.0).abs() < 1e-5);
    }

    #[test]
    fn gcode_unknown_codes_are_ignored() {
        let program = concat!(
            "G21 G90 G40 G54 G64\n",
            "G0 X0 Y0\n",
            "G43 H1 M3 S12000 T2\n",
            "G55 G1 F600 X10\n",
            "G90.1\n",
            "G1 Y10\n",
            "M8\n",
            "Q999 G80\n",
        );
        let geo = import_str(program).expect("ignored codes");
        assert_eq!(geo.strokes.len(), 2, "unknown codes change nothing");
        assert_eq!(
            geo.strokes[1].pts,
            vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 10.0, 0.0]]
        );
    }

    #[test]
    fn gcode_tolerance_controls_arc_detail() {
        let program = "G21 G90\nG0 X0 Y0\nG3 X20 Y0 I10 J0 F300\n";
        let coarse = import(program.as_bytes(), &opts_tol(1.0)).expect("coarse");
        let fine = import(program.as_bytes(), &opts_tol(0.005)).expect("fine");
        let n_coarse = coarse.strokes[1].pts.len();
        let n_fine = fine.strokes[1].pts.len();
        assert!(
            n_fine > n_coarse * 4,
            "tolerance 0.005 ({n_fine} pts) must be finer than 1.0 ({n_coarse} pts)"
        );
        // Both stay on the circle: the chord midpoint is within tolerance.
        for w in fine.strokes[1].pts.windows(2) {
            let dx = 0.5 * (w[0][0] + w[1][0]) - 10.0;
            let dy = 0.5 * (w[0][1] + w[1][1]);
            let d = (dx * dx + dy * dy).sqrt();
            assert!(d > 10.0 - 0.01, "chord sags to {d}");
        }
        // A tolerance that is not usable falls back to the default.
        let fallback = import(program.as_bytes(), &opts_tol(f64::NAN)).expect("nan tolerance");
        assert!(fallback.strokes[1].pts.len() > 8);
    }

    #[test]
    fn gcode_impossible_radius_clamps_to_a_semicircle() {
        let geo = import_str("G21 G90\nG0 X0 Y0\nG2 X20 Y0 R1 F300\n").expect("clamped");
        let arc = &geo.strokes[1];
        assert!(arc.pts.len() >= 3);
        assert_eq!(
            arc.pts.last().copied(),
            Some([20.0, 0.0, 0.0]),
            "ends on the programmed point"
        );
        assert_len_rel(arc.length(), PI * 10.0, 0.02, "clamped semicircle");
    }

    #[test]
    fn gcode_degenerate_arcs_become_lines_without_panicking() {
        for program in [
            "G21 G90\nG0 X0 Y0\nG2 X10 Y0 I0 J0\n",    // zero radius
            "G21 G90\nG0 X0 Y0\nG2 X0 Y0 R5\n",        // R with no chord
            "G21 G90\nG0 X0 Y0\nG2 X10 Y0 I5 J0 K3\n", // offset on the normal
            "G21 G90\nG0 X0 Y0\nG2 X10 Y0 I5 J0 F0\n", // bad feed beside an arc
        ] {
            let geo = import_str(program).expect("degenerate arc is not an error");
            let last = geo.strokes.last().expect("a stroke");
            assert!(last.pts.len() >= 2);
            assert!(
                last.pts.iter().all(|p| p.iter().all(|v| v.is_finite())),
                "no NaN/inf for {program:?}"
            );
        }
    }

    #[test]
    fn gcode_empty_and_comment_only_input_is_empty_geo() {
        for program in [
            "",
            "\n\n",
            "   \n\t\n",
            "; nothing here\n",
            "(only a comment)\n",
            "%\n%\n",
        ] {
            let geo = import_str(program).expect("not an error");
            assert!(geo.is_empty(), "no stroke for {program:?}");
        }
        // Codes but no motion: also an empty Geo, not an error.
        let geo = import_str("G21 G90 G17\nM6\nF600\n").expect("settings only");
        assert!(geo.is_empty());
    }

    #[test]
    fn gcode_text_that_is_not_gcode_is_err() {
        let err = import_str("hello world\nthis is not a gcode file\n").expect_err("garbage");
        assert!(err.to_string().contains("gcode"), "{err}");
        // A letter with no number is not a word either.
        assert!(import_str("xyzzy\n").is_err());
    }

    #[test]
    fn issue_6_ignored_but_recognised_words_are_ok_empty() {
        // Regression for #6: `G54`, `G43`, `G90.1`, `G40`, `M8` fall through the
        // modal match without setting `Words::any`, so a program made only of
        // them was reported as "no G-code words found". Recognised-but-ignored
        // words are a valid program with no motion: Ok(empty Geo), not Err.
        for program in ["G54\n", "G43\n", "G90.1\n", "G40\n", "M8\n"] {
            let geo = import(program.as_bytes(), &opts())
                .unwrap_or_else(|e| panic!("{program:?} must not be an error: {e}"));
            assert!(geo.is_empty(), "{program:?} has no motion to draw");
        }
        // A file of nothing but ignored words is still empty when mixed.
        let geo = import(b"G54\nG43 H1\nG90.1\nG40\nM8\n", &opts()).expect("ignored words");
        assert!(geo.is_empty());
        // ... and a real parse error is still an error: no word at all.
        assert!(import(b"this is not gcode\n", &opts()).is_err());
    }

    #[test]
    fn gcode_arbitrary_bytes_do_not_panic() {
        let junk: Vec<u8> = (0u8..=255).cycle().take(4096).collect();
        let _ = import(&junk, &opts());
        let _ = import(&[0xff, 0xfe, b'\x00', b'\n', b'G', b'1', b' '], &opts());
        let _ = import(b"\xef\xbb\xbfG21 G90\nG1 F600 X10\n", &opts());
        // An unbalanced parenthesis swallows the rest: no panic, nothing parses.
        let _ = import(b"G1 X10 (unterminated", &opts());
    }

    #[test]
    fn gcode_ids_groups_and_geometry_are_canonical() {
        let geo =
            import_str("G21 G90\nG0 X0 Y0\nG1 F600 X10\nG1 Y10\nG0 X0 Y0\n").expect("program");
        assert_eq!(geo.strokes.len(), 3, "rapid, cut, rapid");
        for (i, s) in geo.strokes.iter().enumerate() {
            assert_eq!(s.id, StrokeId(i as u32), "ids are sequential");
            assert!(!s.closed);
            assert_eq!(s.group, 0);
            assert!(s.weight > 0.0 && s.weight.is_finite());
            assert!(s.pts.iter().all(|p| p.iter().all(|v| v.is_finite())));
        }
        assert_eq!(geo.strokes[2].weight, 0.01, "the closing rapid is dim");
        assert_eq!(geo.version, 1);
    }

    // ---- issue #81: a non-finite number is an error, as it is in the other importers ----

    #[test]
    fn issue_81_non_finite_coordinates_are_rejected() {
        // `printf 'G21\nG0 X0 Y0\nG1 Xnan Ynan\n'` and `G1 X1e400 Y1e400` both imported and
        // drew a mangled stroke, while `waypoints` (CSV) and `parametric` refuse a
        // non-finite number (issue #81). One rule for every importer.
        for (what, text) in [
            ("nan", "G21\nG0 X0 Y0\nG1 Xnan Ynan\n"),
            ("NaN", "G21\nG0 X0 Y0\nG1 XNaN YNaN\n"),
            ("inf", "G21\nG0 X0 Y0\nG1 Xinf Y-inf\n"),
            ("infinity", "G21\nG0 X0 Y0\nG1 Xinfinity Y0\n"),
            ("overflowing exponent", "G21\nG0 X0 Y0\nG1 X1e400 Y1e400\n"),
        ] {
            let err = import_str(text).expect_err(what);
            let msg = err.to_string();
            assert!(
                msg.contains("non-finite"),
                "{what}: the message names the problem: {msg}"
            );
            assert!(
                msg.contains("line 3"),
                "{what}: the message names the line: {msg}"
            );
        }

        // A word that carries no number at all is still skipped (`M6`, `G0`), and compact
        // slicer output whose `E` follows a coordinate is still two words (X, then E).
        let geo = import_str("G21\nG0 X10.5E5.2\nG1 X20 Y0\n").expect("compact words");
        assert_eq!(geo.strokes.len(), 2, "rapid + cut");
        assert_eq!(
            geo.strokes[1].pts[0],
            [10.5, 0.0, 0.0],
            "`X10.5E5.2` is X 10.5 and E 5.2, not one 1.05e6 coordinate"
        );
    }
}
