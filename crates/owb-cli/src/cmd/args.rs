//! Shared command-line scaffolding: [`Fail`], [`Look`] and the `--flag` parsers
//! (issue #53).
//!
//! Every command module used to carry its own copy of these — the same
//! `Fail { code, msg }`, the same `--look` enum, the same `option_value` /
//! `parse_rate` / `parse_frames` bodies with the flag name spliced in. One copy
//! lives here so a number is parsed one way in the crate and a new command
//! cannot drift from the old ones. [`super::pipeline`] re-exports the items the
//! render commands share, so `owb osc render` / `owb project render` keep their
//! `pipeline::…` paths.
//!
//! # Wordings
//!
//! Two families of message have always been worded per command, and both are
//! user-visible, so the difference is a parameter rather than a second copy:
//!
//! - `--res`: `owb render` / `owb convert` and the render pipeline say "must be
//! between 1 and 4096"; `owb view` says "must be in 16..=4096" (it keeps a
//! larger minimum raster). [`parse_res`] and [`parse_res_in`] hold both.
//! - `--frames` above its ceiling: `owb bench` says "must be at most 10000",
//! `owb project play` says "must be between 1 and 200000". The two ceilings are
//! different numbers for different reasons, so [`parse_frames_at_most`] and
//! [`parse_frames_between`] hold both.
//!
//! Every string here is byte-identical to the copy it replaced.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use owb_control::clock::{MAX_BPM, MIN_BPM};
use owb_graph::modules::PARAM_REGISTRY_IDS;
use owb_project::{MotionField, Oscillation, Project, TargetError};

/// Largest accepted `--res` (the `owb convert` rule: `4096²` is 16.8 Mpx).
pub(crate) const MAX_RES: u32 = 4096;

/// Upper bound on samples per frame.
///
/// `n = round(fs / fps)` grows without limit as `--fps` shrinks, and the
/// scanner allocates `2n` samples per frame, so a silly `--fps` would otherwise
/// abort the process on the allocation instead of reporting bad arguments.
/// `2^22` samples is 43.7 s of a 96 kHz stream — orders of magnitude past any
/// scope frame.
pub(crate) const MAX_FRAME_SAMPLES: u32 = 1 << 22;

/// A failed invocation: the exit code and the message for stderr.
#[derive(Debug)]
pub(crate) struct Fail {
    /// `2` for a bad command line, `1` for everything else.
    pub(crate) code: u8,
    pub(crate) msg: String,
}

impl Fail {
    /// Bad command line.
    pub(crate) fn usage(msg: impl Into<String>) -> Self {
        Self {
            code: 2,
            msg: msg.into(),
        }
    }

    /// I/O, malformed input, validation, engine or device failure.
    pub(crate) fn failed(msg: impl Into<String>) -> Self {
        Self {
            code: 1,
            msg: msg.into(),
        }
    }

    /// A host's progress hook asked the render to stop (the desktop app's Cancel):
    /// exit 1 with this message, and the caller removes the partial outputs.
    pub(crate) fn cancelled() -> Self {
        Self {
            code: 1,
            msg: "cancelled".to_string(),
        }
    }
}

/// The message, for callers that print a `Fail` with `{}` (`owb play` did).
impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

/// Which raster the simulator produces (`--look`).
///
/// `Scope` is the photoreal CRT tube (`CrtLook`, RGB output); `Oracle` is the
/// grayscale self-test raster that was the CLI's only output before `sim-rgb`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Look {
    /// Photoreal CRT look: RGB PNG / RGB24 video frames (the default).
    Scope,
    /// The grayscale oracle raster: `render` + `save_png` + gray8 video.
    Oracle,
}

impl Look {
    /// `--look <value>`; anything but the two names is a usage error.
    pub(crate) fn parse(raw: &str) -> Result<Self, Fail> {
        match raw {
            "scope" => Ok(Self::Scope),
            "oracle" => Ok(Self::Oracle),
            other => Err(Fail::usage(format!(
                "--look needs scope or oracle, got {other:?}"
            ))),
        }
    }

    /// `true` when this look renders RGB (`3` bytes per pixel) instead of gray.
    pub(crate) fn is_rgb(self) -> bool {
        matches!(self, Self::Scope)
    }

    /// Bytes one `res x res` frame of this look occupies.
    pub(crate) fn frame_bytes(self, res: u32) -> usize {
        let px = (res * res) as usize;
        if self.is_rgb() {
            3 * px
        } else {
            px
        }
    }

    /// `"RGB"` / `"gray"`, for error messages.
    pub(crate) fn name(self) -> &'static str {
        if self.is_rgb() {
            "RGB"
        } else {
            "gray"
        }
    }
}

/// Take the value of an option: inline (`--flag=value`) or the next argument.
pub(crate) fn option_value(
    args: &[String],
    next: &mut usize,
    inline: Option<String>,
    flag: &str,
) -> Result<String, Fail> {
    if let Some(v) = inline {
        return Ok(v);
    }
    match args.get(*next) {
        Some(v) => {
            *next += 1;
            Ok(v.clone())
        }
        None => Err(Fail::usage(format!("{flag} needs a value"))),
    }
}

/// Parse the whole number an option carries (`--frames`, `--res`, `--port`,
/// `--loops`): any integer type the option stores, `2^32`-overflow included.
pub(crate) fn parse_whole<T: FromStr>(raw: &str, flag: &str) -> Result<T, Fail> {
    raw.trim()
        .parse()
        .map_err(|_| Fail::usage(format!("{flag} needs a whole number, got {raw:?}")))
}

/// Parse `--fs` / `--fps`: a finite, positive number.
pub(crate) fn parse_rate(raw: &str, flag: &str) -> Result<f64, Fail> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| Fail::usage(format!("{flag} needs a number, got {raw:?}")))?;
    if !(v.is_finite() && v > 0.0) {
        return Err(Fail::usage(format!(
            "{flag} must be finite and positive, got {v}"
        )));
    }
    Ok(v)
}

