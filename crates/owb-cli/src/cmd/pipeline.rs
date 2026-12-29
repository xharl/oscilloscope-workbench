//! The render pipeline `owb osc render` and `owb project render` share (issue #33).
//!
//! Both commands are one job — walk a [`Project`]'s [`ProjectEngine`] frame by frame and
//! write a WAV, a PNG and/or an MP4 — so they take their flags through the same helpers
//! and drive the same [`render`] here. `owb osc render` differs only in what it *feeds*:
//! it parses one `.osc`, wraps it in a one-cue project (`cmd::osc::one_cue_project`) and
//! renders that, so there is no second engine path to drift from the project one.
//!
//! # Shared, and deliberately not
//!
//! Shared: [`Fail`], [`Look`], `option_value` / `parse_rate` / `parse_res` / `parse_beat`
//! / `parse_beats` / `parse_bpm` (defined once in [`crate::cmd::args`] and re-exported
//! here), [`Plan`] / `frame_plan` / `total_samples`, [`build_sim`] / [`render_frame`] /
//! [`check_image`] / [`save_frame`], [`cue_look_at`], [`VideoPipe`], [`Request`] /
//! [`Outcome`] and the [`render`] driver.
//!
//! Not shared, on purpose: each command's usage text and `parse_args` (the flags differ:
//! `--beats` is the one-cue wrap's cue length, `--bpm` is an optional override for a
//! project), its `Summary` line and its `run` wrapper. Two frame-grid errors are also
//! worded per command — "of the oscillation" vs "of the project", `--beats` vs "the
//! project spans" — because those strings are user-visible and asserted by the existing
//! tests; [`Subject`] carries the difference as data instead of a second copy of
//! `frame_plan`.
//!
//! # Frame <-> beat
//!
//! Every frame is `n = engine.samples_per_frame()` samples at `fs` Hz, so a frame lasts
//! `n / fs` seconds and `beats_per_frame = (n / fs) . (bpm / 60)`. Frame `k` is rendered
//! at the **middle** of the beat span it covers, `beat = (k + 0.5) . beats_per_frame`,
//! except that the last frame — usually truncated — is sampled at the middle of *its*
//! span, `[k·bpf, total_beats)`; `(k + 0.5)·bpf` can lie past the end of the set, which
//! `locate` would hold (no loop) or wrap to the first cue (a looping set). The render is
//! `ceil(total_beats / beats_per_frame)` frames long.
//!
//! [`ProjectEngine`]: owb_project::ProjectEngine

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitCode, Stdio};

use owb_core::frame::Frame;
use owb_project::{prepare_project, OscLook, Project, ProjectEngine};
use owb_sim::render::{save_png, save_png_rgb};
use owb_sim::{ScopeProfile, ScopeSim};

use crate::wav::write_wav;
use owb_audio::music::MusicBed;
use owb_dsp::mix::{mix_into, MixGains};

pub(crate) use crate::cmd::args::{
    option_value, parse_beat, parse_beats, parse_bpm, parse_rate, parse_res, Fail, Look,
    MAX_FRAME_SAMPLES,
};

/// Largest absolute per-channel gain `--mix-shape` / `--mix-music` accept.
pub(crate) const MAX_MIX_GAIN: f32 = 8.0;

/// The `--music` request: a stereo WAV plus the per-channel mixer gains.
#[derive(Debug, Clone)]
pub(crate) struct MusicRequest {
    /// The music file (`--music`).
    pub(crate) path: PathBuf,
    /// Per-channel gains (`--mix-shape` on the shape pair, `--mix-music` on the music).
    pub(crate) gains: MixGains,
}

/// Parse `g` or `gx,gy` into a per-channel gain pair.
///
/// One number sets both channels; two set them independently (shape: X then Y, music:
/// left then right). Every value must be finite and within [`MAX_MIX_GAIN`]; anything
/// else is a usage error naming the flag.
pub(crate) fn parse_gain_pair(raw: &str, flag: &str) -> Result<[f32; 2], Fail> {
    let parse_one = |text: &str| -> Result<f32, Fail> {
        let g: f32 = text.trim().parse().map_err(|_| {
            Fail::usage(format!(
                "{flag} {raw:?} is not a gain (expected a number or two numbers gx,gy)"
            ))
        })?;
        if !g.is_finite() {
            return Err(Fail::usage(format!("{flag} {raw:?} must be finite")));
        }
        if g.abs() > MAX_MIX_GAIN {
            return Err(Fail::usage(format!(
                "{flag} {g} is out of range (|gain| <= {MAX_MIX_GAIN})"
            )));
        }
        Ok(g)
    };
    let parts: Vec<&str> = raw.split(',').collect();
    match parts.as_slice() {
        [only] => {
            let g = parse_one(only)?;
            Ok([g, g])
        }
        [a, b] => Ok([parse_one(a)?, parse_one(b)?]),
        _ => Err(Fail::usage(format!(
            "{flag} {raw:?} wants one gain or two (gx,gy)"
        ))),
    }
}

/// Stream rate used when `--fs` is not given (the `ideal-dc` preset's rate).
pub(crate) const DEFAULT_FS: f64 = 96_000.0;

/// Raster edge used when `--res` is not given (the `CrtLook` default).
pub(crate) const DEFAULT_RES: u32 = 1024;

/// Upper bound on the frames one render may produce.
///
/// `frames = total_beats / beats_per_frame` grows with `--beats` / `--fs`, and every
/// frame costs a scan (and a CRT render for `--video`), so 200 000 frames — 55 minutes at
/// 60 fps — is the honest ceiling before the numbers stop being a render.
const MAX_FRAMES: u64 = 200_000;

/// Upper bound on `frames * n`, the sample count the WAV path holds in memory.
///
/// `2^25` stereo pairs is 268 MB of `f32` XY — about six minutes at 96 kHz. A longer
/// render should be cut into chunks (a shorter `--beats`, a split project) rather than by
/// removing the check.
const MAX_TOTAL_SAMPLES: u64 = 1 << 25;

/// x264 thread count for every video export (issue #46).
///
/// Fixed so the same frames produce the same bytes on every machine: x264 is
/// deterministic given a thread count, but its default is derived from the host's core
/// count and changes the bitstream.
const VIDEO_THREADS: &str = "4";

/// Refuse a frame budget past [`MAX_FRAME_SAMPLES`] before anything is scanned (issue #62).
///
/// `args::frame_len` applies that ceiling to the rates a user types (`--fps`, `owb render`,
/// `owb convert`), but a project carries its own samples per frame — `settings.resolution`,
/// or a scan node's `n` — so `project render` had no such guard at all. A typo in
/// `settings.resolution` (16000, 1600000) became hundreds of megabytes of frame, `1e8` took
/// ~50 s and ~800 MB for a single PNG, and `1e9` never finished. The limit and its wording
/// are the ones the CLI rates already use.
pub(crate) fn frame_samples(n: u32, subject: Subject) -> Result<(), Fail> {
    if u64::from(n) <= u64::from(MAX_FRAME_SAMPLES) {
        return Ok(());
    }
    Err(Fail::usage(format!(
        "{} renders frames of {n} samples (limit {MAX_FRAME_SAMPLES}); {}",
        subject.noun(),
        subject.frame_sample_hint()
    )))
}

/// Beat sampled by `--out` when `--beat` is not given.
pub(crate) const DEFAULT_BEAT: f64 = 0.0;

/// Which command is rendering: the frame-grid errors word themselves per command, and
/// those strings are user-visible (the CLI tests assert them), so the difference is data
/// here rather than a second copy of [`frame_plan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Subject {
    /// `owb osc render`: one oscillation wrapped in a one-cue project.
    Oscillation,
    /// `owb project render`: a whole `.owb` setlist.
    Project,
}

