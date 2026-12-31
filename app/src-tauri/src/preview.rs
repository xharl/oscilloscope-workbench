//! The live preview transport: one paced Rust thread renders the visible surface
//! through the engine worker and pushes frames to the webview over a Tauri
//! [`Channel`] as `InvokeResponseBody::Raw` payloads.
//!
//! # Payload
//!
//! `[u32 LE header_len][header JSON, UTF-8][RGBA8 pixels]` — the header is the small
//! [`FrameHeader`] (surface, frame index, beat, achieved fps, rasters, byte count,
//! mixer echo, CC echo list, render timings); the pixels are RGBA8 with `a = 255`, so
//! the front end wraps the buffer in an `ImageData` view and never runs a pixel loop.
//! `render_raw` / `project_render` keep their RGB8 payloads unchanged for export and
//! tests.
//!
//! # Loop
//!
//! [`PreviewHandle`] owns at most one thread (`owb-preview`). A snapshot
//! ([`PreviewRequest`]) is replaced by `preview_update`; the thread samples the newest
//! snapshot at the start of each frame. While the snapshot is playing it ticks on one
//! deadline grid at the snapshot's fps — sleep to the next deadline, and an overrun
//! drops the missed ticks instead of catching up (`next_deadline`). While paused it
//! renders one frame on demand when an update arrives. While playing up to
//! [`PLAY_WINDOW`] frames may be in flight so a slow ack round trip is off the cadence
//! critical path; a paused exact frame waits for the window to drain and is sent alone
//! (one frame in flight). The front end acknowledges each frame by its header `frame`
//! with `preview_ack`, and a timed-out acknowledgement is treated as a dropped frame so
//! a lost ack can never wedge the preview. Audio and live playback threads are never touched
//! by this module; rendering goes through the one engine worker queue like every other
//! document command.
//!
//! # Frames
//!
//! Both surfaces reuse the engine's existing render paths — [`Engine::render_frame`]
//! (lean, preview) for the Rack and [`Engine::project_frame_image`] for a `.owb`
//! document — so the CRT composite, the `CrtTables` cache, the simulator state and
//! the project tube are the same ones `render_raw`, `project_render` and the export
//! use. The thread only converts the RGB8 frame (or the oracle look's grayscale PNG)
//! to RGBA8, fills the header, encodes and sends.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::State;

use owb_core::frame::Frame;
use owb_dsp::mix::{rack_gains, FaderLaw};
use owb_project::{FrameBlock, FrameBus};
use owb_sim::{CrtLook, CrtTables, ScopeProfile};

use crate::video_out::VideoOutHandle;
use crate::{downsample_energy, Engine, Job, ProjectRenderRequest, RenderRequest};

/// Header schema version.
pub const HEADER_VERSION: u8 = 1;
/// Target cadence when a snapshot does not carry a usable fps.
const DEFAULT_FPS: f64 = 60.0;
/// Highest cadence the loop will pace at.
const MAX_FPS: f64 = 240.0;
/// Longest the thread will hold a sent frame against its acknowledgement before it
/// treats the frame as dropped and allows the next send.
const ACK_TIMEOUT: Duration = Duration::from_millis(750);
/// Frames the transport may have in flight at once while the snapshot plays (issue
/// #50): the ack round trip is then off the `1/(render + transport + ack)` critical
/// path. Paused exact frames are still sent one at a time, after the window drains.
pub const PLAY_WINDOW: usize = 3;
/// Upper bound of one condvar wait slice (keeps the stop flag responsive).
const MAX_WAIT: Duration = Duration::from_millis(250);
/// Cool-down before a halted loop (a failed preview job) retries on its own, so one
/// transient failure cannot freeze the preview until the next snapshot edit.
const HALT_RETRY: Duration = Duration::from_millis(1000);

// ---------------------------------------------------------------------------
// Wire types

/// Which surface a preview request renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewSurface {
    Rack,
    Project,
}

impl PreviewSurface {
    pub fn name(self) -> &'static str {
        match self {
            PreviewSurface::Rack => "rack",
            PreviewSurface::Project => "project",
        }
    }
}

/// The current preview snapshot: everything the preview thread needs for one frame.
///
/// The surface-specific requests are the existing command request structs — a Rack
/// snapshot carries a [`RenderRequest`] (its graph, frame, motion fields, look
/// overrides and fast-seek flag), a project snapshot carries the open document path
/// plus a [`ProjectRenderRequest`] (beat, look overrides, music mix). `previewRes` /
/// `simRes` are authoritative over the nested request's rasters: the thread copies
/// them into the request it hands the engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewRequest {
    pub surface: PreviewSurface,
    /// Target cadence, frames per second.
    #[serde(default = "default_fps")]
    pub fps: f64,
    /// `true` while the transport plays: the thread advances the frame / beat and
    /// ticks at `fps`. `false`: one frame per snapshot update, on demand.
    #[serde(default)]
    pub playing: bool,
    /// Transport loop for the Rack surface: `true` (the default, and what an older
    /// payload means) wraps the frame counter at `loopFrames`; `false` stops after the
    /// last frame (`LOOP` off). The project surface carries its loop in the document.
    #[serde(default = "default_true")]
    pub loop_play: bool,
    /// The Stage view is on screen: route this frame to the Stage video output too
    /// (NDI behind the app's `ndi` feature, issue #28). `false` (the default, and what
    /// an older payload means) leaves the transport exactly as it was.
    #[serde(default)]
    pub stage: bool,
    /// Composite raster of the preview frame.
    #[serde(default = "default_res")]
    pub preview_res: u32,
    /// Simulator raster (beam and analog state).
    #[serde(default = "default_res")]
    pub sim_res: u32,
    /// Registry-backed parameter values; the mixer echo (`gains` / `mute`) is derived
    /// from these (`mix.gain_a`, `mix.gain_b`, `mix.xfade`, `mix.law`).
    #[serde(default)]
    pub values: BTreeMap<String, f64>,
    /// Channel B (the music source) is present in the mixer.
    #[serde(default)]
    pub has_b: bool,
    /// Mixer mute: all four gains echo as zero.
    #[serde(default)]
    pub mute: bool,
    /// Draw the audio thread's published post-mix block instead of evaluating the graph
    /// or the document (issue #36). Rack: the play thread's newest block; Project: the
    /// live show's. The block is read latest-wins from the surface's `FrameBus`; a tick
    /// with no new block sends nothing.
    #[serde(default)]
    pub live_frames: bool,
    /// The Rack request (`surface == rack`).
    #[serde(default)]
    pub rack: Option<RenderRequest>,
    /// The `.owb` document path (`surface == project`).
    #[serde(default)]
    pub path: Option<String>,
    /// The project request (`surface == project`).
    #[serde(default)]
    pub project: Option<ProjectRenderRequest>,
}

fn default_fps() -> f64 {
    DEFAULT_FPS
}

fn default_true() -> bool {
    true
}

fn default_res() -> u32 {
    512
}

/// One controller echo entry in the frame header (`cc`): the parameter id and its
/// latest value. Empty until the CC path fills it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CcEcho {
    pub id: String,
    pub value: f64,
}

/// The JSON header of one preview frame.
///
/// Fields after `cc` are additive telemetry for the front end's status readouts and
/// the profile JSONL; the wire contract fields above them keep their names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameHeader {
    pub v: u8,
    pub surface: PreviewSurface,
    pub frame: u32,
    pub beat: f64,
    /// Achieved send cadence over the last second (`0` until measured).
    pub fps: f64,
    pub sim_res: u32,
    pub preview_res: u32,
    pub image_bytes: u32,
    /// `[shape_x, shape_y, music_l, music_r]`.
    pub gains: [f64; 4],
    pub mute: bool,
    #[serde(default)]
    pub cc: Vec<CcEcho>,
    /// `true` when the thread is still ticking this snapshot after the frame.
    #[serde(default)]
    pub playing: bool,
    /// Backend timings, ms.
    #[serde(default)]
    pub total_ms: f64,
    #[serde(default)]
    pub eval_ms: f64,
    #[serde(default)]
    pub crt_ms: f64,
    #[serde(default)]
    pub advance_ms: f64,
    /// Samples per frame and scanner rate behind the frame.
    #[serde(default)]
    pub frame_n: u32,
    #[serde(default)]
    pub scope_fps: f64,
    /// Timeline echo for the project readouts (beats, tempo, loop); zero/`false`
    /// defaults for a Rack frame.
    #[serde(default)]
    pub total_beats: f64,
    #[serde(default)]
    pub bpm: f64,
    #[serde(default)]
    pub looping: bool,
    /// Wall-clock epoch milliseconds when the thread stamped this header (before the
    /// encode and the channel send); the webview subtracts it from its own clock for
    /// the send→receive transport readout (issue #50). `0` from an older sender.
    #[serde(default)]
    pub sent_at_ms: f64,
}