/// Parse `--fs`: the stream rate a WAV header has to hold — a whole number of Hz,
/// at least 1 (issue #82).
///
/// [`parse_rate`] accepts any finite positive number, but `crate::wav::write_wav`
/// stores `fs.round()` in the header: `--fs 0.5` wrote a 1 Hz file while the summary
/// printed "0.5 Hz", and `--fs 96000.5` wrote 96001 Hz while the summary printed
/// 96000.5. Both are the same bug — a rate the file cannot carry — so the flag is
/// checked once, here, and the printed rate is then always the header's rate.
pub(crate) fn parse_stream_rate(raw: &str, flag: &str) -> Result<f64, Fail> {
    check_stream_rate(parse_rate(raw, flag)?, raw, flag)
}

/// The WAV-header rule of [`parse_stream_rate`], applied to a rate that is already
/// parsed: finite, positive, at least 1 Hz, a whole number, and inside `u32`.
///
/// Split out so `owb osc render` / `owb project render` keep going through the
/// `pipeline::parse_rate` they have always shared and add the header rule on top.
pub(crate) fn check_stream_rate(v: f64, raw: &str, flag: &str) -> Result<f64, Fail> {
    if v < 1.0 || v.fract() != 0.0 {
        return Err(Fail::usage(format!(
            "{flag} must be a whole number of Hz, at least 1 (a WAV header stores an \
             integer sample rate), got {raw}"
        )));
    }
    if v > f64::from(u32::MAX) {
        return Err(Fail::usage(format!(
            "{flag} does not fit a WAV header (at most {} Hz), got {raw}",
            u32::MAX
        )));
    }
    Ok(v)
}

/// Parse a number that only has to be finite (`owb play`'s `--trim-db`,
/// `--dc`, and the `--fps` its own positivity check follows).
pub(crate) fn parse_finite(raw: &str, flag: &str) -> Result<f64, Fail> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| Fail::usage(format!("{flag} needs a number, got {raw:?}")))?;
    if !v.is_finite() {
        return Err(Fail::usage(format!("{flag} must be finite, got {raw:?}")));
    }
    Ok(v)
}

/// Parse `--frames`: a whole number, at least 1.
pub(crate) fn parse_frames(raw: &str) -> Result<usize, Fail> {
    let v: usize = parse_whole(raw, "--frames")?;
    if v == 0 {
        return Err(Fail::usage("--frames must be at least 1"));
    }
    Ok(v)
}

/// Parse `--frames`: at least 1 and at most `max` (`owb bench`'s wording).
pub(crate) fn parse_frames_at_most(raw: &str, max: usize) -> Result<usize, Fail> {
    let v = parse_frames(raw)?;
    if v > max {
        return Err(Fail::usage(format!(
            "--frames must be at most {max}, got {v}"
        )));
    }
    Ok(v)
}

/// Parse `--frames`: `1 ..= max` (`owb project play`'s wording).
pub(crate) fn parse_frames_between(raw: &str, max: u64) -> Result<u64, Fail> {
    let v: u64 = parse_whole(raw, "--frames")?;
    if v == 0 || v > max {
        return Err(Fail::usage(format!(
            "--frames must be between 1 and {max}, got {v}"
        )));
    }
    Ok(v)
}

/// Parse `--res`: a whole number of pixels, `1 ..= MAX_RES`.
pub(crate) fn parse_res(raw: &str) -> Result<u32, Fail> {
    let v: u32 = parse_whole(raw, "--res")?;
    if v == 0 || v > MAX_RES {
        return Err(Fail::usage(format!(
            "--res must be between 1 and {MAX_RES}, got {v}"
        )));
    }
    Ok(v)
}

/// Parse `--res` into `min ..= max` (`owb view`, whose raster floor is larger
/// than 1: it has to split a JPEG at a sane size).
pub(crate) fn parse_res_in(raw: &str, min: u32, max: u32) -> Result<u32, Fail> {
    let v: u32 = parse_whole(raw, "--res")?;
    if !(min..=max).contains(&v) {
        return Err(Fail::usage(format!(
            "--res must be in {min}..={max}, got {v}"
        )));
    }
    Ok(v)
}

/// Parse `--fit`: a margin in `0..1` (a fraction of the half-frame).
///
/// `fit` itself clamps a negative margin to zero and floors a nonsensical one,
/// but a caller asking for `--fit 1.5` or `--fit nan` is asking for a collapse
/// to a point: that is a command-line mistake, not a picture.
pub(crate) fn parse_margin(raw: &str) -> Result<f64, Fail> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| Fail::usage(format!("--fit needs a number, got {raw:?}")))?;
    if !(v.is_finite() && (0.0..1.0).contains(&v)) {
        return Err(Fail::usage(format!(
            "--fit must be a margin in 0..1 (a fraction of the half-frame), got {v}"
        )));
    }
    Ok(v)
}

/// Parse `--beat`: a finite, non-negative beat.
pub(crate) fn parse_beat(raw: &str) -> Result<f64, Fail> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| Fail::usage(format!("--beat needs a number, got {raw:?}")))?;
    if !(v.is_finite() && v >= 0.0) {
        return Err(Fail::usage(format!(
            "--beat must be finite and >= 0, got {raw:?}"
        )));
    }
    Ok(v)
}

/// Parse `--beats`: a finite, positive cue length (`Project::validate`'s rule).
///
/// Only `owb osc render` has the flag (the one-cue wrap's length); it lives here
/// with the rest of the `--beat` / `--bpm` parsing so a number is parsed one way
/// in the crate.
pub(crate) fn parse_beats(raw: &str) -> Result<f64, Fail> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| Fail::usage(format!("--beats needs a number, got {raw:?}")))?;
    if !(v.is_finite() && v > 0.0) {
        return Err(Fail::usage(format!(
            "--beats must be finite and > 0, got {raw:?}"
        )));
    }
    Ok(v)
}