impl Subject {
    /// The noun the frame-grid messages use: `"the oscillation"` / `"the project"`.
    fn noun(self) -> &'static str {
        match self {
            Self::Oscillation => "the oscillation",
            Self::Project => "the project",
        }
    }

    /// The message for a span with nothing in it (`0` beats, or a NaN beat count).
    fn nothing_to_render(self, total_beats: f64) -> String {
        match self {
            Self::Oscillation => format!("--beats {total_beats}: there is nothing to render"),
            Self::Project => {
                format!("the project spans {total_beats} beats; there is nothing to render")
            }
        }
    }

    /// The message for a span shorter than the one frame it would need.
    fn less_than_a_frame(self, total_beats: f64, beats_per_frame: f64) -> String {
        match self {
            Self::Oscillation => format!(
                "{total_beats} beats is less than one frame of {beats_per_frame} beats; \
                 there is nothing to render"
            ),
            Self::Project => format!(
                "the project spans {total_beats} beats, less than one frame of \
                 {beats_per_frame} beats; there is nothing to render"
            ),
        }
    }

    /// The advice the in-memory sample ceiling appends (`--wav` too long).
    fn memory_hint(self) -> &'static str {
        match self {
            Self::Oscillation => "render a shorter --beats or a slower --fs",
            Self::Project => "render a shorter set or split it into projects",
        }
    }

    /// The advice the per-frame sample ceiling appends (issue #62): where the frame length
    /// comes from, and what to lower.
    fn frame_sample_hint(self) -> &'static str {
        match self {
            Self::Oscillation => "the scan node's `n` sets the frame length; lower its budget",
            Self::Project => {
                "settings.resolution (or a scan node's `n`) sets the frame length; lower it"
            }
        }
    }
}

/// The frame grid a render walks: `n` samples per frame at `fs`, `bpm` tempo.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Plan {
    /// Samples per frame, `ProjectEngine::samples_per_frame()`.
    n: u32,
    /// Stream rate of the frames.
    fs: f64,
    /// Tempo the grid was built for (the project's, or `--bpm`).
    bpm: f64,
    /// `(n / fs) * (bpm / 60)` beats covered by one frame.
    beats_per_frame: f64,
    /// The render's span in beats (one pass of the set; `loop` ignored).
    total_beats: f64,
    /// `ceil(total_beats / beats_per_frame)`, at least 1.
    frames: u64,
}

impl Plan {
    /// The beat frame `k` is rendered at: the middle of its beat span.
    ///
    /// For every frame but the last that is `(k + 0.5) * beats_per_frame`. The last frame
    /// is often truncated (`total_beats / beats_per_frame` is not a whole number), so it is
    /// sampled at the middle of *its* span, `[k·bpf, total_beats)` — `(k + 0.5)·bpf` can lie
    /// past the end of the set, which `locate` would hold (no loop) or wrap to the start of
    /// a looping set, putting one frame of the wrong cue at the end of the recording.
    pub(crate) fn beat_of(&self, k: u64) -> f64 {
        let start = k as f64 * self.beats_per_frame;
        let end = ((k + 1) as f64 * self.beats_per_frame).min(self.total_beats);
        if end > start {
            0.5 * (start + end)
        } else {
            start
        }
    }

    /// The frame whose beat span contains `beat`, clamped into the render.
    pub(crate) fn frame_of(&self, beat: f64) -> u64 {
        let raw = (beat / self.beats_per_frame).floor();
        if !raw.is_finite() || raw <= 0.0 {
            0
        } else {
            (raw as u64).min(self.frames.saturating_sub(1))
        }
    }

    /// Frames per second the render plays at: `fs / n`.
    pub(crate) fn fps(&self) -> f64 {
        self.fs / f64::from(self.n)
    }
}

/// `ceil` with a relative snap, so a span that is a whole number of frames in the
/// arithmetic (8 beats / (1/30) = 240) does not gain a frame from a 1-ulp undershoot.
fn whole_frames(ratio: f64) -> Option<u64> {
    if !ratio.is_finite() || ratio <= 0.0 {
        return None;
    }
    let nearest = ratio.round();
    let frames = if (ratio - nearest).abs() <= 1e-9 * ratio.max(1.0) {
        nearest
    } else {
        ratio.ceil()
    };
    if frames > u64::MAX as f64 {
        None
    } else {
        Some(frames as u64)
    }
}

/// Build the frame grid, range-checking the frame count before anything is rendered.
pub(crate) fn frame_plan(
    n: u32,
    fs: f64,
    bpm: f64,
    total_beats: f64,
    subject: Subject,
) -> Result<Plan, Fail> {
    let beats_per_frame = (f64::from(n) / fs) * (bpm / 60.0);
    if !(beats_per_frame.is_finite() && beats_per_frame > 0.0) {
        return Err(Fail::usage(format!(
            "--fs {fs} with bpm {bpm} and {n} samples per frame gives a non-positive \
             beats_per_frame ({beats_per_frame}); nothing could be rendered"
        )));
    }
    if !(total_beats.is_finite() && total_beats > 0.0) {
        return Err(Fail::failed(subject.nothing_to_render(total_beats)));
    }
    let frames = whole_frames(total_beats / beats_per_frame).ok_or_else(|| {
        Fail::usage(format!(
            "--fs {fs} makes {} frames of {n} samples overflow a frame count",
            total_beats / beats_per_frame
        ))
    })?;
    if frames == 0 {
        return Err(Fail::failed(
            subject.less_than_a_frame(total_beats, beats_per_frame),
        ));
    }
    if frames > MAX_FRAMES {
        return Err(Fail::usage(format!(
            "--fs {fs} would render {frames} frames (limit {MAX_FRAMES}): one frame is \
             {beats_per_frame} beats of {}",
            subject.noun()
        )));
    }
    Ok(Plan {
        n,
        fs,
        bpm,
        beats_per_frame,
        total_beats,
        frames,
    })
}

/// Total samples in `frames` frames of `n`, checked before anything is allocated.
pub(crate) fn total_samples(frames: u64, n: u32, subject: Subject) -> Result<u64, Fail> {
    let total = (frames).checked_mul(u64::from(n)).ok_or_else(|| {
        Fail::usage(format!(
            "{frames} frames x {n} samples per frame overflows a u64 sample count"
        ))
    })?;
    if total > MAX_TOTAL_SAMPLES {
        return Err(Fail::usage(format!(
            "--wav would hold {frames} frames x {n} samples = {total} samples in memory \
             (limit {MAX_TOTAL_SAMPLES}); {}",
            subject.memory_hint()
        )));
    }
    Ok(total)
}

/// Build the simulator for `profile_name` at `fs` / `res` in `look`, through the tube look
/// `tube` (the cue's [`OscLook`]).
///
/// The scan ran at `fs`, so the profile derives its filters and the beam `dt` from that
/// rate (as `owb render` does when `--fs` overrides the preset), and `--res` sizes the
/// raster of both looks (the look's own `res` for the tube, the profile's for the oracle).
/// `--look scope` plays `tube.to_crt_look()` at `res` (the cue's own look — for a `.osc`
/// that is the file's look, and a one-cue project has exactly one); `--look oracle`
/// ignores the tube look (`ScopeSim::new`).
pub(crate) fn build_sim(
    profile_name: &str,
    tube: &OscLook,
    fs: f64,
    res: u32,
    look: Look,
) -> Result<ScopeSim, Fail> {
    let mut profile = ScopeProfile::by_name(profile_name).ok_or_else(|| {
        let known: Vec<String> = ScopeProfile::presets()
            .into_iter()
            .map(|p| p.name)
            .collect();
        Fail::failed(format!(
            "unknown profile {profile_name:?}; known profiles: {}",
            known.join(", ")
        ))
    })?;
    profile.fs = fs;
    profile.res = res;
    Ok(match look {
        Look::Scope => {
            let mut crt = tube.to_crt_look();
            crt.res = res;
            ScopeSim::with_look(&profile, crt)
        }
        Look::Oracle => ScopeSim::new(&profile),
    })
}