/// One rendered frame handed from the engine worker to the preview thread.
pub struct PreviewFrame {
    /// RGB8 pixels (`rgb == true`) or the oracle look's PNG bytes.
    pub bytes: Vec<u8>,
    pub rgb: bool,
    pub width: u32,
    pub height: u32,
    pub frame_index: u64,
    pub frame_n: u32,
    pub stream_fs: f64,
    pub scope_fps: f64,
    pub total_ms: f64,
    pub eval_ms: f64,
    pub crt_ms: f64,
    pub advance_ms: f64,
    pub sim_res: u32,
    pub beat: f64,
    pub bpm: f64,
    pub total_beats: f64,
    pub looping: bool,
    /// Document mixer gains the frame carries (`[shape_x, shape_y, music_l, music_r]`),
    /// when the surface knows them (a `.owb` frame through the document mixer); `None`
    /// lets the header fall back to the snapshot-derived echo.
    pub gains: Option<[f32; 4]>,
}

/// One preview render job for the engine worker.
pub enum PreviewJob {
    Rack(RenderRequest),
    /// The Rack play thread's published post-mix block (issue #36): deposit the block's
    /// `xy` in the Rack's own tube through the preview look instead of evaluating the
    /// graph. The block carries the frame index, the gains echo and the beat.
    RackLive {
        req: RenderRequest,
        block: FrameBlock,
    },
    Project {
        path: String,
        req: ProjectRenderRequest,
    },
    /// The live show's published post-mix block (issue #36): deposit the block's `xy`
    /// in the document's own tube instead of evaluating the document at `beat` and
    /// reading the bed a second time.
    ProjectLive {
        path: String,
        req: ProjectRenderRequest,
        block: FrameBlock,
    },
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested below)

/// Encode one frame: `[u32 LE header_len][header JSON][pixels]`.
pub fn encode_frame(header: &FrameHeader, pixels: &[u8]) -> Result<Vec<u8>, String> {
    let json = serde_json::to_vec(header).map_err(|e| format!("preview header JSON: {e}"))?;
    let len = u32::try_from(json.len())
        .map_err(|_| "preview header exceeds the 4-byte length prefix".to_string())?;
    let mut out = Vec::with_capacity(4 + json.len() + pixels.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&json);
    out.extend_from_slice(pixels);
    Ok(out)
}

/// Decode a frame payload back into its header and pixel slice.
pub fn decode_frame(bytes: &[u8]) -> Result<(FrameHeader, &[u8]), String> {
    if bytes.len() < 4 {
        return Err("preview frame shorter than its 4-byte header length".to_string());
    }
    let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let end = 4usize
        .checked_add(len)
        .ok_or_else(|| "preview header length overflows".to_string())?;
    if bytes.len() < end {
        return Err(format!(
            "preview header length {len} runs past the {} byte payload",
            bytes.len()
        ));
    }
    let header: FrameHeader =
        serde_json::from_slice(&bytes[4..end]).map_err(|e| format!("preview header JSON: {e}"))?;
    let pixels = &bytes[end..];
    if pixels.len() != header.image_bytes as usize {
        return Err(format!(
            "preview payload carries {} pixel bytes, header says {}",
            pixels.len(),
            header.image_bytes
        ));
    }
    Ok((header, pixels))
}

/// Convert an RGB8 buffer to RGBA8 (`a = 255`) into `out`, reusing its allocation (the
/// preview thread converts one frame per tick, so a fresh buffer per frame was pure
/// churn). A trailing partial pixel is ignored.
pub fn rgb8_to_rgba8_into(rgb: &[u8], out: &mut Vec<u8>) {
    let px = rgb.len() / 3;
    out.clear();
    out.resize(px * 4, 255);
    for (i, chunk) in rgb.chunks_exact(3).enumerate() {
        let o = i * 4;
        out[o] = chunk[0];
        out[o + 1] = chunk[1];
        out[o + 2] = chunk[2];
    }
}

/// Convert an RGB8 buffer to RGBA8 (`a = 255`). A trailing partial pixel is ignored.
pub fn rgb8_to_rgba8(rgb: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    rgb8_to_rgba8_into(rgb, &mut out);
    out
}

/// Decode a PNG (any 8-bit colour type `encode_png_rgb` / `encode_png_gray` emit) into
/// RGBA8. Used for the oracle look, whose engine frame is a grayscale PNG.
pub fn png_to_rgba(bytes: &[u8]) -> Result<(u32, Vec<u8>), String> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("preview PNG header: {e}"))?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("preview PNG frame: {e}"))?;
    let src = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(src.len() * 4);
            for &g in src {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(src.len() * 2);
            for px in src.chunks_exact(2) {
                let g = px[0];
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::Rgb => rgb8_to_rgba8(src),
        png::ColorType::Rgba => src.to_vec(),
        png::ColorType::Indexed => {
            return Err("preview PNG: indexed colour is not a frame raster".to_string())
        }
    };
    Ok((info.width, rgba))
}

/// The next tick deadline on a fixed grid: never earlier than `deadline`, and when
/// `now` is already past it, the next grid point strictly after `now` (every missed
/// tick is dropped, never accumulated).
pub fn next_deadline(deadline: Instant, now: Instant, period: Duration) -> Instant {
    if period.is_zero() {
        return now;
    }
    if now < deadline {
        return deadline;
    }
    let period_ns = period.as_nanos().max(1);
    let behind_ns = now.duration_since(deadline).as_nanos();
    let ticks = behind_ns / period_ns + 1;
    let add = period_ns.saturating_mul(ticks);
    deadline + Duration::from_nanos(add.min(u64::MAX as u128) as u64)
}

/// The sent-but-unacknowledged preview frames (frame id, send time), oldest first.
///
/// While the transport plays up to [`PLAY_WINDOW`] frames may be in flight so the ack
/// round trip is off the cadence critical path (#50); while paused the window must be
/// empty before the next exact frame is sent, so paused output stays one frame at a
/// time and an older playing frame can never land after the exact one.
#[derive(Debug, Default)]
pub struct FlightWindow {
    sent: VecDeque<(u32, Instant)>,
}

impl FlightWindow {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.sent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sent.is_empty()
    }

    /// Record a frame sent at `at`.
    pub fn push(&mut self, frame: u32, at: Instant) {
        self.sent.push_back((frame, at));
    }

    /// Drop frame `frame` because its ack landed; returns `true` when it was in flight.
    /// The oldest matching entry goes first — consecutive frames can share an id when a
    /// one-frame loop wraps the frame counter.
    pub fn ack(&mut self, frame: u32) -> bool {
        match self.sent.iter().position(|(id, _)| *id == frame) {
            Some(pos) => {
                self.sent.remove(pos);
                true
            }
            None => false,
        }
    }

    /// Drop every entry whose ack has waited `timeout` or longer (a lost ack never wedges
    /// the preview); returns how many were dropped.
    pub fn expire(&mut self, now: Instant, timeout: Duration) -> usize {
        let before = self.sent.len();
        self.sent
            .retain(|(_, at)| now.saturating_duration_since(*at) < timeout);
        before - self.sent.len()
    }

    /// Whether the transport may send another frame in this state: while playing up to
    /// [`PLAY_WINDOW`] in flight, while paused only when the window is empty (the exact
    /// frame is sent alone).
    pub fn admits(&self, playing: bool) -> bool {
        if playing {
            self.sent.len() < PLAY_WINDOW
        } else {
            self.sent.is_empty()
        }
    }
}

/// Wall-clock epoch milliseconds for the header's `sentAtMs` stamp (`0` when the system
/// clock predates the Unix epoch).
fn epoch_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

/// Sliding-window send-rate meter behind the header's `fps`.
pub struct FpsMeter {
    window: Duration,
    samples: VecDeque<Duration>,
}