/// Parse `--bpm`: a tempo the project itself would accept (`20..=300`).
pub(crate) fn parse_bpm(raw: &str) -> Result<f64, Fail> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| Fail::usage(format!("--bpm needs a number, got {raw:?}")))?;
    if !(v.is_finite() && (MIN_BPM..=MAX_BPM).contains(&v)) {
        return Err(Fail::usage(format!(
            "--bpm must be a tempo in {MIN_BPM}..={MAX_BPM}, got {raw:?}"
        )));
    }
    Ok(v)
}

/// Parse `--seconds` (`owb project play`): a finite, positive duration.
pub(crate) fn parse_seconds(raw: &str) -> Result<f64, Fail> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| Fail::usage(format!("--seconds needs a number, got {raw:?}")))?;
    if !(v.is_finite() && v > 0.0) {
        return Err(Fail::usage(format!(
            "--seconds must be finite and positive, got {raw:?}"
        )));
    }
    Ok(v)
}

/// Parse `--port`: any u16; `0` asks the OS for an ephemeral port.
pub(crate) fn parse_port(raw: &str) -> Result<u16, Fail> {
    raw.trim()
        .parse()
        .map_err(|_| Fail::usage(format!("--port needs a TCP port number, got {raw:?}")))
}

/// Parse `--bind`: an IP address (`localhost` is accepted as 127.0.0.1).
pub(crate) fn parse_bind(raw: &str) -> Result<IpAddr, Fail> {
    let v = raw.trim();
    if v.eq_ignore_ascii_case("localhost") {
        return Ok(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    v.parse().map_err(|_| {
        Fail::usage(format!(
            "--bind needs an IP address (e.g. 127.0.0.1 or 0.0.0.0), got {raw:?}"
        ))
    })
}

/// Refuse an output path that names the input file (issue #60).
///
/// Every command here reads its input first and writes the output afterwards, so
/// `owb convert v.csv --out v.csv` replaced the user's source with a PNG and exited
/// 0. The write is late, so the check is cheap and exact: compare the two paths,
/// canonicalised when both exist (which also catches symlinks and hard links to the
/// same inode) and resolved against the parent directory when the output does not
/// exist yet, so `--out ./x.png` and `--out x.png` count as the same file.
///
/// `outputs` pairs each option's spelling with its path, `None` when the option was
/// not given; the first collision is a usage error (exit 2), never a write.
pub(crate) fn refuse_overwriting(
    input: &Path,
    outputs: &[(&str, Option<&Path>)],
) -> Result<(), Fail> {
    for (flag, out) in outputs {
        let Some(out) = out else { continue };
        if same_file(input, out) {
            return Err(Fail::usage(format!(
                "{flag} would overwrite the input file {}",
                input.display()
            )));
        }
    }
    Ok(())
}

/// Whether two paths name the same file: both resolved when they exist, otherwise
/// resolved against the (canonical) parent directory.
fn same_file(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    resolve(a) == resolve(b)
}

/// `p` as an absolute path with its parent's symlinks and `.`/`..` resolved; the file
/// itself need not exist.
fn resolve(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(p),
            Err(_) => return p.to_path_buf(),
        }
    };
    match (abs.parent(), abs.file_name()) {
        (Some(dir), Some(name)) => match std::fs::canonicalize(dir) {
            Ok(dir) => dir.join(name),
            Err(_) => abs,
        },
        _ => abs,
    }
}

/// Samples per frame: `n = round(fs / fps)` (the `FrameSpec::n` rule),
/// range-checked so a bad clock cannot reach an allocation.
///
/// `what` is the noun the two messages have always used: `"stream"` for the
/// commands that scan their own frames, `"file"` for the ones that cut a WAV.
pub(crate) fn frame_len(fs: f64, fps: f64, what: &str) -> Result<u32, Fail> {
    let n = (fs / fps).round();
    if !n.is_finite() || n < 1.0 {
        return Err(Fail::usage(format!(
            "--fps {fps} is too high for a {fs} Hz {what}: a frame would hold {n} samples"
        )));
    }
    if n > f64::from(MAX_FRAME_SAMPLES) {
        return Err(Fail::usage(format!(
            "--fps {fps} is too low for a {fs} Hz {what}: a frame would hold {n} samples \
             (limit {MAX_FRAME_SAMPLES})"
        )));
    }
    Ok(n as u32)
}

// ---------------------------------------------------------------- --param overrides

/// One `--param <registry-id>=<value>` override, with its effective (clamped) value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParamOverride {
    /// Registry id (`morph.t`, `xform.rx`, `motion.amp`, …).
    pub(crate) id: String,
    /// Parsed value; replaced by the clamped value once applied.
    pub(crate) value: f64,
}

/// Registry ids that exist in `owb_params` but have no graph/motion home in this CLI.
///
/// Kept in one place so [`parse_param`] can tell an unknown id (a typo) from a known
/// non-render id (`look.exposure`, `inst.gain`, a `show.*` verb, `warp.kind`): both are
/// exit 2, but the message says which. Graph ids come from
/// [`PARAM_REGISTRY_IDS`] and motion ids from [`MotionField`].
const NON_RENDER_IDS: &[&str] = &[
    "inst.deflection",
    "inst.gain",
    "inst.glide",
    "inst.keytrack",
    "inst.pitch_mode",
    "look.bloom",
    "look.exposure",
    "look.halo",
    "look.kind",
    "look.persistence",
    "profile.kind",
    "render.preview_fps",
    "render.raster",
    "show.go",
    "show.hold",
    "show.next",
    "show.prev",
    "show.resume",
    "show.scene",
    "warp.kind",
];