/// The tube look of the cue that owns `beat` — the incoming cue during a transition,
/// exactly as [`ProjectEngine::frame_at`] locates the cue. `fallback` is the first cue's
/// look (the project validates that every cue names an oscillation, so it is only a
/// guard against an empty/invalid project reaching this point).
pub(crate) fn cue_look_at<'a>(
    project: &'a Project,
    beat: f64,
    fallback: &'a OscLook,
) -> &'a OscLook {
    let pos = project.locate(beat);
    project
        .cues
        .get(pos.cue_index)
        .and_then(|cue| project.oscillation(&cue.oscillation))
        .map(|osc| &osc.look)
        .unwrap_or(fallback)
}

/// Render one frame in `look`: the CRT composite (RGB8) or the oracle raster (gray8).
///
/// One place decides which simulator entry point a frame goes through, so `--look`
/// cannot drift between the PNG and the video.
pub(crate) fn render_frame(sim: &mut ScopeSim, frame: &Frame, look: Look) -> Vec<u8> {
    match look {
        Look::Scope => sim.render_rgb(frame),
        Look::Oracle => sim.render(frame),
    }
}

/// `save_png` / `save_png_rgb` assert the buffer size; fail as an error, never a panic.
pub(crate) fn check_image(image: &[u8], res: u32, look: Look) -> Result<(), Fail> {
    let want = look.frame_bytes(res);
    if image.len() != want {
        return Err(Fail::failed(format!(
            "simulator returned {} bytes for a {res}x{res} {} raster",
            image.len(),
            look.name()
        )));
    }
    Ok(())
}

/// Write one frame's raster: RGB through the CRT look, gray from the oracle.
///
/// The one place that picks the PNG encoder for a [`Look`], so `--look` cannot
/// send a gray buffer to `save_png_rgb` (which would assert its size).
pub(crate) fn save_frame(path: &Path, res: u32, look: Look, image: &[u8]) -> Result<(), Fail> {
    let written = match look {
        Look::Scope => save_png_rgb(path, res, image),
        Look::Oracle => save_png(path, res, image),
    };
    written.map_err(|e| Fail::failed(format!("cannot write {}: {e}", path.display())))
}

/// Which command is starting the [`VideoPipe`]: the even-raster refusal has been
/// worded per command family since `--video` shipped, and both strings are
/// user-visible, so the difference is data here rather than a second pipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PipeSubject {
    /// `owb render` / `owb sim`: "…the simulator renders {res}x{res}".
    Simulator,
    /// `owb osc render` / `owb project render`: "…this render would use {res}x{res}".
    Render,
}

impl PipeSubject {
    /// The refusal for a raster x264 cannot encode (`yuv420p` needs even edges).
    fn even_raster(self, res: u32) -> String {
        match self {
            Self::Simulator => {
                format!("video export needs an even raster, the simulator renders {res}x{res}")
            }
            Self::Render => {
                format!("video export needs an even raster, this render would use {res}x{res}")
            }
        }
    }
}

/// An ffmpeg process that encodes the simulator's frames into an MP4.
///
/// Frames are streamed, not buffered, and every frame is exactly the raster `save_png` /
/// `save_png_rgb` would compress — gray8 for `--look oracle`, RGB24 for `--look scope`.
/// x264 with `yuv420p` needs even dimensions; the raster is `--res`, which `--video`
/// requires to be even.
///
/// The MP4 is limited-range BT.709 with the tags written explicitly, and its bytes are
/// reproducible for the same frames: x264's default thread count is derived from the
/// host's cores, so a pinned count is part of the reproducibility (issue #46).
pub(crate) struct VideoPipe {
    /// Destination file (`--video`).
    path: PathBuf,
    /// Raster edge in pixels; one frame is `look.frame_bytes(res)` bytes.
    res: u32,
    /// The look the frames come from: decides the input pixel format.
    look: Look,
    child: Child,
    /// `None` once `finish` has closed the pipe.
    stdin: Option<ChildStdin>,
    /// Frames handed to ffmpeg so far.
    frames: u64,
}

impl VideoPipe {
    /// Start `ffmpeg -y -f rawvideo -pix_fmt <gray|rgb24> -s WxH -r <fps> -i - -c:v libx264
    /// -pix_fmt yuv420p -vf scale=out_color_matrix=bt709:out_range=tv,format=yuv420p
    /// -x264-params colorprim=bt709:transfer=bt709:colormatrix=bt709 -color_range tv
    /// -fflags +bitexact -flags:v +bitexact -map_metadata -1 [quality] -threads 4 <path>`.
    ///
    /// The photoreal look gets an explicit quality target (`-crf 16 -preset medium`): its
    /// halation gradients and graticule band badly at x264's default quantization, while
    /// the flat gray oracle raster is happy with the default. No shell is involved: the
    /// arguments go straight to `exec`, so a path with spaces or quotes needs no escaping.
    ///
    /// Colour is limited-range BT.709, converted and tagged explicitly (issue #46): the
    /// rawvideo input is full-range RGB/gray, and without an explicit target matrix swscale
    /// converts with BT.601 while an untagged stream leaves every player to guess — a
    /// saturated P31 green is where a 601/709 mismatch shows. `-x264-params` writes the
    /// matrix/primaries/transfer into the SPS VUI; `-color_range tv` declares the range.
    ///
    /// The container is byte-reproducible for the same frames: `-fflags +bitexact` and
    /// `-map_metadata -1` drop the encoder/version metadata, and the thread count is pinned
    /// because x264's default comes from the host's core count and changes the bitstream.
    pub(crate) fn spawn(
        path: &Path,
        res: u32,
        fps: f64,
        look: Look,
        subject: PipeSubject,
    ) -> Result<Self, Fail> {
        if res == 0 || res % 2 != 0 {
            return Err(Fail::failed(subject.even_raster(res)));
        }
        // `save_png` creates the parent directory; the MP4 path gets the same.
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    Fail::failed(format!("cannot create {}: {e}", parent.display()))
                })?;
            }
        }
        let size = format!("{res}x{res}");
        let rate = format!("{fps}");
        let pix_fmt = if look.is_rgb() { "rgb24" } else { "gray" };
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            pix_fmt,
            "-s",
            &size,
            "-r",
            &rate,
            "-i",
            "-",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-vf",
            "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p",
            "-x264-params",
            "colorprim=bt709:transfer=bt709:colormatrix=bt709",
            "-color_range",
            "tv",
            "-fflags",
            "+bitexact",
            "-flags:v",
            "+bitexact",
            "-map_metadata",
            "-1",
        ]);
        if look.is_rgb() {
            cmd.args(["-crf", "16", "-preset", "medium"]);
        }
        cmd.args(["-threads", VIDEO_THREADS]);
        let mut child = cmd
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                Fail::failed(format!(
                    "cannot start ffmpeg for {} (is ffmpeg installed?): {e}",
                    path.display()
                ))
            })?;
        let stdin = child.stdin.take();
        Ok(Self {
            path: path.to_path_buf(),
            res,
            look,
            child,
            stdin,
            frames: 0,
        })
    }

    /// Hand ffmpeg one frame; `Err` on a short raster or a broken pipe.
    pub(crate) fn write_frame(&mut self, img: &[u8]) -> Result<(), Fail> {
        let want = self.look.frame_bytes(self.res);
        if img.len() != want {
            return Err(Fail::failed(format!(
                "simulator returned {} bytes for a {}x{} {} raster",
                img.len(),
                self.res,
                self.res,
                self.look.name()
            )));
        }
        let stdin = match self.stdin.as_mut() {
            Some(s) => s,
            None => return Err(Fail::failed("the video pipe is already closed")),
        };
        stdin.write_all(img).map_err(|e| {
            Fail::failed(format!(
                "cannot write frame {} to ffmpeg for {}: {e}",
                self.frames,
                self.path.display()
            ))
        })?;
        self.frames += 1;
        Ok(())
    }

    /// Close stdin, drain stderr, reap ffmpeg; `Err` (exit 1) if it failed.
    pub(crate) fn finish(mut self) -> Result<(), Fail> {
        // Dropping the handle is the EOF signal: ffmpeg then finalises the
        // container and exits.
        drop(self.stdin.take());
        // Drain stderr *before* waiting — a full stderr pipe would block ffmpeg
        // forever and `wait` would never return.
        let mut err = String::new();
        if let Some(mut stderr) = self.child.stderr.take() {
            let _ = stderr.read_to_string(&mut err);
        }
        let status = self.child.wait().map_err(|e| {
            Fail::failed(format!(
                "ffmpeg did not exit cleanly for {}: {e}",
                self.path.display()
            ))
        })?;
        if !status.success() {
            let detail = err.trim();
            let hint = if detail.is_empty() {
                status.to_string()
            } else {
                format!("{status}: {detail}")
            };
            return Err(Fail::failed(format!(
                "ffmpeg failed to write {} ({hint})",
                self.path.display()
            )));
        }
        Ok(())
    }
}