impl FpsMeter {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            samples: VecDeque::new(),
        }
    }

    /// Record a send at `now` (time since the meter started).
    pub fn record(&mut self, now: Duration) {
        self.samples.push_back(now);
        while self.samples.len() > 1 {
            let first = match self.samples.front() {
                Some(first) => *first,
                None => break,
            };
            if now.saturating_sub(first) > self.window {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    /// Achieved frames per second over the window; `0` until two sends are measured.
    pub fn fps(&self) -> f64 {
        if self.samples.len() < 2 {
            return 0.0;
        }
        let first = match self.samples.front() {
            Some(first) => *first,
            None => return 0.0,
        };
        let last = match self.samples.back() {
            Some(last) => *last,
            None => return 0.0,
        };
        let span = last.saturating_sub(first).as_secs_f64();
        if span <= 0.0 {
            0.0
        } else {
            (self.samples.len() - 1) as f64 / span
        }
    }
}

/// Clamp a snapshot's fps into the pacing range and return its period.
pub fn target_period(fps: f64) -> Duration {
    let fps = if fps.is_finite() && fps >= 1.0 {
        fps.min(MAX_FPS)
    } else {
        DEFAULT_FPS
    };
    Duration::from_secs_f64(1.0 / fps)
}

/// The mixer echo (`gains`, `mute`) for a Rack snapshot from the registry values.
pub fn mix_echo(values: &BTreeMap<String, f64>, has_b: bool, mute: bool) -> [f64; 4] {
    let value = |id: &str, default: f64| -> f64 {
        values
            .get(id)
            .copied()
            .filter(|v| v.is_finite())
            .unwrap_or(default)
    };
    let db_a = value("mix.gain_a", 0.0) as f32;
    let db_b = value("mix.gain_b", 0.0) as f32;
    let x = value("mix.xfade", 0.0) as f32;
    let law_index = value("mix.law", 2.0).round().clamp(0.0, 2.0) as usize;
    let law = match law_index {
        0 => FaderLaw::Linear,
        1 => FaderLaw::EqualPower,
        _ => FaderLaw::Smooth,
    };
    let gains = rack_gains(db_a, db_b, x, law, has_b, mute);
    [
        f64::from(gains.shape[0]),
        f64::from(gains.shape[1]),
        f64::from(gains.music[0]),
        f64::from(gains.music[1]),
    ]
}

/// The gains a snapshot's frames actually carry: the Rack mixer echo from the
/// registry values, or the project request's explicit mix pair when it renders a
/// music bed.
fn header_gains(snap: &PreviewRequest) -> [f64; 4] {
    if snap.surface == PreviewSurface::Project {
        let music = snap
            .project
            .as_ref()
            .filter(|project| project.music.is_some());
        if let Some(project) = music {
            let shape = project.mix_shape.unwrap_or([1.0, 1.0]);
            let music = project.mix_music.unwrap_or([0.0, 0.0]);
            return if snap.mute {
                [0.0, 0.0, 0.0, 0.0]
            } else {
                [
                    f64::from(shape[0]),
                    f64::from(shape[1]),
                    f64::from(music[0]),
                    f64::from(music[1]),
                ]
            };
        }
        return if snap.mute {
            [0.0, 0.0, 0.0, 0.0]
        } else {
            [1.0, 1.0, 0.0, 0.0]
        };
    }
    mix_echo(&snap.values, snap.has_b, snap.mute)
}

/// Advance a project beat by `dt` at the document's tempo: wrap when looping, clamp
/// at the end (and report `ended`) when not.
fn advance_beat(beat: f64, dt: Duration, clock: (f64, f64, bool)) -> (f64, bool) {
    let (bpm, total, looping) = clock;
    let bpm = if bpm.is_finite() && bpm > 0.0 {
        bpm
    } else {
        120.0
    };
    // A stalled preview (window hidden, debugger) clamps its catch-up at 0.5 s: the beat
    // silently loses the excess instead of leaping ahead.
    let dt = dt.as_secs_f64().clamp(0.0, 0.5);
    let mut next = beat + dt * bpm / 60.0;
    let mut ended = false;
    if total.is_finite() && total > 0.0 && next >= total {
        if looping {
            next = next.rem_euclid(total);
        } else {
            next = total;
            ended = true;
        }
    }
    (next, ended)
}

fn round_ms(v: f64) -> f64 {
    if v.is_finite() {
        (v * 1000.0).round() / 1000.0
    } else {
        0.0
    }
}

fn error_note(msg: &str) -> String {
    serde_json::json!({ "error": msg }).to_string()
}

// ---------------------------------------------------------------------------
// Engine side (runs on the render worker, called from the Job arm in lib.rs)

impl Engine {
    /// Draw the Rack play thread's published post-mix block through the Rack's **own**
    /// tube (issue #36): the block carries the `xy` the sink was fed, its frame index,
    /// the gains echo and the beat, and nothing here evaluates the graph or reads a
    /// channel-B bed — the producer already did both.
    ///
    /// One tube: the same `sim` [`Engine::render_frame`] uses, with the same `sim_key` /
    /// `last_frame` bookkeeping, so a live frame and the deterministic graph replay share
    /// one phosphor state. Pausing at the frame the play thread last drew composites the
    /// cached beam (`already_current`) instead of replaying from 0; a rewind or a tube
    /// change resets in place exactly as the graph path does. Frames the preview could
    /// not draw (latest-wins) are simply missing from the deposit history — a preview
    /// drops, the sound never does.
    pub fn preview_live_frame(
        &mut self,
        block: &FrameBlock,
        req: &RenderRequest,
        preview_res: u32,
    ) -> Result<PreviewFrame, String> {
        let total_start = Instant::now();
        if !block.is_complete() {
            return Err(format!(
                "preview: live frame needs {} samples for {} frames, got {}",
                block.samples(),
                block.n,
                block.xy.len()
            ));
        }
        // The block's own rate is authoritative for the tube: the play thread may have
        // negotiated a device rate below the request's (issue #39), and the phosphor decay
        // is time-based (`n / fs`), so the tube runs at the rate the frame was built at.
        let req = if block.fs.is_finite() && block.fs > 0.0 && block.fs != req.stream_fs {
            let mut r = req.clone();
            r.stream_fs = block.fs;
            std::borrow::Cow::Owned(r)
        } else {
            std::borrow::Cow::Borrowed(req)
        };
        let req = req.as_ref();
        if !(req.stream_fs.is_finite() && req.stream_fs > 0.0) {
            return Err("stream_fs must be finite and positive".into());
        }
        let res = req.resolution.clamp(crate::MIN_RES, crate::MAX_RES);
        let preview_res = preview_res.clamp(crate::MIN_RES, res);
        let look = match req.look.as_str() {
            "oracle" => "oracle",
            _ => "scope",
        };
        let profile_name = req.profile.clone();
        let mut profile = ScopeProfile::by_name(&profile_name)
            .ok_or_else(|| format!("unknown profile {profile_name:?}"))?;
        profile.fs = req.stream_fs;
        profile.res = res;
        let key = Self::sim_key(req, &profile_name, res, look);
        // The tube resets on a key change, on the first frame after a reset/rewind, and
        // when the producer rewinds (a new run starts at frame 0). The request's own
        // `reset` is the front end's paused-preview flag and stays out of the live path.
        let rewound = self.last_frame.is_some_and(|last| block.frame < last);
        if self.sim_key.as_ref() != Some(&key) || self.last_frame.is_none() || rewound {
            let sim_look = if look == "scope" {
                Some(Self::make_look(req, res))
            } else {
                None
            };
            if self.sim.is_some() {
                if let Some(sim) = self.sim.as_mut() {
                    sim.reset_for(&profile, sim_look);
                }
                self.sim_resets += 1;
            } else {
                self.sim = Some(Self::build_sim(req, &profile, res, look)?);
            }
            self.sim_key = Some(key.clone());
            self.last_frame = None;
        }
        if look == "scope" {
            let refreshed = Self::make_look(req, res);
            if let Some(sim) = self.sim.as_mut() {
                sim.look = Some(refreshed);
            }
        }
        let already_current = self.last_frame == Some(block.frame);
        let preview_tables: Option<(CrtLook, Arc<CrtTables>)> =
            if look == "scope" && preview_res < res {
                let preview_look = Self::make_look(req, preview_res);
                let tables = self.tables_for(&preview_look, preview_res);
                Some((preview_look, tables))
            } else {
                None
            };
        let pause_tables: Option<(CrtLook, Arc<CrtTables>)> =
            if look == "scope" && preview_tables.is_none() && already_current {
                let pause_look = self
                    .sim
                    .as_ref()
                    .and_then(|s| s.look.clone())
                    .unwrap_or_else(|| CrtLook {
                        res,
                        ..CrtLook::default()
                    });
                let tables = self.tables_for(&pause_look, res);
                Some((pause_look, tables))
            } else {
                None
            };
        let frame = Frame::from_xy(block.frame, block.n, block.xy[..block.samples()].to_vec());
        let t_crt = Instant::now();
        let composite_res;
        let is_rgb;
        {
            let sim = self.sim.as_mut().ok_or("no simulator")?;
            let out = &mut self.rgb_buf;
            let scratch = if preview_tables.is_some() {
                &mut self.crt_scratch_preview
            } else {
                &mut self.crt_scratch_pause
            };
            if look == "oracle" {
                composite_res = res;
                is_rgb = false;
                if already_current {
                    out.clear();
                    out.resize((res * res) as usize, 0);
                    sim.beam.tonemap_into(out);
                } else {
                    sim.render_into(&frame, out);
                }
            } else if let Some((preview_look, tables)) = preview_tables.as_ref() {
                if !already_current {
                    let o = sim.chain.process(&frame);
                    let dt = frame.n as f64 / sim.fs;
                    sim.beam.process_gated(&o.xy, o.z.as_deref(), o.n, dt);
                }
                let energy = sim.beam.energy();
                let small = downsample_energy(energy, res as usize, preview_res as usize);
                composite_res = preview_res;
                is_rgb = true;
                preview_look.render_with_into(tables, &small, out, scratch);
            } else {
                composite_res = res;
                is_rgb = true;
                if already_current {
                    match pause_tables.as_ref() {
                        Some((look, tables)) => {
                            look.render_with_into(tables, sim.beam.energy(), out, scratch)
                        }
                        None => {
                            let lk = sim.look.clone().unwrap_or_else(|| CrtLook {
                                res,
                                ..CrtLook::default()
                            });
                            let tables = CrtTables::build(&lk);
                            lk.render_with_into(&tables, sim.beam.energy(), out, scratch);
                        }
                    }
                } else {
                    sim.render_rgb_into(&frame, out);
                }
            }
        }
        let crt_ms = t_crt.elapsed().as_secs_f64() * 1000.0;
        let bytes = if is_rgb {
            self.rgb_buf.clone()
        } else {
            crate::encode_png_gray(res, &self.rgb_buf)?
        };
        // The export slots follow the tube: `save_rendered_png` writes the frame the user
        // is looking at, and the stale-frame guard names the block's own index.
        self.last_frame = Some(block.frame);
        self.last_image.clear();
        self.last_image.extend_from_slice(&self.rgb_buf);
        self.last_image_is_rgb = is_rgb;
        self.last_res = composite_res;
        self.last_image_frame = Some(block.frame);
        self.last_preview_downsampled = is_rgb && composite_res < res;
        let total_ms = total_start.elapsed().as_secs_f64() * 1000.0;
        let bpm = match req.bpm {
            Some(v) if v.is_finite() && v > 0.0 => v,
            _ => 120.0,
        };
        Ok(PreviewFrame {
            bytes,
            rgb: is_rgb,
            width: composite_res,
            height: composite_res,
            frame_index: block.frame,
            frame_n: block.n,
            stream_fs: req.stream_fs,
            scope_fps: req.stream_fs / f64::from(block.n),
            total_ms,
            eval_ms: 0.0,
            crt_ms,
            advance_ms: 0.0,
            sim_res: res,
            beat: block.beat,
            bpm,
            total_beats: 0.0,
            looping: true,
            gains: Some(block.gains),
        })
    }

    /// The preview frame that wraps a `project_frame_image` result (the graph path and
    /// the live-show block share it, issue #36).
    fn project_preview_frame(rgb: Vec<u8>, meta: crate::ProjectFrameMeta) -> PreviewFrame {
        let scope_fps = if meta.frame_n > 0 {
            meta.stream_fs / f64::from(meta.frame_n)
        } else {
            0.0
        };
        PreviewFrame {
            bytes: rgb,
            rgb: true,
            width: meta.width,
            height: meta.height,
            frame_index: meta.frame_index,
            frame_n: meta.frame_n,
            stream_fs: meta.stream_fs,
            scope_fps,
            total_ms: meta.total_ms,
            eval_ms: meta.eval_ms,
            crt_ms: meta.crt_ms,
            advance_ms: 0.0,
            sim_res: meta.sim_resolution,
            beat: meta.beat,
            bpm: meta.bpm,
            total_beats: meta.total_beats,
            looping: meta.looping,
            gains: meta.gains,
        }
    }

    /// Render one preview frame for `job`. This is the engine worker's body for
    /// `Job::Preview`: it runs on the render worker so the stateful simulator, the
    /// cached CRT tables and the open project document stay on their one thread.
    pub fn preview_frame(&mut self, job: PreviewJob) -> Result<PreviewFrame, String> {
        match job {
            PreviewJob::Rack(req) => {
                let total_start = Instant::now();
                let out = self.render_frame(&req, true)?;
                let total_ms = total_start.elapsed().as_secs_f64() * 1000.0;
                let bpm = match req.bpm {
                    Some(v) if v.is_finite() && v > 0.0 => v,
                    _ => 120.0,
                };
                let beat = if out.frame_n > 0 && req.stream_fs.is_finite() && req.stream_fs > 0.0 {
                    out.frame_index as f64 * (f64::from(out.frame_n) / req.stream_fs) * (bpm / 60.0)
                } else {
                    0.0
                };
                Ok(PreviewFrame {
                    bytes: out.bytes,
                    rgb: out.rgb,
                    width: out.width,
                    height: out.height,
                    frame_index: out.frame_index,
                    frame_n: out.frame_n,
                    stream_fs: out.stream_fs,
                    scope_fps: out.scope_fps,
                    total_ms,
                    eval_ms: out.eval_ms,
                    crt_ms: out.crt_ms,
                    advance_ms: out.advance_ms,
                    sim_res: out.sim_resolution,
                    beat,
                    bpm,
                    total_beats: 0.0,
                    looping: true,
                    gains: None,
                })
            }
            PreviewJob::RackLive { req, block } => {
                let preview_res = req
                    .preview_resolution
                    .unwrap_or(req.resolution)
                    .clamp(crate::MIN_RES, crate::MAX_RES);
                self.preview_live_frame(&block, &req, preview_res)
            }
            PreviewJob::Project { path, req } => {
                let stale = !matches!(&self.project, Some(session) if session.path == path);
                if stale {
                    self.project_open(&path)?;
                }
                let (rgb, meta) = self.project_frame_image(&req)?;
                Ok(Self::project_preview_frame(rgb, meta))
            }
            PreviewJob::ProjectLive { path, req, block } => {
                let stale = !matches!(&self.project, Some(session) if session.path == path);
                if stale {
                    self.project_open(&path)?;
                }
                let (rgb, meta) = self.project_live_frame(&block, &req)?;
                Ok(Self::project_preview_frame(rgb, meta))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Thread control

#[derive(Default)]
struct RunState {
    snapshot: Option<Arc<PreviewRequest>>,
    revision: u64,
    /// Frame ids the front end has acknowledged since the loop last drained them (a
    /// queue, not a slot: more than one frame can be in flight while playing, #50).
    acks: VecDeque<u32>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct PreviewHandleInner {
    /// The render worker's job sender, behind a lock so the handle is `Sync` without
    /// relying on the channel type's own `Sync` impl; cloned for each job.
    engine: Mutex<Option<Sender<Job>>>,
    state: Mutex<RunState>,
    wake: Condvar,
    stop: AtomicBool,
    /// The Rack play thread's frame bus: the post-mix block the preview draws while the
    /// Rack plays audibly (`None` = no live Rack preview).
    rack_live: Option<FrameBus>,
    /// The live show thread's frame bus: the document post-mix block the preview draws
    /// while a live run is active (`None` = no live show preview).
    show_live: Option<FrameBus>,
    /// Stage video output (issue #28): the preview loop forwards each Stage frame
    /// here while the snapshot's `stage` flag is set. A no-op unless the app was built
    /// with the `ndi` feature and the Settings OUTPUT toggle is on.
    video_out: Arc<VideoOutHandle>,
}

/// The app's preview state (one preview thread at a time): managed by [`crate::run`].
#[derive(Clone)]
pub struct PreviewHandle {
    inner: Arc<PreviewHandleInner>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn wait_timeout<'a, T>(
    guard: MutexGuard<'a, T>,
    wake: &Condvar,
    wait: Duration,
) -> MutexGuard<'a, T> {
    match wake.wait_timeout(guard, wait) {
        Ok((guard, _)) => guard,
        Err(poisoned) => poisoned.into_inner().0,
    }
}

impl PreviewHandle {
    /// Build the handle around the render worker's job sender. `None` (a poisoned
    /// sender at startup) is reported by the first preview try instead of failing
    /// the whole app boot.
    pub(crate) fn new(
        engine: Option<Sender<Job>>,
        rack_live: Option<FrameBus>,
        show_live: Option<FrameBus>,
        video_out: Arc<VideoOutHandle>,
    ) -> Self {
        Self {
            inner: Arc::new(PreviewHandleInner {
                engine: Mutex::new(engine),
                state: Mutex::new(RunState::default()),
                wake: Condvar::new(),
                stop: AtomicBool::new(false),
                rack_live,
                show_live,
                video_out,
            }),
        }
    }

    /// Stop and join the running thread (if any), leaving the stop flag clear for
    /// the next start.
    fn stop_thread(&self) {
        let thread = {
            let mut st = lock(&self.inner.state);
            self.inner.stop.store(true, Ordering::Release);
            st.thread.take()
        };
        self.inner.wake.notify_all();
        if let Some(handle) = thread {
            let _ = handle.join();
        }
        self.inner.stop.store(false, Ordering::Release);
    }

    /// Start (or replace) the preview with `req` on `channel`.
    pub fn start(
        &self,
        channel: Channel<InvokeResponseBody>,
        req: PreviewRequest,
    ) -> Result<(), String> {
        self.stop_thread();
        let inner = Arc::clone(&self.inner);
        let mut st = lock(&inner.state);
        st.snapshot = Some(Arc::new(req));
        st.revision = st.revision.wrapping_add(1);
        st.acks.clear();
        let thread_inner = Arc::clone(&inner);
        match std::thread::Builder::new()
            .name("owb-preview".into())
            .spawn(move || preview_loop(thread_inner, channel))
        {
            Ok(handle) => {
                st.thread = Some(handle);
                Ok(())
            }
            Err(err) => Err(format!("spawn preview thread: {err}")),
        }
    }

    /// Replace the snapshot; the loop samples it at the next tick (or renders one
    /// frame at once while paused). Never waits for the thread.
    pub fn update(&self, req: PreviewRequest) {
        let mut st = lock(&self.inner.state);
        st.snapshot = Some(Arc::new(req));
        st.revision = st.revision.wrapping_add(1);
        drop(st);
        self.inner.wake.notify_all();
    }

    /// Stop and join the preview thread.
    pub fn stop(&self) {
        self.stop_thread();
        let mut st = lock(&self.inner.state);
        st.snapshot = None;
    }

    /// Acknowledge frame `frame`: that frame is delivered and leaves the in-flight
    /// window.
    pub fn ack(&self, frame: u32) {
        let mut st = lock(&self.inner.state);
        // Bounded: a stopped or wedged loop must not grow this without limit.
        if st.acks.len() < 16 {
            st.acks.push_back(frame);
        }
        drop(st);
        self.inner.wake.notify_all();
    }
}

struct Action {
    snap: Arc<PreviewRequest>,
    frame: u64,
    beat: f64,
    end_after: bool,
}

/// Render one job on the engine worker and wait for its reply, bailing out between
/// waits when the preview was stopped (the worker finishes the job on its own).
fn run_job(
    engine: &Sender<Job>,
    job: PreviewJob,
    stop: &AtomicBool,
) -> Option<Result<PreviewFrame, String>> {
    let (reply_tx, reply_rx) = mpsc::channel();
    if engine.send(Job::Preview(job, reply_tx)).is_err() {
        return Some(Err("render worker stopped".to_string()));
    }
    let deadline = Instant::now() + crate::REPLY_TIMEOUT;
    loop {
        match reply_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(out) => return Some(out),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if stop.load(Ordering::Acquire) {
                    return None;
                }
                if Instant::now() >= deadline {
                    return Some(Err(format!(
                        "render worker did not answer the preview job within {} s",
                        crate::REPLY_TIMEOUT.as_secs_f64()
                    )));
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Some(Err("render worker dropped reply".to_string()));
            }
        }
    }
}

fn preview_loop(inner: Arc<PreviewHandleInner>, channel: Channel<InvokeResponseBody>) {
    let started = Instant::now();
    let mut meter = FpsMeter::new(Duration::from_secs(1));
    let mut period = target_period(DEFAULT_FPS);
    let mut deadline = Instant::now();
    let mut flight = FlightWindow::new();
    let mut revision_seen = 0u64;
    let mut last_playing = false;
    let mut pending_paused = false;
    let mut halted = false;
    let mut halted_until: Option<Instant> = None;

    let mut next_frame = 0u64;
    let mut next_beat = 0.0f64;
    let mut fresh_beat = true;
    let mut last_rack_frame: Option<u64> = None;
    let mut last_project_beat: Option<f64> = None;
    let mut last_beat_at = Instant::now();
    let mut proj_clock = (120.0f64, 0.0f64, true);
    // One RGBA scratch buffer for the whole loop (the RGB8→RGBA8 conversion reuses it).
    let mut rgba_buf: Vec<u8> = Vec::new();
    // The seq of the newest frame-bus block already drawn (issue #36): the preview is
    // latest-wins, so a tick that finds no new block sends nothing.
    let mut live_cursor: u64 = 0;

    loop {
        let now = Instant::now();
        // A halted loop (a failed job) retries after its cool-down, so a transient failure
        // cannot freeze the preview until the next snapshot edit.
        if halted && halted_until.is_some_and(|at| now >= at) {
            halted = false;
            halted_until = None;
        }
        let mut action: Option<Action> = None;
        {
            let mut st = lock(&inner.state);
            if inner.stop.load(Ordering::Acquire) {
                return;
            }
            while let Some(acked) = st.acks.pop_front() {
                flight.ack(acked);
            }
            flight.expire(now, ACK_TIMEOUT);
            let mut wait = MAX_WAIT;
            if let Some(snap) = st.snapshot.clone() {
                let updated = st.revision != revision_seen;
                let playing_snapshot = snap.playing;
                if updated {
                    revision_seen = st.revision;
                    halted = false;
                    halted_until = None;
                    period = target_period(snap.fps);
                    let was_playing = last_playing;
                    let jumped = match snap.surface {
                        PreviewSurface::Rack => {
                            let pos = snap.rack.as_ref().map(|r| r.frame).unwrap_or(0);
                            let moved = last_rack_frame != Some(pos);
                            if !playing_snapshot || !was_playing || moved {
                                next_frame = pos;
                            }
                            moved
                        }
                        PreviewSurface::Project => {
                            let beat = snap.project.as_ref().map(|p| p.beat).unwrap_or(0.0);
                            let moved = match last_project_beat {
                                Some(last) => (last - beat).abs() > 1e-9,
                                None => true,
                            };
                            if !playing_snapshot || !was_playing || moved {
                                next_beat = beat;
                                fresh_beat = true;
                            }
                            moved
                        }
                    };
                    if playing_snapshot && (!was_playing || jumped) {
                        deadline = now;
                    }
                    last_playing = playing_snapshot;
                    pending_paused = !playing_snapshot && !snap.live_frames;
                }
                // A live-frames snapshot ticks on its own clock too: the audio thread is
                // the producer and the loop draws whatever it publishes (issue #36).
                let playing = (snap.playing || snap.live_frames) && !halted;
                if pending_paused && !playing {
                    if !flight.admits(false) {
                        wait = Duration::from_millis(15);
                    } else {
                        pending_paused = false;
                        action = Some(Action {
                            snap,
                            frame: next_frame,
                            beat: next_beat,
                            end_after: false,
                        });
                    }
                } else if playing && now >= deadline {
                    if !flight.admits(true) {
                        // Window full: wait for an ack (it notifies the condvar) and keep
                        // the tick on the grid.
                        deadline = next_deadline(deadline, now, period);
                        wait = Duration::from_millis(5);
                    } else {
                        match snap.surface {
                            PreviewSurface::Rack => {
                                // LOOP off holds the last frame: the thread stops ticking
                                // itself instead of wrapping behind the front end's back.
                                let loop_frames = snap
                                    .rack
                                    .as_ref()
                                    .map(|r| r.loop_frames.max(1))
                                    .unwrap_or(120);
                                let end_after = !snap.live_frames
                                    && !snap.loop_play
                                    && next_frame + 1 >= loop_frames;
                                action = Some(Action {
                                    snap,
                                    frame: next_frame,
                                    beat: 0.0,
                                    end_after,
                                });
                            }
                            PreviewSurface::Project => {
                                let (beat, ended) = if fresh_beat {
                                    (next_beat, false)
                                } else {
                                    advance_beat(
                                        next_beat,
                                        now.duration_since(last_beat_at),
                                        proj_clock,
                                    )
                                };
                                action = Some(Action {
                                    snap,
                                    frame: 0,
                                    beat,
                                    end_after: ended,
                                });
                            }
                        }
                    }
                } else if playing {
                    wait = deadline
                        .saturating_duration_since(now)
                        .min(MAX_WAIT)
                        .max(Duration::from_millis(1));
                } else if pending_paused && !flight.admits(false) {
                    wait = Duration::from_millis(15);
                }
            }
            if action.is_none() {
                drop(wait_timeout(st, &inner.wake, wait));
                continue;
            }
        }
        let action = match action {
            Some(action) => action,
            None => continue,
        };
        period = target_period(action.snap.fps);
        let engine = {
            let guard = lock(&inner.engine);
            guard.clone()
        };
        let engine = match engine {
            Some(engine) => engine,
            None => {
                let _ = channel.send(InvokeResponseBody::Json(error_note(
                    "render worker unavailable",
                )));
                halted = true;
                halted_until = Some(now + HALT_RETRY);
                last_playing = false;
                pending_paused = false;
                continue;
            }
        };
        // The audio thread's newest post-mix block when the snapshot asks for live frames
        // (issue #36): the Rack play thread's bus or the live show's. Latest-wins — the
        // newest block is drawn and an unread one is dropped; a tick with no new block
        // sends nothing and waits for the producer. Nothing else in this function
        // evaluates the graph or the document for a live frame.
        let live_block = if action.snap.live_frames {
            let bus = match action.snap.surface {
                PreviewSurface::Rack => inner.rack_live.as_ref(),
                PreviewSurface::Project => inner.show_live.as_ref(),
            };
            match bus.and_then(|bus| bus.latest()) {
                Some(block) if block.is_complete() && block.seq > live_cursor => Some(block),
                _ => {
                    deadline = next_deadline(deadline, Instant::now(), period);
                    let st = lock(&inner.state);
                    drop(wait_timeout(st, &inner.wake, Duration::from_millis(5)));
                    continue;
                }
            }
        } else {
            None
        };
        let job = match action.snap.surface {
            PreviewSurface::Rack => match action.snap.rack.as_ref() {
                Some(rack) => {
                    let mut req = rack.clone();
                    req.resolution = action.snap.sim_res.clamp(crate::MIN_RES, crate::MAX_RES);
                    let preview_res = action
                        .snap
                        .preview_res
                        .clamp(crate::MIN_RES, req.resolution);
                    req.preview_resolution = Some(preview_res);
                    req.preview = true;
                    req.debug = false;
                    req.frame = action.frame;
                    // Live frames (issue #36): the play thread's post-mix block is the
                    // picture — its own frame index, gains echo and beat, drawn through
                    // the Rack's tube. Without a block the deterministic graph render at
                    // `action.frame` (paused editing) is what runs.
                    match (action.snap.live_frames, live_block.clone()) {
                        (true, Some(block)) => PreviewJob::RackLive { req, block: (*block).clone() },
                        _ => PreviewJob::Rack(req),
                    }
                }
                None => {
                    let _ = channel.send(InvokeResponseBody::Json(error_note(
                        "preview: rack snapshot carries no rack request",
                    )));
                    halted = true;
                    halted_until = Some(now + HALT_RETRY);
                    last_playing = false;
                    pending_paused = false;
                    continue;
                }
            },
            PreviewSurface::Project => match action.snap.project.as_ref() {
                Some(project) => {
                    let mut req = project.clone();
                    req.resolution = action.snap.sim_res.clamp(crate::MIN_RES, crate::MAX_RES);
                    let preview_res = action
                        .snap
                        .preview_res
                        .clamp(crate::MIN_RES, req.resolution);
                    req.preview_resolution = if preview_res < req.resolution {
                        Some(preview_res)
                    } else {
                        None
                    };
                    req.beat = action.beat;
                    match (action.snap.live_frames, live_block.clone()) {
                        (true, Some(block)) => PreviewJob::ProjectLive {
                            path: action.snap.path.clone().unwrap_or_default(),
                            req,
                            block: (*block).clone(),
                        },
                        _ => PreviewJob::Project {
                            path: action.snap.path.clone().unwrap_or_default(),
                            req,
                        },
                    }
                }
                None => {
                    let _ = channel.send(InvokeResponseBody::Json(error_note(
                        "preview: project snapshot carries no project request",
                    )));
                    halted = true;
                    halted_until = Some(now + HALT_RETRY);
                    last_playing = false;
                    pending_paused = false;
                    continue;
                }
            },
        };
        let outcome = match run_job(&engine, job, &inner.stop) {
            Some(outcome) => outcome,
            None => return,
        };
        let frame = match outcome {
            Ok(frame) => frame,
            Err(msg) => {
                let _ = channel.send(InvokeResponseBody::Json(error_note(&msg)));
                halted = true;
                halted_until = Some(now + HALT_RETRY);
                last_playing = false;
                pending_paused = false;
                continue;
            }
        };
        let width = if frame.rgb {
            rgb8_to_rgba8_into(&frame.bytes, &mut rgba_buf);
            frame.width
        } else {
            match png_to_rgba(&frame.bytes) {
                Ok((w, rgba)) => {
                    rgba_buf = rgba;
                    w
                }
                Err(msg) => {
                    let _ = channel.send(InvokeResponseBody::Json(error_note(&msg)));
                    halted = true;
                    halted_until = Some(now + HALT_RETRY);
                    last_playing = false;
                    pending_paused = false;
                    continue;
                }
            }
        };
        let rgba: &[u8] = &rgba_buf;
        let sent_at = Instant::now();
        meter.record(started.elapsed());
        let header = FrameHeader {
            v: HEADER_VERSION,
            surface: action.snap.surface,
            frame: frame.frame_index.min(u64::from(u32::MAX)) as u32,
            beat: frame.beat,
            fps: meter.fps(),
            sim_res: frame.sim_res,
            preview_res: width,
            image_bytes: rgba.len().min(u32::MAX as usize) as u32,
            gains: frame
                .gains
                .map(|g| {
                    [
                        f64::from(g[0]),
                        f64::from(g[1]),
                        f64::from(g[2]),
                        f64::from(g[3]),
                    ]
                })
                .unwrap_or_else(|| header_gains(&action.snap)),
            mute: action.snap.mute,
            cc: Vec::new(),
            playing: (action.snap.playing || action.snap.live_frames) && !action.end_after && !halted,
            total_ms: round_ms(frame.total_ms),
            eval_ms: round_ms(frame.eval_ms),
            crt_ms: round_ms(frame.crt_ms),
            advance_ms: round_ms(frame.advance_ms),
            frame_n: frame.frame_n,
            scope_fps: round_ms(frame.scope_fps),
            total_beats: frame.total_beats,
            bpm: frame.bpm,
            looping: frame.looping,
            sent_at_ms: round_ms(epoch_ms()),
        };
        let payload = match encode_frame(&header, rgba) {
            Ok(payload) => payload,
            Err(msg) => {
                let _ = channel.send(InvokeResponseBody::Json(error_note(&msg)));
                halted = true;
                halted_until = Some(now + HALT_RETRY);
                last_playing = false;
                pending_paused = false;
                continue;
            }
        };
        if channel.send(InvokeResponseBody::Raw(payload)).is_err() {
            return;
        }
        // Stage video output (issue #28): while the Stage view is on screen, the frame
        // just painted there also leaves through the output sink (NDI behind the `ndi`
        // feature). A closed or feature-less sink returns immediately, so a build with
        // the flag off sends exactly the bytes it sent before.
        if action.snap.stage {
            inner
                .video_out
                .send_rgba(width, frame.height, rgba, action.snap.fps);
        }
        flight.push(header.frame, sent_at);
        let drew_live = if let Some(block) = &live_block {
            live_cursor = block.seq;
            true
        } else {
            false
        };
        match action.snap.surface {
            PreviewSurface::Rack => {
                let loop_frames = action
                    .snap
                    .rack
                    .as_ref()
                    .map(|r| r.loop_frames.max(1))
                    .unwrap_or(120);
                if drew_live {
                    // The play thread owns the frame counter: the preview follows the
                    // block's index instead of its own tick.
                    last_rack_frame = Some(frame.frame_index);
                    next_frame = (frame.frame_index + 1) % loop_frames;
                } else {
                    last_rack_frame = Some(action.frame);
                    next_frame = (action.frame + 1) % loop_frames;
                }
            }
            PreviewSurface::Project => {
                proj_clock = (frame.bpm, frame.total_beats, frame.looping);
                let beat = if drew_live { frame.beat } else { action.beat };
                last_project_beat = Some(beat);
                next_beat = beat;
                // The beat was computed for the tick time `now` (see `advance_beat` above);
                // anchoring it at `sent_at` (after the render) lost the render time from
                // every frame and made the preview transport run slow.
                last_beat_at = now;
                fresh_beat = false;
            }
        }
        let now_after = Instant::now();
        if (action.snap.playing || action.snap.live_frames) && !action.end_after {
            deadline = next_deadline(deadline, now_after, period);
        } else {
            last_playing = false;
        }
        if action.end_after {
            halted = true;
            last_playing = false;
        }
    }
}

// ---------------------------------------------------------------------------
// Tauri commands

/// Start (or replace) the running preview: `channel` receives every frame as
/// `InvokeResponseBody::Raw` (`[u32 header_len][JSON header][RGBA8]`), `req` is the
/// current snapshot. Returns once the thread is running; frames arrive on `channel`.
#[tauri::command]
pub async fn preview_start(
    handle: State<'_, PreviewHandle>,
    channel: Channel<InvokeResponseBody>,
    req: PreviewRequest,
) -> Result<(), String> {
    let handle = handle.inner().clone();
    tauri::async_runtime::spawn_blocking(move || handle.start(channel, req))
        .await
        .map_err(|err| format!("preview start task failed: {err}"))?
}

/// Replace the preview snapshot. Returns quickly: the thread samples the newest
/// snapshot at the next tick (while playing) or renders one frame at once (paused).
#[tauri::command]
pub fn preview_update(handle: State<'_, PreviewHandle>, req: PreviewRequest) {
    handle.update(req);
}

/// Stop and join the preview thread.
#[tauri::command]
pub async fn preview_stop(handle: State<'_, PreviewHandle>) -> Result<(), String> {
    let handle = handle.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        handle.stop();
        Ok(())
    })
    .await
    .map_err(|err| format!("preview stop task failed: {err}"))?
}

/// Acknowledge frame `frame` (the header's `frame` field): that frame is delivered and
/// leaves the in-flight window, so the thread may send another one. While playing the
/// window holds up to [`preview::PLAY_WINDOW`] frames; a paused exact frame waits for
/// it to drain.
#[tauri::command]
pub fn preview_ack(handle: State<'_, PreviewHandle>, frame: u32) {
    handle.ack(frame);
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_header() -> FrameHeader {
        FrameHeader {
            v: HEADER_VERSION,
            surface: PreviewSurface::Rack,
            frame: 42,
            beat: 1.75,
            fps: 59.8,
            sim_res: 512,
            preview_res: 256,
            image_bytes: 2 * 2 * 4,
            gains: [1.0, 1.0, 0.25, 0.25],
            mute: false,
            cc: vec![CcEcho {
                id: "motion.amp".to_string(),
                value: 0.42,
            }],
            playing: true,
            total_ms: 8.125,
            eval_ms: 0.05,
            crt_ms: 7.5,
            advance_ms: 0.0,
            frame_n: 1600,
            scope_fps: 60.0,
            total_beats: 68.0,
            bpm: 120.0,
            looping: true,
            sent_at_ms: 1_767_225_600_123.456,
        }
    }

    #[test]
    fn header_round_trips_through_the_wire_layout() {
        let header = sample_header();
        let pixels: Vec<u8> = (0..(header.image_bytes as usize))
            .map(|i| (i * 37 % 256) as u8)
            .collect();
        let payload = encode_frame(&header, &pixels).expect("encode");
        let len = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        assert_eq!(
            payload.len(),
            4 + len as usize + pixels.len(),
            "payload is prefix + header JSON + pixels"
        );
        let (decoded, body) = decode_frame(&payload).expect("decode");
        assert_eq!(decoded, header);
        assert_eq!(body, &pixels[..]);

        // The JSON uses the documented camelCase field names.
        let json: serde_json::Value =
            serde_json::from_slice(&payload[4..4 + len as usize]).unwrap();
        assert_eq!(json["v"], 1);
        assert_eq!(json["surface"], "rack");
        assert_eq!(json["frame"], 42);
        assert_eq!(json["beat"], 1.75);
        assert_eq!(json["fps"], 59.8);
        assert_eq!(json["simRes"], 512);
        assert_eq!(json["previewRes"], 256);
        assert_eq!(json["imageBytes"], 16);
        assert_eq!(json["gains"], serde_json::json!([1.0, 1.0, 0.25, 0.25]));
        assert_eq!(json["mute"], false);
        assert_eq!(json["cc"][0]["id"], "motion.amp");
        assert_eq!(json["cc"][0]["value"], 0.42);
        assert_eq!(json["sentAtMs"], 1_767_225_600_123.456);
    }

    #[test]
    fn decode_frame_rejects_short_and_mismatched_payloads() {
        assert!(decode_frame(&[0, 0]).is_err());
        let header = sample_header();
        let pixels = vec![7u8; header.image_bytes as usize];
        let mut payload = encode_frame(&header, &pixels).expect("encode");
        // Truncate the pixel bytes: the header length now runs past the payload.
        payload.truncate(payload.len() - 1);
        assert!(decode_frame(&payload).is_err());
        // Keep the length but drop bytes inside the JSON: invalid JSON, not a panic.
        let mut bad = encode_frame(&header, &pixels).expect("encode");
        bad.truncate(4 + 3);
        assert!(decode_frame(&bad).is_err());
    }

    #[test]
    fn rgb8_to_rgba8_sets_alpha_255_and_quadruples_the_pixels() {
        let rgb = [1u8, 2, 3, 250, 251, 252];
        let rgba = rgb8_to_rgba8(&rgb);
        assert_eq!(rgba, vec![1, 2, 3, 255, 250, 251, 252, 255]);
        assert_eq!(rgba.len(), rgb.len() / 3 * 4);
        assert!(rgb8_to_rgba8(&[]).is_empty());
        // A trailing partial pixel is ignored, not read past the end.
        assert_eq!(rgb8_to_rgba8(&[9, 8, 7, 6]), vec![9, 8, 7, 255]);
    }

    fn encode_test_png(width: u32, height: u32, color: png::ColorType, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer.write_image_data(data).expect("png data");
        }
        out
    }

    #[test]
    fn png_to_rgba_expands_grayscale_and_rgb_rasters() {
        // The oracle look's 2×1 grayscale PNG becomes RGBA with alpha 255.
        let gray = encode_test_png(2, 1, png::ColorType::Grayscale, &[10, 200]);
        let (w, rgba) = png_to_rgba(&gray).expect("gray png");
        assert_eq!(w, 2);
        assert_eq!(rgba, vec![10, 10, 10, 255, 200, 200, 200, 255]);

        // An RGB PNG (a non-preview Rack frame) converts through the same helper.
        let rgb = encode_test_png(1, 1, png::ColorType::Rgb, &[1, 2, 3]);
        let (w, rgba) = png_to_rgba(&rgb).expect("rgb png");
        assert_eq!(w, 1);
        assert_eq!(rgba, vec![1, 2, 3, 255]);

        assert!(png_to_rgba(b"not a png").is_err());
    }

    #[test]
    fn next_deadline_waits_for_the_grid_and_drops_overrun_ticks() {
        let ms = Duration::from_millis;
        let period = ms(16);
        let base = Instant::now();
        let at = |m: u64| base + ms(m);
        // Before the deadline: wait for it unchanged.
        assert_eq!(next_deadline(at(100), at(50), period), at(100));
        // Exactly on the deadline: the next tick.
        assert_eq!(next_deadline(at(100), at(100), period), at(116));
        // Overrun by 2.5 periods: drop the two missed ticks, land on the next grid point.
        assert_eq!(next_deadline(at(100), at(140), period), at(148));
        // An overrun of exactly two periods is still two dropped ticks (strictly after now).
        assert_eq!(next_deadline(at(100), at(132), period), at(148));
        // A zero period degrades to "now" instead of dividing by zero.
        assert_eq!(next_deadline(at(100), at(20), ms(0)), at(20));
        // Repeated calls past the deadline never accumulate a backlog: every result is
        // on the original grid (deadline + k·period).
        let mut deadline = at(0);
        for now_ms in [1u64, 17, 50, 51, 52, 200] {
            deadline = next_deadline(deadline, at(now_ms), period);
            assert_eq!(
                deadline.duration_since(at(0)).as_millis() % 16,
                0,
                "deadline stays on the grid"
            );
            assert!(deadline > at(now_ms));
            assert!(deadline <= at(now_ms) + period);
        }
    }

    #[test]
    fn target_period_clamps_and_defaults() {
        let p = target_period(60.0);
        assert!((p.as_secs_f64() - 1.0 / 60.0).abs() < 1e-9);
        let fallback = target_period(0.0);
        assert!((fallback.as_secs_f64() - 1.0 / DEFAULT_FPS).abs() < 1e-9);
        assert_eq!(target_period(f64::NAN), fallback);
        let capped = target_period(10_000.0);
        assert!((capped.as_secs_f64() - 1.0 / MAX_FPS).abs() < 1e-9);
        let slow = target_period(0.5);
        assert!((slow.as_secs_f64() - 1.0 / DEFAULT_FPS).abs() < 1e-9);
    }

    #[test]
    fn fps_meter_measures_over_its_window() {
        let mut meter = FpsMeter::new(Duration::from_millis(1000));
        assert_eq!(meter.fps(), 0.0);
        for t in [0u64, 16, 33, 50] {
            meter.record(Duration::from_millis(t));
        }
        // 3 intervals over 50 ms = 60 fps.
        assert!((meter.fps() - 60.0).abs() < 1e-9);
        // A long idle gap drops the old samples: one sample is not a rate yet.
        meter.record(Duration::from_millis(2000));
        assert_eq!(meter.fps(), 0.0);
        meter.record(Duration::from_millis(2010));
        assert!((meter.fps() - 100.0).abs() < 1e-9);
    }

    #[test]
    fn mix_echo_follows_the_registry_values_and_mute() {
        let mut values = BTreeMap::new();
        values.insert("mix.gain_a".to_string(), 0.0);
        values.insert("mix.gain_b".to_string(), 0.0);
        values.insert("mix.xfade".to_string(), 0.0);
        values.insert("mix.law".to_string(), 2.0);
        // Defaults: unity shape, no channel B.
        assert_eq!(mix_echo(&values, false, false), [1.0, 1.0, 0.0, 0.0]);
        // Channel B present, fader at 0: still all A.
        assert_eq!(mix_echo(&values, true, false), [1.0, 1.0, 0.0, 0.0]);
        // Fader at 1, smooth law: exact (0, 1).
        values.insert("mix.xfade".to_string(), 1.0);
        let full = mix_echo(&values, true, false);
        assert!(full[0].abs() < 1e-6 && full[1].abs() < 1e-6);
        assert!((full[2] - 1.0).abs() < 1e-6 && (full[3] - 1.0).abs() < 1e-6);
        // Mute zeroes all four gains whatever the fader says.
        assert_eq!(mix_echo(&values, true, true), [0.0, 0.0, 0.0, 0.0]);
        // Missing ids fall back to the registry defaults (0 dB, xfade 0, smooth).
        let empty = BTreeMap::new();
        assert_eq!(mix_echo(&empty, false, false), [1.0, 1.0, 0.0, 0.0]);
    }

    #[test]
    fn advance_beat_wraps_looping_and_clamps_at_the_end() {
        // 120 bpm: half a second is one beat.
        let (b, ended) = advance_beat(1.0, Duration::from_millis(500), (120.0, 8.0, true));
        assert!((b - 2.0).abs() < 1e-12);
        assert!(!ended);
        // Loop wraps at the total.
        let (b, ended) = advance_beat(7.5, Duration::from_millis(500), (120.0, 8.0, true));
        assert!((b - 0.5).abs() < 1e-12);
        assert!(!ended);
        // No loop: clamp at the total and report the end.
        let (b, ended) = advance_beat(7.5, Duration::from_millis(500), (120.0, 8.0, false));
        assert_eq!(b, 8.0);
        assert!(ended);
        // A long gap is capped at half a second.
        let (b, _) = advance_beat(0.0, Duration::from_secs(30), (120.0, 100.0, true));
        assert!((b - 1.0).abs() < 1e-12);
        // A non-finite tempo falls back to 120 bpm.
        let (b, _) = advance_beat(0.0, Duration::from_millis(500), (0.0, 8.0, true));
        assert!((b - 1.0).abs() < 1e-12);
    }

    #[test]
    fn flight_window_admits_a_play_window_and_drains_for_paused_frames() {
        let base = Instant::now();
        let mut window = FlightWindow::new();
        assert!(
            window.admits(true),
            "an empty window admits a playing frame"
        );
        // Three frames can be in flight while playing (issue #50), then the window is full.
        for i in 0..PLAY_WINDOW {
            assert!(window.admits(true), "frame {i} fits in the play window");
            window.push(i as u32, base);
        }
        assert_eq!(window.len(), PLAY_WINDOW);
        assert!(
            !window.admits(true),
            "a full window holds the next playing frame"
        );
        // A paused exact frame needs the window empty, not merely under capacity.
        assert!(!window.admits(false));
        assert!(window.ack(1), "a landed ack leaves the window");
        assert!(!window.ack(1), "the same ack twice is not a second release");
        assert!(window.admits(true));
        assert!(!window.admits(false));
        // Drain the rest: only now may a paused exact frame go out, alone.
        assert!(window.ack(0) && window.ack(2));
        assert!(window.is_empty());
        assert!(window.admits(false));
        window.push(7, base);
        assert!(
            !window.admits(false),
            "a paused frame is sent one at a time"
        );
    }

    #[test]
    fn flight_window_acks_the_oldest_duplicate_id_and_expires_lost_acks() {
        let base = Instant::now();
        let ms = Duration::from_millis;
        let mut window = FlightWindow::new();
        // A one-frame loop wraps the id: three sends share frame id 0.
        window.push(0, base);
        window.push(0, base + ms(10));
        window.push(0, base + ms(20));
        // One ack releases one entry (the oldest), not all duplicates.
        assert!(window.ack(0));
        assert_eq!(window.len(), 2);
        // A lost ack expires on its own at ACK_TIMEOUT and only that entry drops.
        assert_eq!(
            window.expire(base + ms(10) + ACK_TIMEOUT - ms(1), ACK_TIMEOUT),
            0
        );
        assert_eq!(window.expire(base + ms(10) + ACK_TIMEOUT, ACK_TIMEOUT), 1);
        assert_eq!(window.len(), 1);
        assert_eq!(
            window.expire(base + ms(20) + ACK_TIMEOUT, ACK_TIMEOUT),
            1,
            "the newest entry expires at its own deadline"
        );
        assert!(window.is_empty());
        assert!(window.admits(false));
    }

    #[test]
    fn preview_request_parses_a_rack_snapshot() {
        let raw = r#"{
            "surface": "rack",
            "fps": 60.0,
            "playing": true,
            "previewRes": 256,
            "simRes": 512,
            "values": {"mix.gain_a": 0.0, "mix.xfade": 0.25, "mix.law": 2.0},
            "hasB": false,
            "mute": false,
            "rack": {
                "graph": "{}",
                "frame": 7,
                "profile": "ideal-dc",
                "resolution": 512,
                "look": "scope",
                "streamFs": 96000.0,
                "samples": 1600,
                "loopFrames": 120,
                "motionPreset": 1.0,
                "motionAmp": 0.76,
                "motionPeriodBeats": 2.0,
                "motionPhase": 0.0,
                "bpm": 120.0,
                "fastSeek": false,
                "preview": true
            }
        }"#;
        let req: PreviewRequest = serde_json::from_str(raw).expect("rack snapshot parses");
        assert_eq!(req.surface, PreviewSurface::Rack);
        assert_eq!(req.surface.name(), "rack");
        assert_eq!(req.preview_res, 256);
        assert_eq!(req.sim_res, 512);
        assert!(req.playing);
        assert!(!req.has_b);
        let rack = req.rack.as_ref().expect("rack request");
        assert_eq!(rack.graph, "{}");
        assert_eq!(rack.frame, 7);
        assert_eq!(rack.samples, 1600);
        assert_eq!(rack.stream_fs, 96_000.0);
        assert_eq!(rack.motion_preset, Some(1.0));
        assert_eq!(rack.motion_amp, Some(0.76));
        assert_eq!(rack.bpm, Some(120.0));
        assert!(rack.preview);
        assert!(req.project.is_none());
    }

    #[test]
    fn preview_request_stage_flag_defaults_off_and_parses_true() {
        // An older payload without `stage` keeps the Stage output closed.
        let old: PreviewRequest =
            serde_json::from_str(r#"{"surface":"rack","previewRes":256,"simRes":512}"#)
                .expect("rack snapshot without `stage` parses");
        assert!(!old.stage, "a missing stage flag is off");
        let on: PreviewRequest = serde_json::from_str(
            r#"{"surface":"project","stage":true,"previewRes":256,"simRes":512,"path":"/tmp/x.owb"}"#,
        )
        .expect("project snapshot with `stage` parses");
        assert!(on.stage);
    }

    #[test]
    fn preview_request_parses_a_project_snapshot() {
        let raw = r#"{
            "surface": "project",
            "fps": 10.0,
            "playing": false,
            "previewRes": 512,
            "simRes": 512,
            "values": {},
            "path": "/tmp/showcase.owb",
            "project": {
                "beat": 3.5,
                "resolution": 512,
                "reset": true,
                "exposure": 3.6,
                "bloom": 0.35,
                "halo": 0.06
            }
        }"#;
        let req: PreviewRequest = serde_json::from_str(raw).expect("project snapshot parses");
        assert_eq!(req.surface, PreviewSurface::Project);
        assert_eq!(req.path.as_deref(), Some("/tmp/showcase.owb"));
        let project = req.project.as_ref().expect("project request");
        assert_eq!(project.beat, 3.5);
        assert!(project.reset);
        assert_eq!(project.exposure, Some(3.6));
        assert!(req.rack.is_none());
    }
}