/// Whether `id` is in the `owb_params` registry table.
fn is_known_registry_id(id: &str) -> bool {
    MotionField::from_registry_id(id).is_some()
        || PARAM_REGISTRY_IDS.iter().any(|(_, _, rid)| *rid == id)
        || NON_RENDER_IDS.contains(&id)
}

/// Parse `--param <registry-id>=<value>`: a known registry id and a finite number.
///
/// Malformed pairs (no `=`), unknown ids and non-numeric / non-finite values are bad
/// command lines (exit 2) and every message names the offending id. Clamping happens
/// when the override is applied through [`owb_project::targets::write`] (graph ids),
/// [`clamp_motion`] (`motion.*`) or `owb_project::osc::clamp_morph_t` (`morph.t` on an
/// oscillation-local morph), not here.
pub(crate) fn parse_param(spec: &str) -> Result<ParamOverride, Fail> {
    let Some((raw_id, raw_value)) = spec.split_once('=') else {
        return Err(Fail::usage(format!(
            "--param needs <registry-id>=<value>, got {spec:?}"
        )));
    };
    let id = raw_id.trim();
    if id.is_empty() {
        return Err(Fail::usage(format!(
            "--param needs a parameter id before '=', got {spec:?}"
        )));
    }
    if !is_known_registry_id(id) {
        return Err(Fail::usage(format!("--param {id:?}: unknown parameter id")));
    }
    let value: f64 = raw_value
        .trim()
        .parse()
        .map_err(|_| Fail::usage(format!("--param {id:?} needs a number, got {raw_value:?}")))?;
    if !value.is_finite() {
        return Err(Fail::usage(format!(
            "--param {id:?} must be finite, got {raw_value:?}"
        )));
    }
    Ok(ParamOverride {
        id: id.to_string(),
        value,
    })
}

/// Clamp a `motion.*` value to its registry range (the ranges of `owb-params` table).
fn clamp_motion(field: MotionField, value: f64) -> f64 {
    let (lo, hi) = match field {
        MotionField::Amp => (0.0, 1.0),
        MotionField::PeriodBeats => (0.05, 64.0),
        MotionField::Phase => (0.0, 1.0),
        MotionField::Loop => (1.0, 1000.0),
        MotionField::Preset => (0.0, 13.0),
    };
    if !value.is_finite() {
        return lo;
    }
    value.clamp(lo, hi)
}

/// Write one motion field into an oscillation's [`OscMotion`](owb_project::OscMotion).
fn apply_motion_to(osc: &mut Oscillation, field: MotionField, value: f64) -> Result<(), Fail> {
    match field {
        MotionField::Amp => osc.motion.amp = value,
        MotionField::PeriodBeats => osc.motion.period_beats = value,
        MotionField::Phase => osc.motion.phase = value,
        // `OscMotion` in this slice carries mode / period_beats / amp / phase only: no
        // loop and no preset name. A preset selector would index the registry's discrete
        // `MOTION_PRESETS` list, but only an oscillation that consumes presets can take
        // it; until then both ids are unsupported here.
        MotionField::Loop => {
            return Err(Fail::usage(format!(
                "--param {:?}: motion loop is not supported by this oscillation",
                field.registry_id()
            )))
        }
        MotionField::Preset => {
            return Err(Fail::usage(format!(
                "--param {:?}: this oscillation does not consume motion presets",
                field.registry_id()
            )))
        }
    }
    Ok(())
}

/// Map a [`TargetError`] from `targets::write` / `read` to a bad-command-line message.
fn target_fail(id: &str, err: TargetError) -> Fail {
    match err {
        TargetError::UnknownId { .. } => {
            Fail::usage(format!("--param {id:?}: unknown parameter id"))
        }
        TargetError::NonGraphId { .. } => {
            Fail::usage(format!("--param {id:?} is not a render parameter"))
        }
        other => Fail::usage(format!("--param {id:?}: {other}")),
    }
}

/// Apply `--param` overrides to one oscillation, clamping each effective value.
///
/// `morph.t` on an oscillation that carries an oscillation-local `morph` sets its
/// runtime [`OscMorph`](owb_project::osc::OscMorph) override (clamped through the
/// registry spec) and does not touch the graph; when the oscillation has no `morph`
/// block it falls through to the graph path unchanged. Graph ids go through
/// [`owb_project::targets::write`] (top precedence, before the engine is built) and the
/// effective value is read back; `motion.*` ids write the oscillation's
/// [`OscMotion`](owb_project::OscMotion). `params[i].value` is replaced with the
/// effective clamped value, in the order given.
pub(crate) fn apply_to_oscillation(
    osc: &mut Oscillation,
    params: &mut [ParamOverride],
) -> Result<(), Fail> {
    for index in 0..params.len() {
        let id = params[index].id.clone();
        let raw = params[index].value;
        if id == "morph.t" {
            if let Some(morph) = osc.morph.as_mut() {
                let clamped = owb_project::osc::clamp_morph_t(raw);
                morph.set_t_override(clamped);
                params[index].value = clamped;
                continue;
            }
        }
        if let Some(field) = MotionField::from_registry_id(&id) {
            let clamped = clamp_motion(field, raw);
            apply_motion_to(osc, field, clamped)?;
            params[index].value = clamped;
        } else {
            owb_project::targets::write(&mut osc.graph, &id, raw)
                .map_err(|err| target_fail(&id, err))?;
            let clamped =
                owb_project::targets::read(&osc.graph, &id).map_err(|err| target_fail(&id, err))?;
            params[index].value = clamped;
        }
    }
    Ok(())
}