impl Drop for VideoPipe {
    fn drop(&mut self) {
        // An error path that never reached `finish` must not leave ffmpeg
        // running (or holding the output file open).
        if self.stdin.take().is_some() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

/// The outputs a render writes and the knobs that shape the frame grid — everything both
/// commands parse identically (`--wav` / `--out` / `--video`, `--beat`, `--fs`, `--res`,
/// `--look`).
pub(crate) struct Request {
    /// `--wav`: every frame as a 24-bit stereo stream.
    pub(crate) wav: Option<PathBuf>,
    /// `--out`: the frame containing `--beat`.
    pub(crate) out: Option<PathBuf>,
    /// `--video`: every frame through ffmpeg.
    pub(crate) video: Option<PathBuf>,
    /// `--beat`: the beat `--out` is taken at.
    pub(crate) beat: f64,
    /// `--fs`: stream rate of the frames.
    pub(crate) fs: f64,
    /// `--res`: raster edge of the PNG / video.
    pub(crate) res: u32,
    /// `--look`: which raster the simulator produces.
    pub(crate) look: Look,
    /// `--music`: the music bed mixed into every frame (shape + music, per-channel
    /// gains in [`MusicRequest::gains`]); `None` = the shape alone (the old render).
    pub(crate) music: Option<MusicRequest>,
}

/// What a render produced, minus the per-command summary wording (name, motion, cue
/// count and the written paths stay with the command that owns them).
#[derive(Debug)]
pub(crate) struct Outcome {
    /// The tube profile the render played through (the first cue's).
    pub(crate) profile: String,
    /// The render's span in beats (one pass of the set).
    pub(crate) total_beats: f64,
    /// Frames rendered (`ceil(total_beats / beats_per_frame)`).
    pub(crate) frames: u64,
    /// Samples per frame.
    pub(crate) frame_len: u32,
    /// Tempo the grid was built for.
    pub(crate) bpm: f64,
    /// Frames per second, `fs / n`.
    pub(crate) fps: f64,
    /// The frame containing `--beat`.
    pub(crate) frame_index: u64,
    /// The document mixer notes (a `stream` source is Rack-only; a `mute` silences the
    /// output), one line per oscillation, for the command to print once per render.
    pub(crate) mix_notes: Vec<String>,
}

/// Which pass a render is in, for [`Progress`] reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressStage {
    /// The WAV pass: one `engine.frame_at` per frame, then the writer.
    Audio,
    /// The MP4 pass: one `frame_at` + one CRT exposure per frame.
    Video,
    /// The single `--out` frame.
    Frame,
}

/// One progress report: the stage, frames done in that stage, and the units the whole
/// render will do (`wav frames + video frames + 1 for --out`; zero-total when nothing was
/// asked for).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub stage: ProgressStage,
    pub done: u64,
    pub total: u64,
}

/// Render `project` end to end: WAV, then MP4, then the PNG at `--beat`.
///
/// `origin` is the file the user named, for the error messages; `subject` is the command,
/// for the two frame-grid wordings that differ. The order of the outputs is deliberate
/// and preserved: the MP4 is finalised before the PNG so a failing encoder cannot leave a
/// "successful" PNG behind, and the PNG comes from a **fresh** simulator — one frame is
/// one exposure, exactly the frame the WAV carries.
pub(crate) fn render(
    project: &Project,
    origin: &Path,
    req: &Request,
    subject: Subject,
) -> Result<Outcome, Fail> {
    render_with(project, origin, req, subject, &mut |_| true)
}