/// Apply `--param` overrides to every oscillation of `project` (the project/show
/// commands), before any engine or session is built.
///
/// For `morph.t` when at least one oscillation carries a `morph` block, every
/// morph-bearing oscillation gets the clamped runtime override and the others are
/// skipped (no graph write, no error). When no oscillation has a `morph` block the
/// existing graph-write path runs on every oscillation, unchanged.
pub(crate) fn apply_to_project(
    project: &mut Project,
    params: &mut [ParamOverride],
) -> Result<(), Fail> {
    if params.is_empty() {
        return Ok(());
    }
    if project.oscillations.is_empty() {
        return Err(Fail::usage(format!(
            "--param {:?}: the project has no oscillation to apply it to",
            params[0].id
        )));
    }
    for index in 0..params.len() {
        let id = params[index].id.clone();
        let raw = params[index].value;
        if id == "morph.t" && project.oscillations.iter().any(|osc| osc.morph.is_some()) {
            let clamped = owb_project::osc::clamp_morph_t(raw);
            for osc in &mut project.oscillations {
                if let Some(morph) = osc.morph.as_mut() {
                    morph.set_t_override(clamped);
                }
            }
            params[index].value = clamped;
            continue;
        }
        if let Some(field) = MotionField::from_registry_id(&id) {
            let clamped = clamp_motion(field, raw);
            for osc in &mut project.oscillations {
                apply_motion_to(osc, field, clamped)?;
            }
            params[index].value = clamped;
        } else {
            for osc in &mut project.oscillations {
                owb_project::targets::write(&mut osc.graph, &id, raw)
                    .map_err(|err| target_fail(&id, err))?;
            }
            let clamped = owb_project::targets::read(&project.oscillations[0].graph, &id)
                .map_err(|err| target_fail(&id, err))?;
            params[index].value = clamped;
        }
    }
    Ok(())
}