/// [`render`] with a progress hook: after every frame the hook gets a [`Progress`] and
/// returns `false` to stop the render (`Err` with [`Fail::cancelled`]; the caller removes
/// the partial outputs). The CLI passes a hook that never stops.
pub(crate) fn render_with(
    project: &Project,
    origin: &Path,
    req: &Request,
    subject: Subject,
    hook: &mut dyn FnMut(&Progress) -> bool,
) -> Result<Outcome, Fail> {
    // 0. The document's own directory is what its import paths mean (issue #90):
    // `import-svg` reads `assets/logo.svg` against the process CWD, so a project opened
    // from a launcher — or any directory but the one holding the assets — compiled to
    // empty geometry and rendered a blank beat with exit 0. Resolve the node text
    // against the file the user named, on a copy (the caller's `Project` stays as
    // parsed, so `owb project save`-style callers never write absolute paths back), and
    // read every import once: a missing or malformed asset is an error naming the node
    // and the path, not a silently empty frame.
    let mut resolved = project.clone();
    let base = origin.parent().unwrap_or_else(|| Path::new(""));
    prepare_project(&mut resolved, base)
        .map_err(|e| Fail::failed(format!("cannot render {}: {e}", origin.display())))?;
    let project = &resolved;

    // 1. Compile every oscillation once; `n` is the project's one frame budget.
    let mut engine = ProjectEngine::new(project)
        .map_err(|e| Fail::failed(format!("cannot render {}: {e}", origin.display())))?;
    let n = engine.samples_per_frame();
    let mix_notes = engine.mix_notes().to_vec();

    // The project's own frame budget, before the grid and before any scan: a project's
    // `settings.resolution` (or a scan node's `n`) used to reach the renderer unchecked,
    // where the CLI rate flags have been bounded all along (issue #62).
    frame_samples(n, subject)?;

    // The tube profile is the one the first cue plays: a project may hold several
    // profiles, but one render plays through one (the project is the source of truth;
    // there is no --profile here). The tube look is the cue's own (`cue_look_at`); the
    // first cue's look is the fallback.
    let (profile_name, first_look) = project
        .cues
        .first()
        .and_then(|cue| project.oscillation(&cue.oscillation))
        .map(|osc| (osc.profile.clone(), osc.look))
        .ok_or_else(|| {
            Fail::failed(format!(
                "project {:?} has no playable cue (no cues, or a cue naming no oscillation)",
                project.name
            ))
        })?;

    // 2. The frame grid, checked before a single scan.
    let plan = frame_plan(n, req.fs, project.bpm, project.total_beats(), subject)?;
    let frame_index = plan.frame_of(req.beat);

    // 2c. Progress: one unit per frame of every requested pass (WAV, video, then the
    // single `--out` frame). `hook` sees one report per unit and returns `false` to stop.
    let mut progress = Progress {
        stage: ProgressStage::Audio,
        done: 0,
        total: u64::from(req.wav.is_some()) * plan.frames
            + u64::from(req.video.is_some()) * plan.frames
            + u64::from(req.out.is_some()),
    };
    let mut tick = |progress: &mut Progress, stage: ProgressStage| -> Result<(), Fail> {
        progress.stage = stage;
        progress.done += 1;
        if hook(progress) {
            Ok(())
        } else {
            Err(Fail::cancelled())
        }
    };

    // 2b. `--music`: read and convert the bed once, before any output is written — a
    // missing or unreadable file fails cleanly, and the WAV, the MP4 and the PNG all
    // play the same mixed sample stream (the preview draws the post-mix signal). Frame
    // k takes bed samples `k*n .. k*n+n`: the same slice in every loop and in the live
    // mixer, so an offline render and a live run at the same position agree sample for
    // sample. Without `--music` the gains are the shape alone and `mix_into` is a no-op.
    let music = match &req.music {
        Some(request) => Some(
            MusicBed::load(&request.path, req.fs)
                .map_err(|err| Fail::failed(format!("--music {err}")))?,
        ),
        None => None,
    };
    let mix_gains = req
        .music
        .as_ref()
        .map_or(MixGains::SHAPE_ONLY, |request| request.gains);
    let mix_frame = |k: u64, frame: &mut Frame| {
        if let Some(bed) = &music {
            mix_into(&mut frame.xy, bed.frame(k, n), mix_gains);
        }
    };

    // 3. `--wav`: every frame, in order, through the shared 24-bit stereo writer.
    if let Some(wav) = &req.wav {
        total_samples(plan.frames, n, subject)?;
        let mut frames: Vec<Frame> = Vec::with_capacity(plan.frames as usize);
        for k in 0..plan.frames {
            let beat = plan.beat_of(k);
            let mut frame = engine
                .frame_at(beat)
                .map_err(|e| Fail::failed(format!("cannot render frame {k} (beat {beat}): {e}")))?;
            mix_frame(k, &mut frame);
            frames.push(frame);
            tick(&mut progress, ProgressStage::Audio)?;
        }
        write_wav(wav, &frames, req.fs)
            .map_err(|e| Fail::failed(format!("cannot write {}: {e}", wav.display())))?;
    }

    // 4. `--video`: the frames streamed to ffmpeg at `fs / n` fps. One simulator across
    // the clip while the cue's look is unchanged, so the phosphor carries over frame to
    // frame as it does in a live run; a cue with a different look starts a fresh tube
    // (tables rebuilt, phosphor and analog state reset) at its first frame. A one-cue
    // project never switches, which is why `owb osc render` shares this loop verbatim.
    if let Some(video) = &req.video {
        let mut pipe = VideoPipe::spawn(video, req.res, plan.fps(), req.look, PipeSubject::Render)?;
        let mut tube = *cue_look_at(project, plan.beat_of(0), &first_look);
        let mut sim = build_sim(&profile_name, &tube, req.fs, req.res, req.look)?;
        for k in 0..plan.frames {
            let beat = plan.beat_of(k);
            let mut frame = engine
                .frame_at(beat)
                .map_err(|e| Fail::failed(format!("cannot render frame {k} (beat {beat}): {e}")))?;
            mix_frame(k, &mut frame);
            let cue_tube = *cue_look_at(project, beat, &first_look);
            if cue_tube != tube {
                tube = cue_tube;
                sim = build_sim(&profile_name, &tube, req.fs, req.res, req.look)?;
            }
            let image = render_frame(&mut sim, &frame, req.look);
            check_image(&image, req.res, req.look)?;
            pipe.write_frame(&image)?;
            tick(&mut progress, ProgressStage::Video)?;
        }
        pipe.finish()?;
    }

    // 5. `--out`: the frame containing `--beat`, from a fresh simulator — one frame is one
    // exposure, and the PNG is the same frame the WAV carries (no video trails). The PNG
    // is the mixed signal too: the preview draws what the scope draws. The simulator
    // plays through the look of the cue that owns `--beat`.
    if let Some(out) = &req.out {
        let beat = plan.beat_of(frame_index);
        let mut frame = engine.frame_at(beat).map_err(|e| {
            Fail::failed(format!(
                "cannot render frame {frame_index} (beat {beat}): {e}"
            ))
        })?;
        mix_frame(frame_index, &mut frame);
        let tube = cue_look_at(project, beat, &first_look);
        let mut sim = build_sim(&profile_name, tube, req.fs, req.res, req.look)?;
        let image = render_frame(&mut sim, &frame, req.look);
        check_image(&image, req.res, req.look)?;
        let written = match req.look {
            Look::Scope => save_png_rgb(out, req.res, &image),
            Look::Oracle => save_png(out, req.res, &image),
        };
        written.map_err(|e| Fail::failed(format!("cannot write {}: {e}", out.display())))?;
        tick(&mut progress, ProgressStage::Frame)?;
    }

    Ok(Outcome {
        profile: profile_name,
        total_beats: plan.total_beats,
        frames: plan.frames,
        frame_len: n,
        bpm: plan.bpm,
        fps: plan.fps(),
        frame_index,
        mix_notes,
    })
}

/// `owb osc render` / `owb project render` print one summary line and map `Fail` onto the
/// process exit code; the wrapper is the same, only the prefix and the usage text differ.
pub(crate) fn report(
    prefix: &str,
    usage: fn() -> &'static str,
    result: Result<impl std::fmt::Display, Fail>,
) -> ExitCode {
    match result {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(fail) => {
            eprintln!("{prefix}: {}", fail.msg);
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
    use crate::cmd::{osc, project};
    use owb_graph::{Graph, Node};
    use owb_project::{
        parse_osc, to_project_json, Cue, Ease, Oscillation, Transition, TransitionKind,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    /// `\x89PNG\r\n\x1a\n`.
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

    /// The fixture frame budget: 1600 samples per frame at 96 kHz is 60 fps.
    const N: f64 = 1600.0;

    /// The fixture tempo, 2 beats per second.
    const BPM: f64 = 120.0;

    /// Sway, one period every two beats (the `.osc` documented in `docs/project.md` §1).
    const SWAY: &str = r#"{"mode": "sway", "period_beats": 2.0, "amp": 0.10, "phase": 0.0}"#;

    /// A hand-written `.osc`, shaped like the `owb-project` tests' documents:
    /// `text("A") -> fit -> transform -> scan`. `SCAN` is the scan node's sample budget
    /// and `MOTION` the motion object.
    const OSC_TEMPLATE: &str = r#"{
        "format": "owb.osc/1",
        "name": "tiny",
        "profile": "ideal-dc",
        "graph": {
            "nodes": [
                {"id": "txt", "kind": "text", "params": [], "text": "A"},
                {"id": "fit", "kind": "fit", "params": [0.08]},
                {"id": "xform", "kind": "transform", "params": [0.0, 0.0, 0.0, 1.0, 1.0]},
                {"id": "scan", "kind": "scan", "params": [SCAN]}
            ],
            "edges": [
                {"from": [0, 0], "to": [1, 0]},
                {"from": [1, 0], "to": [2, 0]},
                {"from": [2, 0], "to": [3, 0]}
            ]
        },
        "motion": MOTION
    }"#;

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
                base: format!("owb-cli-pipeline-{}-{seq}-{tag}", std::process::id()),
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

        /// A scratch file with `ext` holding `body`.
        fn file(&mut self, ext: &str, body: &str) -> PathBuf {
            let p = self.path(ext);
            std::fs::write(&p, body)
                .unwrap_or_else(|e| panic!("cannot write {}: {e}", p.display()));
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

    /// The hand-written `.osc` with `motion` and a scan budget of `scan_n` samples.
    fn osc_json(motion: &str, scan_n: f64) -> String {
        OSC_TEMPLATE
            .replace("SCAN", &scan_n.to_string())
            .replace("MOTION", motion)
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

    /// A text -> fit -> scan graph, as the `owb-project` tests build them.
    fn graph(text: &str, n: f64) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![n]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));
        g
    }

    /// The same graph with a bare `scan` node: its `n` param defaults to 0, the "take the
    /// budget from the frame context" value, so the project's `settings.resolution` is the
    /// frame length (the shape issue #62 was reported with).
    fn graph_default_scan(text: &str) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let scan = g.add_node(Node::new("scan", "scan"));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));
        g
    }

    fn cue(name: &str, length_beats: f64, transition: Transition) -> Cue {
        Cue {
            oscillation: name.into(),
            scene: None,
            length_beats,
            transition,
        }
    }

    /// Two oscillations (A then B), two 4-beat cues, 120 bpm, n = 1600, no loop.
    fn project(name: &str) -> Project {
        let mut p = Project::new(name);
        p.bpm = BPM;
        p.oscillations = vec![
            Oscillation::new("a", graph("A", N)),
            Oscillation::new("b", graph("B", N)),
        ];
        p.cues = vec![
            cue("a", 4.0, Transition::cut()),
            cue("b", 4.0, Transition::cut()),
        ];
        p
    }

    #[test]
    fn cue_look_at_follows_the_incoming_cue_during_a_transition() {
        // The incoming cue's look owns its transition window - the same cue
        // `ProjectEngine::frame_at` composites at that beat.
        let mut p = project("transition-look");
        let cool = OscLook {
            exposure: 2.0,
            ..OscLook::default()
        };
        let hot = OscLook {
            exposure: 7.0,
            ..OscLook::default()
        };
        p.oscillations[0].look = cool;
        p.oscillations[1].look = hot;
        p.cues[1].transition = Transition {
            kind: TransitionKind::Blend,
            beats: 2.0,
            ease: Ease::Linear,
        };

        assert_eq!(
            cue_look_at(&p, 1.0, &cool),
            &cool,
            "cue a before the transition"
        );
        assert_eq!(
            cue_look_at(&p, 4.0, &hot),
            &hot,
            "the first beat of the transition already belongs to cue b"
        );
        assert_eq!(
            cue_look_at(&p, 5.0, &hot),
            &hot,
            "inside the transition: the incoming cue's look"
        );
        assert_eq!(
            cue_look_at(&p, 6.0, &hot),
            &hot,
            "after the transition: cue b"
        );
    }

    #[test]
    fn issue_33_frame_grid_messages_keep_their_command_wording() {
        // The frame-grid and sample-budget errors are user-visible and were worded per
        // command before the hoist; hoisting the planner must not have merged the strings.
        let osc = frame_plan(800, 96_000.0, BPM, 0.0, Subject::Oscillation)
            .expect_err("a zero-length wrap has nothing to render");
        assert_eq!(osc.code, 1);
        assert_eq!(osc.msg, "--beats 0: there is nothing to render");

        let prj = frame_plan(800, 96_000.0, BPM, 0.0, Subject::Project)
            .expect_err("an empty project has nothing to render");
        assert_eq!(prj.code, 1);
        assert_eq!(
            prj.msg,
            "the project spans 0 beats; there is nothing to render"
        );

        // A span shorter than one frame: same shape, per-command wording. The span has to
        // be small enough that `whole_frames`'s relative snap does not round it up to the
        // one frame it nearly is (`1e-9` beat is already one frame of 1/60 beat).
        let tiny = 1e-12;
        let osc = frame_plan(800, 96_000.0, BPM, tiny, Subject::Oscillation)
            .expect_err("a span shorter than a frame has nothing to render");
        assert!(
            osc.msg
                .starts_with(&format!("{tiny} beats is less than one frame of ")),
            "{}",
            osc.msg
        );
        let prj = frame_plan(800, 96_000.0, BPM, tiny, Subject::Project)
            .expect_err("a span shorter than a frame has nothing to render");
        assert!(
            prj.msg.starts_with(&format!(
                "the project spans {tiny} beats, less than one frame of "
            )),
            "{}",
            prj.msg
        );
        for msg in [osc.msg, prj.msg] {
            assert!(msg.ends_with("beats; there is nothing to render"), "{msg}");
        }

        // The frame ceiling names the thing being rendered: the only difference between
        // the two messages is that noun.
        let osc = frame_plan(800, 1e9, BPM, 4.0, Subject::Oscillation)
            .expect_err("a silly --fs must not reach the renderer");
        let prj = frame_plan(800, 1e9, BPM, 4.0, Subject::Project)
            .expect_err("a silly --fs must not reach the renderer");
        assert_eq!(osc.code, 2);
        assert!(
            osc.msg.starts_with("--fs 1000000000 would render ")
                && osc.msg.ends_with("beats of the oscillation"),
            "{}",
            osc.msg
        );
        assert_eq!(
            prj.msg,
            osc.msg.replace("of the oscillation", "of the project")
        );

        // The in-memory sample ceiling gives per-command advice.
        let osc = total_samples(41_000, 1600, Subject::Oscillation)
            .expect_err("a 41 000-frame WAV is past the memory ceiling");
        assert_eq!(osc.code, 2);
        assert_eq!(
            osc.msg,
            format!(
                "--wav would hold 41000 frames x 1600 samples = 65600000 samples in memory \
                 (limit {MAX_TOTAL_SAMPLES}); render a shorter --beats or a slower --fs"
            )
        );
        let prj = total_samples(41_000, 1600, Subject::Project)
            .expect_err("a 41 000-frame WAV is past the memory ceiling");
        assert_eq!(
            prj.msg,
            format!(
                "--wav would hold 41000 frames x 1600 samples = 65600000 samples in memory \
                 (limit {MAX_TOTAL_SAMPLES}); render a shorter set or split it into projects"
            )
        );

        // An overflowing sample count reads the same for both commands.
        for subject in [Subject::Oscillation, Subject::Project] {
            let fail = total_samples(u64::MAX, 2, subject)
                .expect_err("u64::MAX frames x 2 samples overflows");
            assert_eq!(fail.code, 2);
            assert!(
                fail.msg.ends_with("overflows a u64 sample count"),
                "{}",
                fail.msg
            );
        }
    }

    #[test]
    fn issue_33_osc_project_render_equivalent() {
        // Issue #33: the same oscillation must render byte-identically whether it goes in
        // as a `.osc` (which `owb osc render` wraps in a one-cue project) or as a one-cue
        // `.owb` through `owb project render`. Both commands drive one pipeline, so the
        // WAV and the PNG must match to the byte.
        let mut scratch = Scratch::new("equiv");
        let body = osc_json(SWAY, N);
        let osc_path = scratch.file("osc", &body);

        // The same oscillation wrapped exactly as `one_cue_project` wraps it, written out
        // as a `.owb` so the project command reads a real file.
        let osc = parse_osc(&body).expect("the fixture parses");
        let mut one_cue = Project::new(osc.name.clone());
        one_cue.bpm = BPM;
        one_cue.oscillations = vec![osc.clone()];
        one_cue.cues = vec![cue(&osc.name, 4.0, Transition::cut())];
        let json = to_project_json(&one_cue).expect("the one-cue wrap serialises");
        let project_path = scratch.file("owb", &json);

        let osc_wav = scratch.path("wav");
        let osc_png = scratch.path("png");
        let prj_wav = scratch.path("wav");
        let prj_png = scratch.path("png");

        assert_exit(
            osc::run(&args(&[
                "render",
                osc_path.to_str().unwrap(),
                "--beats",
                "4",
                "--bpm",
                "120",
                "--fs",
                "96000",
                "--res",
                "128",
                "--look",
                "scope",
                "--wav",
                osc_wav.to_str().unwrap(),
                "--out",
                osc_png.to_str().unwrap(),
            ])),
            0,
        );
        assert_exit(
            project::run(&args(&[
                "render",
                project_path.to_str().unwrap(),
                "--bpm",
                "120",
                "--fs",
                "96000",
                "--res",
                "128",
                "--look",
                "scope",
                "--wav",
                prj_wav.to_str().unwrap(),
                "--out",
                prj_png.to_str().unwrap(),
            ])),
            0,
        );

        let osc_wav_bytes = std::fs::read(&osc_wav).expect("read the osc WAV");
        let prj_wav_bytes = std::fs::read(&prj_wav).expect("read the project WAV");
        assert!(
            osc_wav_bytes.len() > 1_000,
            "the WAV must carry the frames, got {} bytes",
            osc_wav_bytes.len()
        );
        assert_eq!(
            osc_wav_bytes, prj_wav_bytes,
            "the .osc and the one-cue .owb must write byte-identical WAVs"
        );
        assert_eq!(
            read_png(&osc_png),
            read_png(&prj_png),
            "the .osc and the one-cue .owb must write byte-identical PNGs"
        );
    }

    #[test]
    fn issue_62_project_resolution_past_the_frame_sample_limit_is_a_usage_error() {
        // The project carries its own samples per frame — `settings.resolution`, or a scan
        // node's `n` — and unlike `--fps` nothing checked it: a resolution of 1e8 rendered
        // one frame of 1e8 samples (~800 MB, ~50 s) from an `--out`-only render, and 1e9
        // never finished. It has to be the usage error the CLI rates have always raised.
        let mut scratch = Scratch::new("issue62");
        let mut p = Project::new("big");
        p.bpm = BPM;
        p.settings.resolution = 100_000_000;
        p.oscillations = vec![Oscillation::new("a", graph_default_scan("A"))];
        p.cues = vec![cue("a", 4.0, Transition::cut())];
        let json = to_project_json(&p).expect("the fixture project serialises");
        let path = scratch.file("owb", &json);
        let png = scratch.path("png");

        assert_exit(
            project::run(&args(&[
                "render",
                path.to_str().unwrap(),
                "--out",
                png.to_str().unwrap(),
                "--res",
                "16",
            ])),
            2,
        );
        assert!(
            !png.exists(),
            "a refused render must not write a PNG (no frame was allocated)"
        );

        // The refusal names the limit and where the frame length comes from...
        let fail = frame_samples(100_000_000, Subject::Project).expect_err("1e8 is past 2^22");
        assert_eq!(fail.code, 2);
        assert_eq!(
            fail.msg,
            format!(
                "the project renders frames of 100000000 samples (limit {MAX_FRAME_SAMPLES}); \
                 settings.resolution (or a scan node's `n`) sets the frame length; lower it"
            )
        );
        // ...and the ceiling itself is still allowed, on both subjects.
        assert!(frame_samples(MAX_FRAME_SAMPLES, Subject::Project).is_ok());
        assert!(frame_samples(MAX_FRAME_SAMPLES, Subject::Oscillation).is_ok());
        let over = frame_samples(MAX_FRAME_SAMPLES + 1, Subject::Oscillation)
            .expect_err("one sample over the ceiling is over it");
        assert_eq!(over.code, 2);
        assert!(
            over.msg
                .starts_with("the oscillation renders frames of 4194305 samples (limit "),
            "{}",
            over.msg
        );
    }

    #[test]
    fn issue_53_even_raster_refusal_is_worded_per_command() {
        // Issue #53 moved `render`/`sim` onto `pipeline::VideoPipe`; the one string that
        // ever differed is the even-raster refusal, so it switches on `PipeSubject` and
        // both wordings stay byte-identical to the copies they replaced.
        let odd = Path::new("/nonexistent/owb-cli-issue-53.mp4");
        let sim = VideoPipe::spawn(odd, 3, 60.0, Look::Scope, PipeSubject::Simulator)
            .err()
            .expect("an odd raster cannot be encoded");
        assert_eq!(sim.code, 1);
        assert_eq!(
            sim.msg,
            "video export needs an even raster, the simulator renders 3x3"
        );
        let render = VideoPipe::spawn(odd, 3, 60.0, Look::Scope, PipeSubject::Render)
            .err()
            .expect("an odd raster cannot be encoded");
        assert_eq!(render.code, 1);
        assert_eq!(
            render.msg,
            "video export needs an even raster, this render would use 3x3"
        );
    }

    /// ffmpeg on PATH? The video test skips when the encoder is not installed.
    fn ffmpeg_available() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    #[test]
    fn issue_53_one_video_pipe_encodes_the_same_clip_for_both_subjects() {
        // The pipe `owb render` / `owb sim` now share with `owb osc render` /
        // `owb project render`: the subject only picks the refusal wording, so two pipes
        // fed the same rasters must write byte-identical MP4s.
        if !ffmpeg_available() {
            eprintln!("skipping issue_53_one_video_pipe_encodes_the_same_clip_for_both_subjects: no ffmpeg");
            return;
        }
        let mut scratch = Scratch::new("issue53-pipe");
        for look in [Look::Scope, Look::Oracle] {
            let sim_path = scratch.path("mp4");
            let render_path = scratch.path("mp4");
            // Two 4x4 frames per clip, in the look's own pixel format.
            let frames: Vec<Vec<u8>> = (0..2u8)
                .map(|k| {
                    let mut img = vec![0u8; look.frame_bytes(4)];
                    for (i, px) in img.iter_mut().enumerate() {
                        *px = (i as u8).wrapping_mul(3).wrapping_add(k * 17);
                    }
                    img
                })
                .collect();

            for (path, subject) in [
                (&sim_path, PipeSubject::Simulator),
                (&render_path, PipeSubject::Render),
            ] {
                let mut pipe =
                    VideoPipe::spawn(path, 4, 60.0, look, subject).expect("spawn ffmpeg");
                for img in &frames {
                    pipe.write_frame(img).expect("write the frame");
                }
                pipe.finish().expect("finish the clip");
            }

            let a = std::fs::read(&sim_path).expect("read the simulator-worded MP4");
            let b = std::fs::read(&render_path).expect("read the render-worded MP4");
            assert!(a.len() > 100, "the MP4 must carry encoded frames");
            assert_eq!(a, b, "the pipe must not depend on the subject ({look:?})");
        }
    }

    /// ffprobe on PATH? The colour-tag test skips when it is absent (Windows CI has
    /// neither ffmpeg nor ffprobe).
    fn ffprobe_available() -> bool {
        std::process::Command::new("ffprobe")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Two encodes of the same frames through the pipe are byte-identical and carry no
    /// encoder/version metadata (issue #46: `-fflags +bitexact`, `-map_metadata -1`,
    /// fixed `-threads`).
    #[test]
    fn issue_46_video_export_is_byte_reproducible() {
        if !ffmpeg_available() {
            eprintln!("skipping issue_46_video_export_is_byte_reproducible: no ffmpeg");
            return;
        }
        let mut scratch = Scratch::new("issue46-repro");
        for look in [Look::Scope, Look::Oracle] {
            let frames: Vec<Vec<u8>> = (0..3u8)
                .map(|k| {
                    let mut img = vec![0u8; look.frame_bytes(16)];
                    for (i, px) in img.iter_mut().enumerate() {
                        *px = (i as u8).wrapping_mul(5).wrapping_add(k * 29);
                    }
                    img
                })
                .collect();
            let mut encoded = Vec::new();
            for _ in 0..2 {
                let path = scratch.path("mp4");
                let mut pipe = VideoPipe::spawn(&path, 16, 60.0, look, PipeSubject::Render)
                    .expect("spawn ffmpeg");
                for img in &frames {
                    pipe.write_frame(img).expect("write the frame");
                }
                pipe.finish().expect("finish the clip");
                encoded.push(std::fs::read(&path).expect("read the MP4"));
            }
            let (a, b) = (&encoded[0], &encoded[1]);
            assert!(
                a.len() > 100,
                "the MP4 must carry encoded frames ({look:?})"
            );
            assert_eq!(
                a, b,
                "two encodes of the same frames must be byte-identical ({look:?})"
            );
            assert!(
                !a.windows(4).any(|w| w == b"Lavf"),
                "the MP4 must not carry the encoder version string ({look:?})"
            );
        }
    }

    /// `ffprobe` reads bt709 / tv on the exported MP4 for both looks (issue #46): before
    /// the fix every colour field probed `unknown`.
    #[test]
    fn issue_46_video_export_tags_bt709() {
        if !ffmpeg_available() || !ffprobe_available() {
            eprintln!("skipping issue_46_video_export_tags_bt709: no ffmpeg/ffprobe");
            return;
        }
        let mut scratch = Scratch::new("issue46-tags");
        for look in [Look::Scope, Look::Oracle] {
            let path = scratch.path("mp4");
            let mut pipe =
                VideoPipe::spawn(&path, 16, 60.0, look, PipeSubject::Render).expect("spawn ffmpeg");
            for k in 0..2u8 {
                let mut img = vec![0u8; look.frame_bytes(16)];
                for (i, px) in img.iter_mut().enumerate() {
                    *px = (i as u8).wrapping_mul(7).wrapping_add(k * 31);
                }
                pipe.write_frame(&img).expect("write the frame");
            }
            pipe.finish().expect("finish the clip");
            let out = std::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=color_space,color_primaries,color_transfer,color_range",
                    "-of",
                    "default=nw=1",
                ])
                .arg(&path)
                .output()
                .expect("run ffprobe");
            assert!(out.status.success(), "ffprobe failed on the {look:?} MP4");
            let text = String::from_utf8_lossy(&out.stdout);
            for want in [
                "color_space=bt709",
                "color_primaries=bt709",
                "color_transfer=bt709",
                "color_range=tv",
            ] {
                assert!(
                    text.lines().any(|line| line.trim() == want),
                    "the {look:?} MP4 must tag {want}; ffprobe said:\n{text}"
                );
            }
        }
    }

    // ---- import paths follow the document (issue #90) --------------------------------------

    /// A directory of its own under the system temp dir, with its `assets/`, removed when
    /// the guard drops: the "project opened from somewhere else" fixture of issue #90.
    struct DocDir {
        path: PathBuf,
    }

    impl DocDir {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "owb-cli-issue90-{}-{seq}-{tag}",
                std::process::id()
            ));
            std::fs::create_dir_all(path.join("assets")).expect("create the scratch directory");
            Self { path }
        }

        fn write(&self, rel: &str, body: &str) -> PathBuf {
            let file = self.path.join(rel);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent).expect("create the asset directory");
            }
            std::fs::write(&file, body).expect("write the scratch file");
            file
        }
    }

    impl Drop for DocDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// A real SVG (one stroked rect, one path): the badge of the issue, with geometry.
    const LOGO: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
  <rect x="10" y="10" width="80" height="80" fill="none" stroke="black" stroke-width="2"/>
  <path d="M10 90 L90 10" fill="none" stroke="black"/>