/// The summary clause for the effective overrides: `, param morph.t=0.5` each, in order.
pub(crate) fn param_clause(params: &[ParamOverride]) -> String {
    let mut out = String::new();
    for param in params {
        out.push_str(&format!(", param {}={}", param.id, param.value));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeMap;

    use crate::cmd::pipeline::{self, Request, Subject};
    use owb_graph::{Graph, Node};
    use owb_project::osc::{OscMorph, OscMorphTarget};
    use owb_project::{Cue, Transition};

    fn msg(f: Fail) -> (u8, String) {
        (f.code, f.msg)
    }

    #[test]
    fn issue_53_parsers_keep_their_wording() {
        // Every string was pinned by the command that used the private copy;
        // the hoist must not have merged any of them.
        assert_eq!(
            msg(parse_rate("fast", "--fs").expect_err("not a number")),
            (2, "--fs needs a number, got \"fast\"".to_string())
        );
        assert_eq!(
            msg(parse_rate("0", "--fps").expect_err("not positive")),
            (2, "--fps must be finite and positive, got 0".to_string())
        );
        assert_eq!(
            msg(parse_finite("NaN", "--trim-db").expect_err("not finite")),
            (2, "--trim-db must be finite, got \"NaN\"".to_string())
        );
        assert_eq!(
            msg(parse_frames("0").expect_err("below one")),
            (2, "--frames must be at least 1".to_string())
        );
        assert_eq!(
            msg(parse_frames_at_most("10001", 10_000).expect_err("bench ceiling")),
            (2, "--frames must be at most 10000, got 10001".to_string())
        );
        assert_eq!(
            msg(parse_frames_between("200001", 200_000).expect_err("play ceiling")),
            (
                2,
                "--frames must be between 1 and 200000, got 200001".to_string()
            )
        );
        assert_eq!(
            msg(parse_res("4097").expect_err("above MAX_RES")),
            (2, "--res must be between 1 and 4096, got 4097".to_string())
        );
        assert_eq!(
            msg(parse_res_in("15", 16, 4096).expect_err("view floor")),
            (2, "--res must be in 16..=4096, got 15".to_string())
        );
        assert_eq!(
            msg(parse_margin("1.5").expect_err("not a margin")),
            (
                2,
                "--fit must be a margin in 0..1 (a fraction of the half-frame), got 1.5"
                    .to_string()
            )
        );
        assert_eq!(
            msg(parse_beat("-1").expect_err("negative beat")),
            (2, "--beat must be finite and >= 0, got \"-1\"".to_string())
        );
        assert_eq!(
            msg(parse_beats("0").expect_err("empty wrap")),
            (2, "--beats must be finite and > 0, got \"0\"".to_string())
        );
        assert_eq!(
            msg(parse_bpm("10").expect_err("slow")),
            (
                2,
                "--bpm must be a tempo in 20..=300, got \"10\"".to_string()
            )
        );
        assert_eq!(
            msg(parse_seconds("0").expect_err("zero duration")),
            (
                2,
                "--seconds must be finite and positive, got \"0\"".to_string()
            )
        );
        assert_eq!(
            msg(parse_port("http").expect_err("not a port")),
            (
                2,
                "--port needs a TCP port number, got \"http\"".to_string()
            )
        );
        assert_eq!(
            msg(parse_bind("nope").expect_err("not an address")),
            (
                2,
                "--bind needs an IP address (e.g. 127.0.0.1 or 0.0.0.0), got \"nope\"".to_string()
            )
        );
        let mut next = 0;
        assert_eq!(
            msg(option_value(&[], &mut next, None, "--out").expect_err("dangling")),
            (2, "--out needs a value".to_string())
        );
        // A `--res` too large for a u32 is still "not a whole number", as before.
        assert_eq!(
            msg(parse_res("5000000000").expect_err("overflows u32")),
            (
                2,
                "--res needs a whole number, got \"5000000000\"".to_string()
            )
        );
    }

    #[test]
    fn issue_53_frame_len_words_the_source_per_command() {
        let stream = frame_len(96_000.0, 1e-3, "stream").expect_err("too many samples");
        assert!(
            stream
                .msg
                .starts_with("--fps 0.001 is too low for a 96000 Hz stream"),
            "{}",
            stream.msg
        );
        let file = frame_len(96_000.0, 1e-3, "file").expect_err("too many samples");
        assert_eq!(
            file.msg,
            stream.msg.replace(" Hz stream", " Hz file"),
            "only the source noun differs"
        );
        assert_eq!(
            frame_len(96_000.0, 60.0, "stream").expect("a normal frame"),
            1600
        );
    }

    #[test]
    fn issue_53_look_parses_the_two_names() {
        assert_eq!(Look::parse("scope").expect("scope"), Look::Scope);
        assert_eq!(Look::parse("oracle").expect("oracle"), Look::Oracle);
        let bad = Look::parse("Scope").expect_err("names are lowercase");
        assert_eq!(bad.code, 2);
        assert_eq!(
            bad.msg,
            "--look needs scope or oracle, got \"Scope\"".to_string()
        );
        assert_eq!(Look::Scope.frame_bytes(4), 48);
        assert_eq!(Look::Oracle.frame_bytes(4), 16);
        assert_eq!(Look::Scope.name(), "RGB");
        assert_eq!(Look::Oracle.name(), "gray");
    }

    #[test]
    fn issue_53_fail_formats_as_its_message() {
        let fail = Fail::failed("cannot write");
        assert_eq!(fail.to_string(), "cannot write");
        let usage = Fail::usage("missing --out");
        assert_eq!(usage.code, 2);
        assert_eq!(usage.to_string(), "missing --out");
    }

    // ---- issue #60: an output equal to the input must never replace the source ----

    /// A temp directory for one test, removed when the guard drops.
    struct TmpDir(PathBuf);

    impl TmpDir {
        fn new(tag: &str) -> Self {
            let mut p = std::env::temp_dir();
            p.push(format!("owb-cli-args-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).expect("create the temp dir");
            Self(p)
        }

        fn file(&self, name: &str, body: &str) -> PathBuf {
            let p = self.0.join(name);
            std::fs::write(&p, body)
                .unwrap_or_else(|e| panic!("cannot write {}: {e}", p.display()));
            p
        }
    }

    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn issue_60_refuses_an_output_that_names_the_input_file() {
        // `owb convert v.csv --out v.csv` used to replace the source with a PNG and exit 0
        // (issue #60). Every spelling of the input path is the input.
        let dir = TmpDir::new("clobber");
        let input = dir.file("v.csv", "0,0\n1,1\n");
        std::fs::create_dir_all(dir.0.join("sub")).expect("create the sub dir");

        let spellings = [
            input.clone(),
            dir.0.join(".").join("v.csv"),
            dir.0.join("sub").join("..").join("v.csv"),
        ];
        for out in &spellings {
            let fail = refuse_overwriting(&input, &[("--out", Some(out.as_path()))])
                .expect_err("an output equal to the input must be refused");
            assert_eq!(
                fail.code, 2,
                "the refusal is a usage error, not a write error"
            );
            assert_eq!(
                fail.msg,
                format!("--out would overwrite the input file {}", input.display()),
                "the message names the option and the source"
            );
        }

        // Each option speaks for itself, and an absent option is no error.
        let fail = refuse_overwriting(&input, &[("--out", None), ("--wav", Some(&input))])
            .expect_err("--wav equal to the input must be refused");
        assert_eq!(
            fail.msg,
            format!("--wav would overwrite the input file {}", input.display())
        );

        // A symlink to the input is the input too.
        #[cfg(unix)]
        {
            let link = dir.0.join("link.csv");
            std::os::unix::fs::symlink(&input, &link).expect("create the symlink");
            let fail = refuse_overwriting(&input, &[("--out", Some(link.as_path()))])
                .expect_err("a symlink to the input must be refused");
            assert_eq!(fail.code, 2);
        }

        // A different output is accepted, whether or not it exists yet.
        assert!(refuse_overwriting(&input, &[("--out", Some(&dir.0.join("x.png")))]).is_ok());
        let png = dir.file("y.png", "not really a png");
        assert!(refuse_overwriting(&input, &[("--out", Some(png.as_path()))]).is_ok());
        // Two different files in the same directory are different files.
        let other = dir.file("w.csv", "1,1\n2,2\n");
        assert!(refuse_overwriting(&input, &[("--wav", Some(other.as_path()))]).is_ok());

        // The refusals never touched the source.
        assert_eq!(
            std::fs::read_to_string(&input).expect("the input still reads"),
            "0,0\n1,1\n"
        );
    }

    // ---- s2b-10: shared --param parser / application helpers ----

    #[test]
    fn param_parser_accepts_known_ids_and_rejects_bad_pairs() {
        let ok = parse_param("morph.t=0.5").expect("a known registry id parses");
        assert_eq!(ok.id, "morph.t");
        assert_eq!(ok.value, 0.5);
        let motion = parse_param(" motion.amp = 0.2 ").expect("trimmed pair parses");
        assert_eq!(motion.id, "motion.amp");
        assert_eq!(motion.value, 0.2);
        // Every registry id the CLI can name is known (graph, motion and non-render).
        for id in [
            "xform.rx",
            "warp.amount",
            "cam.yaw",
            "scan.samples",
            "morph.t",
            "source.height",
            "motion.period_beats",
            "motion.preset",
            "look.exposure",
            "inst.gain",
            "render.raster",
            "warp.kind",
        ] {
            assert!(
                is_known_registry_id(id),
                "registry id {id:?} must be recognised"
            );
        }
        // Unknown id: exit 2, message names the id.
        let unknown = parse_param("nope.x=1").expect_err("unknown id is a usage error");
        assert_eq!(unknown.code, 2);
        assert!(unknown.msg.contains("nope.x"), "{}", unknown.msg);
        // Malformed pair (no '='): exit 2, message names the raw token (the id).
        let missing = parse_param("xform.rx").expect_err("no '=' is a usage error");
        assert_eq!(missing.code, 2);
        assert!(missing.msg.contains("xform.rx"), "{}", missing.msg);
        // Non-numeric and non-finite values: exit 2, message names the id.
        let text = parse_param("xform.rx=fast").expect_err("non-numeric value");
        assert_eq!(text.code, 2);
        assert!(text.msg.contains("xform.rx"), "{}", text.msg);
        let nan = parse_param("xform.rx=NaN").expect_err("NaN is refused");
        assert_eq!(nan.code, 2);
        assert!(nan.msg.contains("xform.rx"), "{}", nan.msg);
        let inf = parse_param("xform.rx=inf").expect_err("inf is refused");
        assert_eq!(inf.code, 2);
        assert!(inf.msg.contains("xform.rx"), "{}", inf.msg);
        let empty = parse_param("=1").expect_err("empty id");
        assert_eq!(empty.code, 2);
    }

    #[test]
    fn param_motion_clamps_and_clause_keeps_order() {
        assert_eq!(clamp_motion(MotionField::Amp, 2.0), 1.0);
        assert_eq!(clamp_motion(MotionField::Amp, -1.0), 0.0);
        assert_eq!(clamp_motion(MotionField::PeriodBeats, 0.0), 0.05);
        assert_eq!(clamp_motion(MotionField::PeriodBeats, 999.0), 64.0);
        assert_eq!(clamp_motion(MotionField::Phase, 3.0), 1.0);
        assert_eq!(clamp_motion(MotionField::Loop, 0.0), 1.0);
        assert_eq!(clamp_motion(MotionField::Preset, 99.0), 13.0);

        let params = vec![
            ParamOverride {
                id: "morph.t".into(),
                value: 1.0,
            },
            ParamOverride {
                id: "motion.amp".into(),
                value: 0.2,
            },
        ];
        assert_eq!(
            param_clause(&params),
            ", param morph.t=1, param motion.amp=0.2"
        );
        assert_eq!(param_clause(&[]), "");
    }

    // ---- s2b-07: `morph.t` reaches the oscillation-local morph ----

    /// The fixture frame budget: 1600 samples per frame at 96 kHz is 60 fps.
    const N: f64 = 1600.0;

    /// `text -> fit -> transform -> scan`, with no `morph` graph node.
    fn param_graph(text: &str, n: f64) -> Graph {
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

    /// `text(A) + text(B) -> morph -> scan`, so the graph itself has a `morph` node.
    fn morph_node_graph(n: f64) -> Graph {
        let mut g = Graph::new();
        let a = g.add_node(Node::new("a", "text").with_text("AB"));
        let b = g.add_node(Node::new("b", "text").with_text("CD"));
        let morph = g.add_node(Node::new("morph", "morph").with_params(vec![0.0, 1.0]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![n]));
        g.connect((a, 0), (morph, 0));
        g.connect((b, 0), (morph, 1));
        g.connect((morph, 0), (scan, 0));
        g
    }

    /// One oscillation carrying an oscillation-local morph whose B is the same source
    /// with `xform.tx = 0.4`.
    fn morph_osc() -> Oscillation {
        let mut osc = Oscillation::new("a", param_graph("AB", N));
        let mut xform = BTreeMap::new();
        xform.insert("xform.tx".to_string(), 0.4);
        osc.morph = Some(OscMorph {
            target: OscMorphTarget::Variant {
                fit: BTreeMap::new(),
                xform,
                warp: BTreeMap::new(),
                cam: BTreeMap::new(),
            },
            t: 0.0,
            ..OscMorph::default()
        });
        osc
    }

    /// A one-oscillation project with a morph-bearing oscillation.
    fn morph_project(name: &str) -> Project {
        let mut p = Project::new(name);
        p.bpm = 120.0;
        p.oscillations = vec![morph_osc()];
        p.cues = vec![Cue::new("a", 4.0, Transition::cut())];
        p
    }

    /// Apply `--param` overrides to `project` and render it to `wav`, returning the
    /// render outcome and the effective parameter clause. Mirrors the project command's
    /// `render_wav_with_params` helper without crossing this module's write scope.
    fn render_wav_with_params(
        project: &Project,
        wav: &Path,
        params: &[&str],
    ) -> Result<(pipeline::Outcome, String), Fail> {
        let mut parsed = Vec::new();
        for spec in params {
            parsed.push(parse_param(spec)?);
        }
        let mut project = project.clone();
        apply_to_project(&mut project, &mut parsed)?;
        let clause = param_clause(&parsed);
        let request = Request {
            wav: Some(wav.to_path_buf()),
            out: None,
            video: None,
            beat: 0.0,
            fs: 96_000.0,
            res: 128,
            look: Look::Scope,
            music: None,
        };
        let outcome =
            pipeline::render(&project, Path::new("morph.owb"), &request, Subject::Project)?;
        Ok((outcome, clause))
    }

    #[test]
    fn param_morph_t_override_is_echoed_clamped() {
        // A morph-bearing oscillation clamps morph.t=5 to 1, sets the runtime override,
        // leaves the static t alone, and echoes the clamped value.
        let mut osc = morph_osc();
        let mut params = vec![parse_param("morph.t=5").expect("morph.t parses")];
        apply_to_oscillation(&mut osc, &mut params).expect("morph.t applies to a morph");
        assert_eq!(params[0].value, 1.0);
        assert_eq!(osc.morph.as_ref().and_then(|m| m.t_override()), Some(1.0));
        assert_eq!(param_clause(&params), ", param morph.t=1");
        assert_eq!(
            osc.morph.as_ref().map(|m| m.t),
            Some(0.0),
            "the static t is untouched"
        );

        // Negative values clamp to 0.
        let mut osc = morph_osc();
        let mut params = vec![parse_param("morph.t=-1").expect("morph.t parses")];
        apply_to_oscillation(&mut osc, &mut params).expect("negative morph.t applies");
        assert_eq!(params[0].value, 0.0);
        assert_eq!(osc.morph.as_ref().and_then(|m| m.t_override()), Some(0.0));
        assert_eq!(param_clause(&params), ", param morph.t=0");

        // At project level a morph-bearing oscillation takes the override while the
        // morph-less one is skipped (no graph write, no error).
        let mut project = morph_project("param-echo");
        project
            .oscillations
            .push(Oscillation::new("plain", param_graph("CD", N)));
        let mut params = vec![parse_param("morph.t=5").expect("morph.t parses")];
        apply_to_project(&mut project, &mut params).expect("project morph.t applies");
        assert_eq!(params[0].value, 1.0);
        assert_eq!(
            project.oscillations[0]
                .morph
                .as_ref()
                .and_then(|m| m.t_override()),
            Some(1.0)
        );
        assert!(project.oscillations[1].morph.is_none());
        assert_eq!(param_clause(&params), ", param morph.t=1");
    }

    #[test]
    fn param_morph_t_changes_a_morph_project_wav() {
        let dir = TmpDir::new("param-morph-t");
        let project = morph_project("param-morph-t");
        let at_zero = dir.0.join("t0.wav");
        let at_one = dir.0.join("t1.wav");
        let at_one_again = dir.0.join("t1-again.wav");

        let (zero, zero_clause) =
            render_wav_with_params(&project, &at_zero, &["morph.t=0.0"]).expect("t=0 render");
        let (one, one_clause) =
            render_wav_with_params(&project, &at_one, &["morph.t=1.0"]).expect("t=1 render");
        let (one_again, _) =
            render_wav_with_params(&project, &at_one_again, &["morph.t=1.0"]).expect("t=1 repeat");
        assert!(zero_clause.contains("param morph.t=0"), "{zero_clause}");
        assert!(one_clause.contains("param morph.t=1"), "{one_clause}");
        assert_eq!(zero.frames, one.frames);
        assert_eq!(one.frames, one_again.frames);

        let zero_bytes = std::fs::read(&at_zero).expect("t=0 wav reads");
        let one_bytes = std::fs::read(&at_one).expect("t=1 wav reads");
        let again_bytes = std::fs::read(&at_one_again).expect("t=1 repeat wav reads");
        assert_ne!(
            zero_bytes, one_bytes,
            "morph.t=0 and morph.t=1 must change the morph project's WAV"
        );
        assert_eq!(
            one_bytes, again_bytes,
            "the morph.t override is deterministic on repeat"
        );
    }

    #[test]
    fn param_morph_t_without_oscillation_morph_keeps_the_graph_path() {
        // No oscillation-local morph, no graph morph node: the graph path fails exactly
        // as before (`targets::write` needs a `morph` node).
        let mut osc = Oscillation::new("plain", param_graph("AB", N));
        let mut params = vec![parse_param("morph.t=0.5").expect("morph.t parses")];
        let fail = apply_to_oscillation(&mut osc, &mut params)
            .expect_err("without osc.morph the graph path requires a morph node");
        assert_eq!(fail.code, 2);
        assert!(
            fail.msg.contains("needs a \"morph\" node"),
            "message is the existing graph error: {}",
            fail.msg
        );
        assert_eq!(params[0].value, 0.5, "the value is left as parsed on error");

        // No oscillation-local morph, graph has a morph node: the existing graph write
        // succeeds and clamps as before.
        let mut osc = Oscillation::new("graph-morph", morph_node_graph(N));
        let mut params = vec![parse_param("morph.t=5").expect("morph.t parses")];
        apply_to_oscillation(&mut osc, &mut params).expect("the graph morph node takes morph.t");
        assert_eq!(params[0].value, 1.0);
        assert!(osc.morph.is_none(), "no runtime override is created");
        let node = osc
            .graph
            .nodes
            .iter()
            .find(|n| n.id == "morph")
            .expect("the graph has its morph node");
        assert_eq!(node.params[0], 1.0);

        // Project level, no oscillation morph anywhere: every oscillation goes through
        // the graph write, so one without a morph node still errors.
        let mut project = Project::new("param-graph-path");
        project.bpm = 120.0;
        project.oscillations = vec![
            Oscillation::new("a", morph_node_graph(N)),
            Oscillation::new("b", param_graph("CD", N)),
        ];
        project.cues = vec![
            Cue::new("a", 4.0, Transition::cut()),
            Cue::new("b", 4.0, Transition::cut()),
        ];
        let mut params = vec![parse_param("morph.t=0.5").expect("morph.t parses")];
        let fail = apply_to_project(&mut project, &mut params)
            .expect_err("a project with no oscillation morph keeps the graph write on all");
        assert_eq!(fail.code, 2);
        assert!(fail.msg.contains("needs a \"morph\" node"), "{}", fail.msg);

        // Every graph carrying a morph node: the project graph write succeeds.
        let mut project = Project::new("param-graph-path-ok");
        project.bpm = 120.0;
        project.oscillations = vec![
            Oscillation::new("a", morph_node_graph(N)),
            Oscillation::new("b", morph_node_graph(N)),
        ];
        project.cues = vec![
            Cue::new("a", 4.0, Transition::cut()),
            Cue::new("b", 4.0, Transition::cut()),
        ];
        let mut params = vec![parse_param("morph.t=5").expect("morph.t parses")];
        apply_to_project(&mut project, &mut params).expect("both graphs take morph.t");
        assert_eq!(params[0].value, 1.0);
        for osc in &project.oscillations {
            let node = osc
                .graph
                .nodes
                .iter()
                .find(|n| n.id == "morph")
                .expect("the oscillation has a morph node");
            assert_eq!(
                node.params[0], 1.0,
                "{} graph morph.t clamps to 1",
                osc.name
            );
        }
    }
}