</svg>
"#;

    /// A one-cue project whose source is `import-svg` on `path`: `import-svg -> fit -> scan`,
    /// 4 beats at 120 bpm, 800 samples per frame.
    fn import_project(name: &str, path: &str) -> String {
        // A temp path on Windows carries backslashes; embed it as a JSON string literal
        // (`\U…` would otherwise be an invalid escape and the fixture would not parse —
        // this test failed on the windows CI job before the escaping).
        let path_json = format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""));
        format!(
            r#"{{
            "format": "owb.project/1",
            "name": "{name}",
            "bpm": 120.0,
            "oscillations": [
                {{ "name": "badge", "graph": {{
                    "nodes": [
                        {{"id": "logo", "kind": "import-svg", "params": [], "text": {path_json}}},
                        {{"id": "fit", "kind": "fit", "params": [0.08]}},
                        {{"id": "scan", "kind": "scan", "params": [800]}}
                    ],
                    "edges": [{{"from": [0, 0], "to": [1, 0]}}, {{"from": [1, 0], "to": [2, 0]}}] }} }}
            ],
            "cues": [ {{ "oscillation": "badge", "length_beats": 4.0,
                         "transition": {{ "kind": "cut" }} }} ]
        }}"#
        )
    }

    #[test]
    fn issue_90_project_render_resolves_relative_imports_against_the_document() {
        // `assets/logo.svg` is relative to the `.owb`. The importers read `Node::text`
        // against the process CWD — which here is the crate root, with no `assets/` — so
        // before the fix this rendered a blank frame and exited 0 (the invisible badge of
        // issue #90). It must now render the document's asset.
        let dir = DocDir::new("relative");
        dir.write("assets/logo.svg", LOGO);
        let relative = dir.write(
            "showcase.owb",
            &import_project("relative", "assets/logo.svg"),
        );

        // The same project with an absolute import path: the frame of record. Both renders
        // go through `owb project render`, so the only difference is the spelling of the
        // path — and the frames must be identical, byte for byte.
        let absolute = dir.write(
            "showcase-abs.owb",
            &import_project(
                "absolute",
                &dir.path.join("assets/logo.svg").to_string_lossy(),
            ),
        );

        let mut scratch = Scratch::new("issue90-frames");
        let relative_png = scratch.path("png");
        let absolute_png = scratch.path("png");
        for (input, out) in [(&relative, &relative_png), (&absolute, &absolute_png)] {
            assert_exit(
                project::run(&args(&[
                    "render",
                    input.to_str().unwrap(),
                    "--beat",
                    "1",
                    "--res",
                    "128",
                    "--out",
                    out.to_str().unwrap(),
                ])),
                0,
            );
        }
        let relative_png = read_png(&relative_png);
        let absolute_png = read_png(&absolute_png);
        assert_eq!(
            relative_png, absolute_png,
            "the relative copy must render the same frame as the absolute one, from any CWD"
        );
    }

    #[test]
    fn issue_90_missing_import_fails_naming_the_node_and_the_path() {
        // No `assets/logo.svg`: the render must fail, naming the node and the path, instead
        // of writing a blank frame and exiting 0.
        let dir = DocDir::new("missing");
        let doc = dir.write(
            "showcase.owb",
            &import_project("missing", "assets/logo.svg"),
        );
        let text = std::fs::read_to_string(&doc).expect("read the project back");
        let project = owb_project::parse_project(&text).expect("the fixture parses");
        let mut scratch = Scratch::new("issue90-missing");
        let out = scratch.path("png");
        let request = Request {
            wav: None,
            out: Some(out.clone()),
            video: None,
            beat: 1.0,
            fs: 96_000.0,
            res: 128,
            look: Look::Scope,
            music: None,
        };

        let fail = render(&project, &doc, &request, Subject::Project)
            .expect_err("a missing asset must not render");
        assert_eq!(fail.code, 1);
        assert!(
            fail.msg
                .starts_with(&format!("cannot render {}: ", doc.display())),
            "{}",
            fail.msg
        );
        for needle in [
            "oscillation \"badge\"",
            "import node \"logo\"",
            "import-svg: cannot read",
            "assets/logo.svg",
        ] {
            assert!(
                fail.msg.contains(needle),
                "missing {needle:?} in {}",
                fail.msg
            );
        }
        assert!(!out.exists(), "no PNG may be written for a failed render");

        // The command maps that onto exit 1 (and prints the same message on stderr).
        assert_exit(
            project::run(&args(&[
                "render",
                doc.to_str().unwrap(),
                "--beat",
                "1",
                "--res",
                "128",
                "--out",
                out.to_str().unwrap(),
            ])),
            1,
        );
        assert!(!out.exists(), "the failing command writes nothing");
    }
}
