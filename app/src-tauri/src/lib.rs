//! Oscilloscope Workbench desktop GUI backend.
//!
//! The rendering engine wraps the existing headless core (`owb-graph`, `owb-sim`):
//! it compiles a project [`Graph`], evaluates frames, renders the photoreal CRT look
//! (or the grayscale oracle raster) and returns PNG bytes + debug samples to the UI.
//!
//! Rendering is serialized on one dedicated worker thread: a compiled plan and the
//! stateful `ScopeSim` live across frames so playback is continuous (phosphor decay,
//! AC coupling, stateful filters). The worker keeps `Plan`/`ScopeSim` off Tauri's
//! async pool regardless of whether those types are `Send`.
//!
//! The CRT composite's per-pixel tables (`owb_sim::CrtTables`) are frame-independent,
//! so the engine keeps one cached slot of them and rebuilds only when the look
//! geometry or the raster changes (`CrtTables::matches`); the live preview, the pause
//! composite and the full-resolution export all render through `CrtLook::render_with`
//! with those tables.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::net::UdpSocket;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{Manager, State};

use owb_audio::cpal_sink::{output_devices, CpalSink};
use owb_audio::device::AudioSink;
use owb_control::midi::MidiMsg;
#[cfg(test)]
use owb_control::midi_live::ByteSource;
use owb_control::midi_live::{CcTap, MidirSource};
use owb_control::osc;
#[cfg(test)]
use owb_control::osc::OscMessage;
use owb_core::frame::Frame;
use owb_core::geo::Geo;
use owb_geom::transform::{apply, scale};
use owb_graph::modules::{clamp_scan_samples, ImportModule, GUI_MAX_SAMPLES};
use owb_graph::{FrameCtx, Graph, Module, ParamSpec, Plan, PortSpec, PortType, Registry, Value};
use owb_project::rack::{RackMix, RackSource};
use owb_project::{
    apply_cc_overrides, automation_sample, check_imports, parse_project, prepare_project,
    resolve_import_paths, resolve_mix_paths, to_project_json, validate_cc_bindings, AutoMove,
    CcBinding, Cue, Ease, FrameBlock, FrameBus, MixLaw, MixSource, MotionPreset, MotionSpec,
    MotionTrack, OscLook, OscMix, Project, ProjectEngine, Quantise, ShowClock, ShowRuntime,
    Transition, TransitionKind, Trigger, TriggerAction,
};
use owb_sim::{Coupling, CrtLook, CrtScratch, CrtTables, ScopeProfile, ScopeSim};

pub mod params;
pub mod preview;
pub mod rack_play;
pub mod render;
pub mod settings;
pub mod video_out;

use settings::AppSettings;

/// Soft ceiling on samples per frame accepted from the UI — the one number that bounds
/// one frame's work, shared with the graph crate (`owb_graph::modules::GUI_MAX_SAMPLES`,
/// documented in `docs/gui.md` as "samples (1..=8192)").
///
/// It is applied at three places, all of them the same bound: the `FrameCtx` budget
/// [`Engine::render_frame`] builds, the simulator key [`Engine::sim_key`], and — issue #74
/// — the graph itself: a `scan` node may pin `params[0]` up to the spec's 65 536, so
/// [`clamp_scan_samples`] bounds every compiled graph's resolved `n` before the plan is
/// built, and a project's own frame budget is bounded with it
/// ([`bound_project_samples`]). One frame of the GUI can therefore never scan more than
/// this, however the JSON was authored.
const MAX_SAMPLES: u32 = GUI_MAX_SAMPLES;
/// Ceiling on the frame index accepted from the UI (issue #68). A frame is a timeline
/// position, and the replay to reach it is `0..frame` evaluations of the graph — the one
/// input that used to be unbounded, so a single `frame: u64::MAX` request wedged the
/// single render worker (and every command queued behind it) for the session.
///
/// 10 000 frames is 2 min 47 s at the GUI's 60 fps budget and more than 16 times the
/// longest animation loop the UI can ask for (`MAX_LOOP`), so it cannot cut off a real
/// edit; a full replay of the ceiling is a few seconds, not hours.
const MAX_FRAME: u64 = 10_000;
/// Raster limits for preview / export.
const MIN_RES: u32 = 96;
const MAX_RES: u32 = 1024;
/// Longest animation cycle accepted.
const MAX_LOOP: u64 = 600;

/// Fast seek (issue #46): the decay factor a replayed history is allowed to lose. A frame
/// dropped by the opt-in fast path has decayed to `1 / FAST_SEEK_DECAY` of the standing
/// image by the time the current frame is drawn (`e^-c`, `c = ln 48 ≈ 3.87`), so the
/// dropped history shows up as a faint residual instead of a missing figure.
///
/// Measured at the GUI's paused scene (512², sway, 60 fps, default persistence): the
/// opt-in frame drifts from a full replay by at most **4 LSB** per channel on 1.0 % of the
/// channels, and by ≤ 1 LSB from `c = ln 255` upwards. `issue_46_fast_seek_bound` pins it.
const FAST_SEEK_DECAY: f64 = 48.0;
/// Slow-fraction the [`FAST_SEEK_DECAY`] bound is stated for (the default `CrtLook`
/// persistence, and the GUI's default slider). A heavier slow tail carries the dropped
/// history proportionally further, so the window grows with `ln(slow_frac / this)`.
const FAST_SEEK_REF_FRAC: f64 = 0.04;
/// Default longest replay window the fast path keeps, in frames: a 96-frame window is
/// 1.6 s at 60 fps, longer than any phosphor tail that still shows.
const DEFAULT_SEEK_TAIL: u64 = 96;
/// Upper bound of the Settings **Replay tail (frames)** value (issue #22): 600 frames is
/// 10 s at 60 fps. The cap itself is `Engine::seek_tail_max` (default
/// [`DEFAULT_SEEK_TAIL`]); a heavier phosphor tail can ask for a longer window and the
/// user can raise or lower the cap in Settings.
const MAX_SEEK_TAIL: u64 = 600;

/// Y-axis reflection `(x, y, z) -> (x, -y, z)`: turns Y-up generators (Hershey
/// text, CAD/G-code) into the frame's screen-down coordinates. The built-in
/// `transform` module clamps `sy` to positive values, so a dedicated node is
/// needed to flip geometry in a graph.
struct ReflectModule;

static REFLECT_PORTS: [PortSpec; 1] = [PortSpec::new("geo", PortType::Geo)];

impl Module for ReflectModule {
    fn name(&self) -> &str {
        "reflect"
    }

    fn ports(&self) -> &[PortSpec] {
        &REFLECT_PORTS
    }

    fn params(&self) -> &[ParamSpec] {
        &[]
    }

    fn output_type(&self) -> PortType {
        PortType::Geo
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], _params: &[f64]) -> Vec<Value> {
        match inputs.first().and_then(Value::as_geo) {
            Some(geo) => vec![Value::Geo(apply(geo, &scale([1.0, -1.0, 1.0])))],
            None => vec![Value::Geo(Geo::new())],
        }
    }
}

fn catalog_registry() -> Registry {
    let mut registry = Registry::builtin();
    registry.register("reflect", |_node| Box::new(ReflectModule));
    registry
}

/// One slot of cached [`CrtTables`]: the raster they were built for and the tables
/// themselves, shared by `Arc` so a render keeps them alive while the slot is
/// replaced (the preview and the pause composite can hold one build each).
struct CachedTables {
    /// Composite raster the tables were built for (`look.res`).
    res: u32,
    tables: Arc<CrtTables>,
}

#[derive(Default)]
pub struct Engine {
    /// Graph JSON the cached plan was compiled from.
    graph_src: Option<String>,
    plan: Option<Plan>,
    /// Resolved static transform params from the compiled graph (animation base).
    base_xform: Vec<f64>,
    /// Slots of the compiled graph's `transform` node the user wrote with `set_param`
    /// since the last reset: a manual override survives a recompile of the same graph
    /// (the document's `seed_params` re-seed must not discard it). Cleared by
    /// [`Engine::reset_params`] and when a different graph replaces the compiled one.
    xform_overrides: HashSet<usize>,
    /// The simulator instance and the key it was built for.
    sim: Option<ScopeSim>,
    sim_key: Option<SimKey>,
    /// Last frame index processed by `sim`, if any.
    last_frame: Option<u64>,
    /// Last rendered raster (for PNG export without a re-render).
    last_image: Vec<u8>,
    last_image_is_rgb: bool,
    last_res: u32,
    /// Frame index the raster in `last_image` was rendered at (issue #72): the export job
    /// carries the frame the client saw and refuses to write a newer one.
    last_image_frame: Option<u64>,
    /// True when the last render was a downsampled live preview: PNG export
    /// recomposites the full-resolution energy buffer from the simulator state.
    last_preview_downsampled: bool,
    /// Animation mode/loop of the last render (mode changes rewind state;
    /// per-frame sway/spin/pulse values do not). The trailing `[u64; 5]` are the
    /// motion request's `to_bits` fields (`preset, amp, period_beats, phase, bpm`):
    /// changing a motion parameter rewinds, the per-frame beat does not. The last
    /// element is the effective `custom` track bundle (issue #67): `custom` tracks are
    /// evaluated into the transform every frame, so an edited bundle rewinds state the
    /// same way a motion parameter does — without it, Apply on a held frame hit
    /// `already_current` and composited the stale beam.
    last_anim: Option<(String, u64, [u64; 5], Option<Vec<MotionTrack>>)>,
    /// Single cache slot of per-pixel CRT tables (see [`Engine::tables_for`]).
    tables: Option<CachedTables>,
    /// `CrtTables` builds since the engine started (observability / tests).
    tables_builds: u64,
    /// The one raster buffer every composite writes into (`render_rgb_into` /
    /// `render_with_into`), so a paused frame no longer allocates its 3 MB at 1024²
    /// (issue #46, the #51 hook-up). `last_image` is refreshed from it.
    rgb_buf: Vec<u8>,
    /// Composite planes for the live-preview composite (`preview_res`, ≤ 256²). One scratch
    /// per raster slot (issue #71): the preview and the pause composite used to share a
    /// single `CrtScratch`, so every play/pause flip re-sized its ~2.3 MB of planes at 512².
    crt_scratch_preview: CrtScratch,
    /// Composite planes for the pause / full-raster composite (`res`), including the
    /// `already_current` re-render and the defensive rebuild branch.
    crt_scratch_pause: CrtScratch,
    /// Times a simulator was rebuilt **in place** for a graph edit / tube change instead
    /// of being dropped and re-allocated (observability, and the #46 tests' evidence).
    sim_resets: u64,
    /// Frames the last replay actually advanced (the #46 tests: a full replay from frame 0
    /// vs the opt-in stale-tail window).
    seek_frames: u64,
    /// The open `.owb` document (project screen, #30); `None` until `project_open`.
    project: Option<ProjectSession>,
    /// Registry-backed values of every parameter (`get_params` / `set_param`):
    /// one resolved value per `owb-params` id, defaults until written or seeded by a
    /// compiled document's `xform` node (see [`Engine::set_param`]).
    params: params::ParamValues,
    /// The preview's music bed (`project_render` with `music`): loaded once per path at
    /// `LIVE_FS` and reused while the path is unchanged.
    music_bed: Option<(String, owb_audio::music::MusicBed)>,
    /// MIDI CC runtime shared with the app's MIDI-IN input and the preview/play threads;
    /// `None` in tests and whenever no MIDI input is configured.
    cc: Option<CcRuntime>,
    /// Fast-seek replay window cap in frames (issue #22, Settings **Replay tail**):
    /// `None` = [`DEFAULT_SEEK_TAIL`]; set through `Job::ReplayPolicy` from the saved
    /// settings. Applies only where `fast_seek` is already on; the exact path is unchanged.
    seek_tail_max: Option<u64>,
}

/// The music bed for a preview render: loaded at `LIVE_FS` (the rate the live runner
/// converts its bed to) and cached by path — a new path replaces the cached bed.
fn music_bed_for<'a>(
    cache: &'a mut Option<(String, owb_audio::music::MusicBed)>,
    path: &str,
) -> Result<&'a owb_audio::music::MusicBed, String> {
    let stale = !matches!(cache, Some((cached, _)) if cached == path);
    if stale {
        let bed = owb_audio::music::MusicBed::load(Path::new(path), LIVE_FS)
            .map_err(|err| format!("music {err}"))?;
        *cache = Some((path.to_string(), bed));
    }
    cache
        .as_ref()
        .map(|(_, bed)| bed)
        .ok_or_else(|| "music bed missing".to_string())
}

/// What the simulator instance was built for. A change here rebuilds `sim` and rewinds
/// history, so only fields the analog chain / beam actually read belong in it (#45).
///
/// `exposure`, `bloom` and `halo` are deliberately absent: they are pure CRT composite
/// parameters (`CrtLook`), read by `render_with` after the beam state exists, so a slider
/// drag must refresh `sim.look` in place (see `Engine::render`) instead of replaying frames.
/// `persistence` stays: it feeds `Beam::set_slow_decay` through `with_look`, so the phosphor
/// history depends on it.
#[derive(Debug, Clone, PartialEq)]
struct SimKey {
    profile: String,
    look: String,
    res: u32,
    fs_bits: u64,
    /// Slow-tail fraction, clamped to the range the look builder accepts (#70): the beam
    /// only ever sees `0.0..=0.5`, so `0.6` and `0.7` (or `-1.0` and `0.0`) build the same
    /// tube and must not look like a physics change.
    persistence: Option<u64>,
    /// Sample budget handed to `FrameCtx` (#66). The scan node reads it as `n` when its
    /// `params[0]` is 0 — the convention in every showcase graph — and `n` is the `n` of the
    /// deposited frame, so a budget change rebuilds the tube and replays history instead of
    /// compositing the new frame's `n` over the old budget's phosphor.
    samples: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderRequest {
    /// Project graph JSON (`Graph::to_json`).
    pub graph: String,
    /// Frame index (0-based, deterministic `f(graph, frame)`).
    #[serde(default)]
    pub frame: u64,
    /// Profile name (`ideal-dc`, `ac-soundcard-15.9hz`, ...).
    #[serde(default = "default_profile")]
    pub profile: String,
    /// Raster edge in pixels.
    #[serde(default = "default_res")]
    pub resolution: u32,
    /// `scope` (photoreal RGB, default) or `oracle` (grayscale raster).
    #[serde(default = "default_look")]
    pub look: String,
    /// Sample rate of the frame stream, Hz.
    #[serde(default = "default_fs")]
    pub stream_fs: f64,
    /// Samples per frame budget handed to `FrameCtx` (the scan node may override).
    #[serde(default = "default_samples")]
    pub samples: u32,
    /// CRT exposure override (scope look).
    pub exposure: Option<f64>,
    /// CRT bloom fraction override (scope look).
    pub bloom: Option<f64>,
    /// CRT halation fraction override (scope look).
    pub halo: Option<f64>,
    /// Phosphor slow-tail fraction override (scope look).
    pub persistence: Option<f64>,
    /// Music bed path (`music`): when set — or when `mix_shape`/`mix_music` is set — the
    /// frame is the post-mix signal, summed before the tube through the same `mix_into`
    /// the live runner and the Show preview use (`docs/rack-mixer.md` §4).
    #[serde(default)]
    pub music: Option<String>,
    /// Per-channel gain on the shape pair (channel A) `[X, Y]`, default `[1, 1]`.
    #[serde(default)]
    pub mix_shape: Option<[f32; 2]>,
    /// Per-channel gain on the music pair (channel B, `[left, right]`); default `[1, 1]`
    /// with a bed and `[0, 0]` without one.
    #[serde(default)]
    pub mix_music: Option<[f32; 2]>,
    /// Bed frame index (`mixFrame`); `None` reads the bed at the request's own frame
    /// (the Rack's frame counter), so a playing loop advances the bed in step.
    #[serde(default)]
    pub mix_frame: Option<u64>,
    /// Built-in animation: `off`, `sway`, `spin`, `pulse`.
    #[serde(default = "default_animate")]
    pub animate: String,
    /// Frames per animation loop.
    #[serde(default = "default_loop")]
    pub loop_frames: u64,
    /// Rack motion preset (`motion.preset` registry value, 0 = off). `Some` makes the
    /// engine evaluate that preset's transform tracks at the frame's beat and write the
    /// transform node parameters per frame — the graph stays static, so playing an
    /// animation never recompiles the plan or rewinds/replays the simulator history.
    /// `None` keeps the graph-baked path (no engine-side motion).
    #[serde(default)]
    pub motion_preset: Option<f64>,
    /// Motion amplitude (`motion.amp`); resolved through the registry spec.
    #[serde(default)]
    pub motion_amp: Option<f64>,
    /// Motion period in beats (`motion.period_beats`).
    #[serde(default)]
    pub motion_period_beats: Option<f64>,
    /// Motion phase (`motion.phase`).
    #[serde(default)]
    pub motion_phase: Option<f64>,
    /// Custom motion tracks (`motion.preset = custom`): the oscillation's own
    /// [`owb_project::MotionTrack`] list. Read only for the `custom` preset; every other
    /// preset expands its bundle from the registry values above.
    #[serde(default)]
    pub motion_tracks: Option<Vec<owb_project::MotionTrack>>,
    /// Tempo the motion beat grid runs at (`bpm`, default 120, the Rack's clock).
    #[serde(default)]
    pub bpm: Option<f64>,
    /// Rebuild simulator state and start at frame 0.
    #[serde(default)]
    pub reset: bool,
    /// Include the sample trace in the reply for the debug view.
    #[serde(default = "default_true")]
    pub debug: bool,
    /// Live-preview request: return raw RGB8 instead of PNG so the frontend can
    /// blit pixels straight into a canvas without the image decode pipeline;
    /// PNG export still encodes losslessly from the stored raster on save.
    #[serde(default)]
    pub preview: bool,
    /// Live preview composite raster (e.g. 256 while the chosen raster stays
    /// 512). The simulator beam/state stays at `resolution`; only the CRT
    /// composite is downsampled, so pausing never rewinds the simulation.
    #[serde(default)]
    pub preview_resolution: Option<u32>,
    /// Opt-in fast seek (issue #46): when this request has to replay history — a graph
    /// edit, a tube change, a rewind — replay only the last few phosphor time constants
    /// instead of every frame from 0.
    ///
    /// The window is `ceil(ln(48) · τ · fps)` frames, where `τ` is the longest time
    /// constant the tube carries (the slow tail when persistence is on, the fast phosphor
    /// otherwise, the AC-coupling corner when high-pass). Frames older than that have
    /// decayed below 1/48 of the standing image, so dropping them shifts the paused frame
    /// by a fraction of one 8-bit step (measured `max |Δ| ≤ 2 LSB`,
    /// `issue_46_fast_seek_bound`) instead of the ~39 frames of replay it saves.
    ///
    /// **Default `false`, and the default is byte-identical**: a full replay from frame 0
    /// is what every other caller gets. The frontend sends `fastSeek: true` on live edits
    /// only (a control drag while paused), never on playback, stepping or export.
    #[serde(default)]
    pub fast_seek: bool,
    /// Seed the parameter store from the compiled graph's `transform` node.
    ///
    /// The app sends `seedParams: true` only when the graph is a loaded `.owb` document
    /// or a custom graph. The Rack graph is rebuilt from the parameter store on every
    /// frame (motion writes animated xform values into it), so seeding the store back
    /// from it would overwrite the user's parameters with an animated frame.
    #[serde(default)]
    pub seed_params: bool,
    /// Live MIDI CC opt-in (Rack preview requests): the engine applies the app's CC
    /// bindings to the registry values at the top of the render tick, rebuilding the
    /// Rack graph from `cc_values` with the overridden values so a bound knob reaches
    /// the frame with no front-end round trip.
    #[serde(default)]
    pub cc_apply: bool,
    /// Registry values the preview graph was built from — the base the CC bindings
    /// override at the tick (`ccApply`).
    #[serde(default)]
    pub cc_values: Option<BTreeMap<String, f64>>,
    /// Rack source the preview graph was built from (`ccSource`); the CC override
    /// rebuilds the Rack graph from it.
    #[serde(default)]
    pub cc_source: Option<RackSource>,
    /// Rack mixer block of the preview request (`ccMix`); the CC override rebuilds the
    /// Rack graph with it.
    #[serde(default)]
    pub cc_mix: Option<RackMix>,
}

fn default_profile() -> String {
    "ideal-dc".into()
}
fn default_res() -> u32 {
    512
}
fn default_look() -> String {
    "scope".into()
}
fn default_fs() -> f64 {
    96_000.0
}
fn default_samples() -> u32 {
    1600
}
fn default_animate() -> String {
    "off".into()
}
fn default_loop() -> u64 {
    120
}
fn default_true() -> bool {
    true
}

impl RenderRequest {
    /// Replay edit policy: set `fast_seek` from the edited registry id's [`params::EditClass`]
    /// and the interaction that produced the request. Only a moving signal edit (knob
    /// drag or MIDI CC) may use fast seek; look/tube edits and the idle/stop/export
    /// exact replays always build `fast_seek = false`.
    ///
    /// The webview computes the same flag in `editClassOf` / `noteParamEdit`; this
    /// method is the Rust-side statement of the policy and the unit-test seam.
    pub fn with_edit_policy(mut self, id: &str, interaction: params::EditInteraction) -> Self {
        self.fast_seek = params::EditClass::of(id)
            .map(|class| class.allows_fast_seek(interaction))
            .unwrap_or(false);
        self
    }
}

/// Debug payload for the canvas debug view: the scanner's frame samples in
/// frame coordinates (x, y in [-1, 1], y down), optional z blanking and the
/// closing seam distance.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DebugData {
    pub n: u32,
    pub xy: Vec<f32>,
    pub z: Option<Vec<f32>>,
    pub seam_jump: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderResponse {
    pub png_base64: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub rgb: bool,
    pub frame_index: u64,
    pub frame_n: u32,
    pub stream_fs: f64,
    pub scope_fps: f64,
    /// Wall time for compile/seek/eval/render/encode, ms.
    pub total_ms: f64,
    /// Evaluate + render + encode portion, ms.
    pub render_ms: f64,
    /// Graph/scanner evaluation only (the builder-plane budget), ms.
    pub eval_ms: f64,
    /// CRT/oracle raster composite, ms.
    pub crt_ms: f64,
    /// PNG encode + debug payload, ms.
    pub encode_ms: f64,
    /// Time spent advancing the simulator through skipped frames, ms.
    pub advance_ms: f64,
    pub nodes: usize,
    pub sink: String,
    pub order: Vec<String>,
    pub profile: String,
    pub look: String,
    /// **Composite** raster edge in pixels — the preview raster (`previewResolution`, e.g. 256)
    /// when `preview` is on, the full simulator raster (`sim_resolution`) otherwise (issue #76;
    /// the doc used to claim the raster edge, which is only true on the non-preview path).
    pub resolution: u32,
    /// Encoded image bytes (before base64).
    pub image_bytes: usize,
    /// True when this response returned raw RGB8 for live preview.
    pub preview: bool,
    /// Full simulator raster (beam/analog state) behind the composite.
    pub sim_resolution: u32,
    /// Params actually applied to the transform node after animation.
    pub xform_params: Vec<f64>,
    pub energy_sum: f64,
    pub energy_peak: f64,
    pub lit_fraction: f64,
    pub debug: Option<DebugData>,
    pub warnings: Vec<String>,
}

/// One rendered frame before the transport wraps it (issue #29). `Engine::render`
/// base64-encodes `bytes` into `RenderResponse`; `Engine::render_raw_preview`
/// prepends the [`RawMeta`] JSON header and ships `bytes` verbatim.
struct FrameOut {
    /// PNG (pause / oracle / export) or raw RGB8 (live preview) bytes.
    bytes: Vec<u8>,
    rgb: bool,
    preview: bool,
    width: u32,
    height: u32,
    frame_index: u64,
    frame_n: u32,
    stream_fs: f64,
    scope_fps: f64,
    render_ms: f64,
    eval_ms: f64,
    crt_ms: f64,
    encode_ms: f64,
    advance_ms: f64,
    nodes: usize,
    sink: String,
    order: Vec<String>,
    profile: String,
    look: String,
    sim_resolution: u32,
    xform_params: Vec<f64>,
    /// `(sum, peak, lit_fraction)` — `None` for a lean render (the live preview).
    stats: Option<(f64, f64, f64)>,
    debug: Option<DebugData>,
}

/// Header of the binary preview IPC (`render_raw`, issue #29): the
/// [`RenderResponse`] fields the frontend uses per frame, minus `png_base64`.
///
/// Layout of the command's reply:
/// `[u32 LE meta_len][meta JSON, UTF-8, meta_len bytes][frame bytes]`
/// where the frame bytes are RGB8 (`width * height * 3`) for `mime ==
/// "image/x-rgb"` and a lossless PNG otherwise. Preview requests carry no energy
/// statistics and no debug payload (`None` → JSON `null`) — those are computed on
/// pause, where the JSON command runs.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RawMeta {
    pub mime: String,
    pub rgb: bool,
    pub preview: bool,
    pub width: u32,
    pub height: u32,
    pub resolution: u32,
    pub sim_resolution: u32,
    pub frame_index: u64,
    pub frame_n: u32,
    pub stream_fs: f64,
    pub scope_fps: f64,
    pub total_ms: f64,
    pub render_ms: f64,
    pub eval_ms: f64,
    pub crt_ms: f64,
    pub encode_ms: f64,
    pub advance_ms: f64,
    pub nodes: usize,
    pub sink: String,
    pub order: Vec<String>,
    pub profile: String,
    pub look: String,
    /// Frame payload size (RGB8 or PNG), bytes.
    pub image_bytes: usize,
    pub xform_params: Vec<f64>,
    /// Energy statistics — `None` on preview requests (skipped, not measured).
    pub energy_sum: Option<f64>,
    pub energy_peak: Option<f64>,
    pub lit_fraction: Option<f64>,
    /// Debug trace — `None` on preview requests; `Some` for a non-preview request.
    pub debug: Option<DebugData>,
}

// ----------------------------------------------------------------------------
// Project workbench (issue #30): `.owb` documents, the cue list, the beat
// preview and the trigger map.
//
// A project frame is a `Frame` like any other — `owb_project::ProjectEngine::
// frame_at(beat)` composes the cue/transition and returns the same type
// `Plan::eval_frame` returns — so the preview reuses the editor's simulator and
// CRT composite instead of a second one: one `ScopeSim` slot (the open cue's
// tube) and the same `CrtTables` cache (`Engine::cached_tables`).

/// One cue of the open project, as the workbench's cue table lists it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CueInfo {
    pub index: usize,
    /// The oscillation this cue plays (`Project::cues[i].oscillation`).
    pub oscillation: String,
    /// The scene this cue shows (`Project::cues[i].scene`).
    pub scene: Option<String>,
    /// The oscillation the cue resolves to: its own, or the one its scene supplies
    /// (`Project::cue_oscillation`). Empty when the cue resolves to nothing.
    pub resolved_oscillation: String,
    /// Beats before this cue (`Project::cue_start_beats`).
    pub start_beat: f64,
    pub length_beats: f64,
    pub end_beat: f64,
    /// `cut` | `blend` | `morph` — the transition on the incoming cue.
    pub transition_kind: String,
    /// The transition's span in beats (`cut` spans zero).
    pub transition_beats: f64,
    /// The transition's stored `beats` field (kept by a `cut`).
    pub transition_stored_beats: f64,
    /// `linear` | `in` | `out` | `in_out`.
    pub transition_ease: String,
    /// The cue's tube profile.
    pub profile: String,
}

/// One scene of the open document: parameter overrides, look and motion.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SceneInfo {
    pub name: String,
    pub oscillation: Option<String>,
    pub params: BTreeMap<String, f64>,
    pub look: Option<LookInfo>,
    pub motion: Option<MotionInfo>,
}

/// The tube look of a scene or oscillation (the `OscLook` fields, camelCase).
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LookInfo {
    pub exposure: f64,
    pub bloom: f64,
    pub halo: f64,
    pub slow_frac: f64,
    pub slow_tau_ms: f64,
}

impl LookInfo {
    fn from_look(look: &OscLook) -> Self {
        Self {
            exposure: look.exposure,
            bloom: look.bloom,
            halo: look.halo,
            slow_frac: look.slow_frac,
            slow_tau_ms: look.slow_tau_ms,
        }
    }
}

/// A beat-driven motion override (the [`MotionSpec`] fields, camelCase).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MotionInfo {
    /// The preset label (`off`, `sway`, `spin_x`, … `custom`).
    pub preset: String,
    /// The legacy four-mode spelling of the same preset (`off` | `sway` | `spin` | `pulse`)
    /// — kept so an older SEQ build keeps reading a scene's motion.
    pub mode: String,
    pub period_beats: f64,
    pub amp: f64,
    pub phase: f64,
    /// Number of custom tracks the spec carries (`preset = custom`).
    pub tracks: usize,
}

impl MotionInfo {
    fn from_motion(motion: &MotionSpec) -> Self {
        Self {
            preset: motion.preset.label().to_string(),
            mode: legacy_motion_mode(motion.preset).to_string(),
            period_beats: motion.period_beats,
            amp: motion.amp,
            phase: motion.phase,
            tracks: motion.tracks.len(),
        }
    }
}

/// The legacy four-mode name of a preset: `spin_*` → `spin`, `pulse` → `pulse`, `off` →
/// `off`, everything else (the newer bundles and `custom`) → `sway` (the neutral legacy
/// shape). Only for the older SEQ read path; the document keeps the canonical preset.
fn legacy_motion_mode(preset: MotionPreset) -> &'static str {
    match preset {
        MotionPreset::Off => "off",
        MotionPreset::Pulse => "pulse",
        MotionPreset::SpinX | MotionPreset::SpinY | MotionPreset::SpinZ => "spin",
        _ => "sway",
    }
}

fn mix_law_name(law: MixLaw) -> &'static str {
    match law {
        MixLaw::Linear => "linear",
        MixLaw::EqualPower => "equal_power",
        MixLaw::Smooth => "smooth",
    }
}

/// The read-only mixer block of one embedded oscillation.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MixInfo {
    /// `none` | `file` | `stream`.
    pub source: String,
    pub path: Option<String>,
    pub device: Option<String>,
    /// `linear` | `equal_power` | `smooth`.
    pub law: String,
    pub gain_a: f64,
    pub gain_b: f64,
    pub xfade: f64,
    pub mute: bool,
}

impl MixInfo {
    fn from_mix(mix: &OscMix) -> Self {
        Self {
            source: mix.source.name().to_string(),
            path: mix.path.clone(),
            device: mix.device.clone(),
            law: mix_law_name(mix.law).to_string(),
            gain_a: mix.gain_a,
            gain_b: mix.gain_b,
            xfade: mix.xfade,
            mute: mix.mute,
        }
    }
}

/// What the Rack reads back out of a graph document when it adopts a SEQ oscillation
/// (`graph_read_params`): the inverse of `owb_project::rack::rack_graph`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RackSeed {
    /// Registry id → value for every id that has a graph slot in the document (read
    /// through `owb_project::rack::graph_values`: `targets::read` plus `warp.kind` from the
    /// first warp node's kind); ids with no node in the document are omitted, so the
    /// caller leaves those knobs alone.
    pub values: std::collections::BTreeMap<String, f64>,
    /// The document's source node (`text` or `import-…`).
    pub source: RackSeedSource,
}

/// The source node of a graph document (`graph_read_params`).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RackSeedSource {
    /// `text` or `file`.
    pub mode: String,
    /// The node's text channel: the glyph string, or the file path.
    pub text: String,
    /// The import node kind (`import-svg`, …) for a file source; `text` otherwise.
    pub node_kind: String,
}

/// One embedded oscillation, summarized for the cue inspector.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OscInfo {
    pub name: String,
    pub profile: String,
    /// `off` | `sway` | `spin` | `pulse`.
    pub motion: String,
    pub motion_period_beats: f64,
    pub motion_amp: f64,
    pub motion_phase: f64,
    /// The oscillation's custom motion tracks (`motion.preset = custom`), so the Rack
    /// sheet can edit the document's own tracks instead of a copy.
    pub motion_tracks: Vec<owb_project::MotionTrack>,
    pub exposure: f64,
    pub bloom: f64,
    pub halo: f64,
    pub slow_frac: f64,
    pub slow_tau_ms: f64,
    /// The oscillation's mixer block, when the document sets one.
    pub mix: Option<MixInfo>,
    /// The graph document, pretty-printed for the inspector's read-only pane.
    pub graph_json: String,
    pub nodes: usize,
    /// The oscillation's MIDI CC bindings, as the `.owb` stores them (`cc` +
    /// `param_id`); the Rack adopts them when SEQ's selected oscillation loads.
    pub cc_bindings: Vec<owb_project::cc::CcBinding>,
    /// The oscillation's audio-tap modulators (`Oscillation::tap_modulators`); the Rack
    /// adopts them when SEQ's selected oscillation loads (`rack_graph` request + play
    /// thread latch) and the write-back (`oscSet`) carries them back.
    pub tap_modulators: Vec<owb_project::TapModulator>,
    /// Parts of the oscillation the Rack does not model (`camera`, `morph`, `notes`):
    /// passed through so a write-back (`oscSet`) keeps them.
    pub camera: Option<serde_json::Value>,
    pub morph: Option<serde_json::Value>,
    pub notes: Option<String>,
}

/// The open document as one reply: everything the workbench's three tables and the
/// inspector need, so opening a `.owb` is a single round trip.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectDoc {
    /// The file the document was read from (and would be written back to).
    pub path: String,
    pub name: String,
    pub bpm: f64,
    pub meter: [u32; 2],
    pub clock: String,
    pub looping: bool,
    pub resolution: u32,
    pub preview_resolution: u32,
    /// Sum of every cue length (`Project::total_beats`).
    pub total_beats: f64,
    /// `Project::samples_per_frame` — the one frame budget every oscillation scans to.
    pub samples_per_frame: u32,
    pub cues: Vec<CueInfo>,
    pub oscillations: Vec<OscInfo>,
    /// The document's named scenes (parameter / look / motion overrides).
    pub scenes: Vec<SceneInfo>,
    /// The document's own trigger rows (`{"on":{"note":60},"action":"next"}`): the
    /// frontend edits exactly the JSON the file holds and `project_save` parses it
    /// back through `owb_project`'s validation, so no second trigger dialect exists.
    pub triggers: Vec<Trigger>,
    /// The recorded control track (issue #24): sample-stamped moves on the 96 kHz show
    /// grid, as the document holds them. Empty when the show was never recorded.
    pub automation: Vec<AutoMove>,
}

/// An edit of the open document (`project_save`). Absent fields are left alone.
///
/// `ops` are applied in order and validate through `owb_project`'s cue/scene edit API:
/// any invalid op returns its validation error and the file is not written, so a Save of
/// the cue field is one atomic write + re-open and the reply is what the file now holds.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProjectEdits {
    pub bpm: Option<f64>,
    pub looping: Option<bool>,
    /// Replacement cue lengths in cue order; must name every cue.
    pub cue_length_beats: Option<Vec<f64>>,
    /// Replacement trigger map, in the document's own JSON shape.
    pub triggers: Option<Vec<Trigger>>,
    /// Ordered validated cue / scene edits (see [`ProjectEdit`]).
    pub ops: Vec<ProjectEdit>,
}

/// One cue / scene edit, tagged `"op"` with camelCase variant names.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum ProjectEdit {
    /// Insert a cue after index `after` (`null` appends).
    CueAdd {
        #[serde(default)]
        after: Option<usize>,
        #[serde(default)]
        oscillation: String,
        #[serde(default)]
        scene: Option<String>,
        #[serde(rename = "lengthBeats")]
        length_beats: f64,
        #[serde(default)]
        transition: Option<TransitionEdit>,
    },
    CueRemove {
        index: usize,
    },
    CueMove {
        from: usize,
        to: usize,
    },
    CueLength {
        index: usize,
        beats: f64,
    },
    CueTransition {
        index: usize,
        kind: String,
        beats: f64,
        ease: String,
    },
    CueOscillation {
        index: usize,
        oscillation: String,
    },
    CueScene {
        index: usize,
        #[serde(default)]
        scene: Option<String>,
    },
    /// Add an oscillation to the project's table (the SEQ `+ OSC` / `IMPORT .osc`).
    ///
    /// The oscillation is the `.osc` body itself (`name`, `profile`, `graph`, `motion`,
    /// `look`, `mix`, `cc_bindings`, …). A name the project already uses, an unknown
    /// profile, an invalid look/motion/mix or a graph that does not compile is refused
    /// and the file is not written.
    OscAdd {
        oscillation: owb_project::osc::Oscillation,
    },
    /// Replace the oscillation named `oscillation.name` in place (the Rack's edits
    /// written back into the cue's oscillation when SEQ is entered again).
    ///
    /// Validated like `OscAdd` (graph compile, imports, document rules); an unknown
    /// name is refused. The slot, the cues pointing at it and any scene naming it stay
    /// as they are.
    OscSet {
        oscillation: owb_project::osc::Oscillation,
    },
    SceneEnsure {
        name: String,
        #[serde(default)]
        oscillation: Option<String>,
    },
    SceneRemove {
        name: String,
    },
    SceneParam {
        name: String,
        id: String,
        value: f64,
    },
    /// Set or clear (`look: null`) the scene's tube look; a partial patch keeps the
    /// other fields of the current look (the scene's oscillation look when it sets none).
    SceneLook {
        name: String,
        #[serde(default)]
        look: Option<LookEdit>,
    },
    /// Set or clear (`motion: null`) the scene's motion; a partial patch keeps the other
    /// fields of the current motion (the scene's oscillation motion when it sets none).
    SceneMotion {
        name: String,
        #[serde(default)]
        motion: Option<MotionEdit>,
    },
    /// Replace the document's recorded control track (the live take, issue #24).
    ///
    /// The moves are sorted into sample order by `Project::replace_automation` and then
    /// validated like any other document content (a registry id that names nothing, a verb
    /// id and a non-finite value are all refused, and the file is not written). An empty
    /// list clears the track.
    AutomationSet {
        #[serde(default)]
        moves: Vec<AutoMove>,
    },
}

/// A transition on a new cue (`kind` defaults to `cut`, `ease` to `linear`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TransitionEdit {
    pub kind: Option<String>,
    pub beats: Option<f64>,
    pub ease: Option<String>,
}

/// A look override patch: only the given fields change.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LookEdit {
    pub exposure: Option<f64>,
    pub bloom: Option<f64>,
    pub halo: Option<f64>,
    pub slow_frac: Option<f64>,
    pub slow_tau_ms: Option<f64>,
}

/// A motion override patch: only the given fields change.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MotionEdit {
    /// The canonical preset label (`off`, `sway`, `spin_x`, … `custom`).
    pub preset: Option<String>,
    /// Legacy spelling of `preset` (`off`, `sway`, `spin`, `pulse`).
    pub mode: Option<String>,
    pub period_beats: Option<f64>,
    pub amp: Option<f64>,
    pub phase: Option<f64>,
}

fn parse_transition_kind(name: &str) -> Result<TransitionKind, String> {
    match name.trim().to_ascii_lowercase().as_str() {
        "cut" => Ok(TransitionKind::Cut),
        "blend" => Ok(TransitionKind::Blend),
        "morph" => Ok(TransitionKind::Morph),
        other => Err(format!(
            "unknown transition kind {other:?} (cut, blend, morph)"
        )),
    }
}

fn parse_ease(name: &str) -> Result<Ease, String> {
    match name.trim().to_ascii_lowercase().as_str() {
        "linear" => Ok(Ease::Linear),
        "in" => Ok(Ease::In),
        "out" => Ok(Ease::Out),
        "in_out" => Ok(Ease::InOut),
        other => Err(format!(
            "unknown transition ease {other:?} (linear, in, out, in_out)"
        )),
    }
}

/// Parse a preset label (`off`, `sway`, `spin_x`, … `custom`) or the legacy four-mode
/// spelling (`spin` → `spin_z`).
fn parse_motion_mode(name: &str) -> Result<MotionPreset, String> {
    MotionPreset::parse(name).ok_or_else(|| {
        format!(
            "unknown motion preset {:?} ({}; legacy: spin)",
            name.trim(),
            MotionPreset::labels().join(", ")
        )
    })
}

fn tube_default_look() -> OscLook {
    OscLook {
        exposure: 3.6,
        bloom: 0.35,
        halo: 0.06,
        slow_frac: 0.04,
        slow_tau_ms: 50.0,
    }
}

fn default_motion() -> MotionSpec {
    MotionSpec::default()
}

/// The look a partial [`ProjectEdit::SceneLook`] patches when the scene sets none: its
/// oscillation's look, or the tube defaults for a scene with no oscillation.
fn scene_look_base(project: &Project, name: &str) -> Result<OscLook, String> {
    let scene = project
        .scene(name)
        .ok_or_else(|| format!("scene {name:?}: this project has no scene by that name"))?;
    Ok(scene
        .oscillation
        .as_deref()
        .and_then(|osc| project.oscillation(osc))
        .map(|osc| osc.look)
        .unwrap_or_else(tube_default_look))
}

/// The motion a partial [`ProjectEdit::SceneMotion`] patches when the scene sets none.
fn scene_motion_base(project: &Project, name: &str) -> Result<MotionSpec, String> {
    let scene = project
        .scene(name)
        .ok_or_else(|| format!("scene {name:?}: this project has no scene by that name"))?;
    Ok(scene
        .oscillation
        .as_deref()
        .and_then(|osc| project.oscillation(osc))
        .map(|osc| osc.motion.clone())
        .unwrap_or_else(default_motion))
}

/// Apply one validated edit to the candidate project; on error nothing has been written.
fn apply_project_edit(project: &mut Project, edit: &ProjectEdit) -> Result<(), String> {
    match edit {
        ProjectEdit::CueAdd {
            after,
            oscillation,
            scene,
            length_beats,
            transition,
        } => {
            let transition = match transition {
                Some(edit) => Transition {
                    kind: match edit.kind.as_deref() {
                        Some(kind) => parse_transition_kind(kind)?,
                        None => TransitionKind::Cut,
                    },
                    beats: edit.beats.unwrap_or(0.0),
                    ease: match edit.ease.as_deref() {
                        Some(ease) => parse_ease(ease)?,
                        None => Ease::Linear,
                    },
                },
                None => Transition::cut(),
            };
            let mut cue = Cue::new(oscillation.clone(), *length_beats, transition);
            if let Some(name) = scene {
                cue.scene = Some(name.clone());
            }
            project.add_cue(*after, cue)?;
        }
        ProjectEdit::CueRemove { index } => {
            project.remove_cue(*index)?;
        }
        ProjectEdit::CueMove { from, to } => project.move_cue(*from, *to)?,
        ProjectEdit::CueLength { index, beats } => project.set_cue_length(*index, *beats)?,
        ProjectEdit::CueTransition {
            index,
            kind,
            beats,
            ease,
        } => {
            let kind = parse_transition_kind(kind)?;
            let ease = parse_ease(ease)?;
            project.set_cue_transition(*index, kind, *beats, ease)?;
        }
        ProjectEdit::CueOscillation { index, oscillation } => {
            project.set_cue_oscillation(*index, oscillation)?;
        }
        ProjectEdit::CueScene { index, scene } => {
            project.set_cue_scene(*index, scene.as_deref())?;
        }
        ProjectEdit::OscAdd { oscillation } => {
            // A new oscillation must draw something before the document is written:
            // `to_project_json` only runs the document rules, the engine compiles the
            // graphs when the session reopens — compile and check the imports here so a
            // bad graph is refused instead of bricking the file.
            let registry = catalog_registry();
            oscillation
                .graph
                .compile(&registry)
                .map_err(|e| format!("oscillation {:?}: graph compile: {e}", oscillation.name))?;
            check_graph_imports(&oscillation.graph)?;
            project.add_oscillation(oscillation.clone())?;
        }
        ProjectEdit::OscSet { oscillation } => {
            // Same pre-checks as OscAdd: the document rules do not compile graphs.
            let registry = catalog_registry();
            oscillation
                .graph
                .compile(&registry)
                .map_err(|e| format!("oscillation {:?}: graph compile: {e}", oscillation.name))?;
            check_graph_imports(&oscillation.graph)?;
            project.set_oscillation(oscillation.clone())?;
        }
        ProjectEdit::SceneEnsure { name, oscillation } => {
            project.ensure_scene(name, oscillation.as_deref())?;
        }
        ProjectEdit::SceneRemove { name } => {
            project.remove_scene(name)?;
        }
        ProjectEdit::SceneParam { name, id, value } => {
            project.set_scene_param(name, id, *value)?;
        }
        ProjectEdit::SceneLook { name, look } => match look {
            None => project.set_scene_look(name, None)?,
            Some(edit) => {
                let base = scene_look_base(project, name)?;
                let mut next = project
                    .scene(name)
                    .and_then(|scene| scene.look)
                    .unwrap_or(base);
                if let Some(value) = edit.exposure {
                    next.exposure = value;
                }
                if let Some(value) = edit.bloom {
                    next.bloom = value;
                }
                if let Some(value) = edit.halo {
                    next.halo = value;
                }
                if let Some(value) = edit.slow_frac {
                    next.slow_frac = value;
                }
                if let Some(value) = edit.slow_tau_ms {
                    next.slow_tau_ms = value;
                }
                project.set_scene_look(name, Some(next))?;
            }
        },
        ProjectEdit::SceneMotion { name, motion } => match motion {
            None => project.set_scene_motion(name, None)?,
            Some(edit) => {
                let base = scene_motion_base(project, name)?;
                let mut next = project
                    .scene(name)
                    .and_then(|scene| scene.motion.clone())
                    .unwrap_or(base);
                if let Some(preset) = edit.preset.as_deref().or(edit.mode.as_deref()) {
                    next.preset = parse_motion_mode(preset)?;
                }
                if let Some(value) = edit.period_beats {
                    next.period_beats = value;
                }
                if let Some(value) = edit.amp {
                    next.amp = value;
                }
                if let Some(value) = edit.phase {
                    next.phase = value;
                }
                project.set_scene_motion(name, Some(next))?;
            }
        },
        ProjectEdit::AutomationSet { moves } => {
            // The take is document content: sorted into sample order, then validated — a move
            // that names no registry id, a verb id or a non-finite value is refused and the
            // track it would replace is left as it was.
            project.replace_automation(moves.clone())?;
        }
    }
    Ok(())
}

/// One beat of the timeline, rendered (`project_render`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRenderRequest {
    /// Where in the timeline, in beats: `Project::locate` picks the cue (and wraps
    /// when the project loops).
    pub beat: f64,
    /// Simulator raster: the beam/analog state runs here.
    #[serde(default = "default_res")]
    pub resolution: u32,
    /// Composite raster for the live preview (the beam stays at `resolution`);
    /// absent = composite at `resolution` (the single-exposure frame).
    #[serde(default)]
    pub preview_resolution: Option<u32>,
    /// Tube-profile override. Absent = the project's render profile: the first cue's
    /// oscillation profile, the rule `owb project render` follows (docs/project.md).
    #[serde(default)]
    pub profile: Option<String>,
    /// Rebuild the tube and deposit this one frame — the single-exposure parity frame
    /// (`owb project render --out`). Playback sends `false` so the phosphor carries.
    #[serde(default)]
    pub reset: bool,
    /// CRT composite overrides on top of the cue's own look (exposure/bloom/halo) and
    /// its phosphor physics (`persistence` → `slow_frac`).
    #[serde(default)]
    pub exposure: Option<f64>,
    #[serde(default)]
    pub bloom: Option<f64>,
    #[serde(default)]
    pub halo: Option<f64>,
    #[serde(default)]
    pub persistence: Option<f64>,
    /// Music bed path (`music`): when set the frame is summed with the bed slice
    /// `k·n .. k·n+n` before the tube — the preview draws the post-mix signal the device
    /// was fed (the same `mix_into` the live runner runs).
    #[serde(default)]
    pub music: Option<String>,
    /// Per-channel gain on the shape pair `[X, Y]` (default 1,1).
    #[serde(default)]
    pub mix_shape: Option<[f32; 2]>,
    /// Per-channel gain on the music pair `[left, right]` (default 1,1).
    #[serde(default)]
    pub mix_music: Option<[f32; 2]>,
    /// The live frame index for the bed slice (`live_status.frames − 1`); absent (a
    /// scrubbed beat) falls back to `floor(beat / bpf)`.
    #[serde(default)]
    pub mix_frame: Option<u64>,
}

/// The header of a `project_render` reply — the `render_raw` payload layout
/// (`[u32 LE meta_len][this JSON][RGB8 pixels]`), so the workbench reuses the
/// editor's binary preview path, plus the timeline fields the project screen shows.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFrameMeta {
    pub mime: String,
    pub rgb: bool,
    pub preview: bool,
    pub width: u32,
    pub height: u32,
    pub resolution: u32,
    pub sim_resolution: u32,
    pub image_bytes: usize,
    pub total_ms: f64,
    pub eval_ms: f64,
    pub crt_ms: f64,
    /// The scanner's frame index for this beat (the incoming side's, through
    /// `ProjectEngine`), and the frame length in samples.
    pub frame_index: u64,
    pub frame_n: u32,
    pub stream_fs: f64,
    pub profile: String,
    pub look: String,
    pub beat: f64,
    pub total_beats: f64,
    pub bpm: f64,
    pub looping: bool,
    pub cue_index: usize,
    pub cue_oscillation: String,
    pub cue_start_beat: f64,
    pub cue_length_beats: f64,
    pub beat_in_cue: f64,
    pub transition_kind: String,
    pub transition_beats: f64,
    pub transition_ease: String,
    /// Raw progress through the transition window (`1` outside one).
    pub transition_progress: f64,
    /// `ease(transition_progress)`: the cross-fade amount actually used.
    pub transition_amount: f64,
    /// The cue being faded out during a transition window.
    pub outgoing_cue: Option<usize>,
    /// The document mixer gains the frame carries (`[shape_x, shape_y, music_l, music_r]`
    /// from the cue's oscillation `mix` block); `None` when the frame skipped the
    /// document mixer (a request-carried show bed is applied instead and the header uses
    /// its own pairs).
    pub gains: Option<[f32; 4]>,
}

/// One cue's deck-rail thumbnail request (`project_thumbnail`, issue #22).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectThumbnailRequest {
    /// Index of the cue in the open document.
    pub cue_index: usize,
    /// Full render raster, i.e. the `--res` of `owb project render` (clamped
    /// [`MIN_RES`]..=[`MAX_RES`]).
    #[serde(default = "default_res")]
    pub resolution: u32,
}

/// One cue's rendered deck-rail thumbnail (issue #22): the PNG of the cue's first settled
/// frame, byte-identical — at the same raster — to `owb project render --out --beat
/// <first settled beat>`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectThumbnail {
    pub cue_index: usize,
    /// The render-grid beat the frame was taken at: the midpoint of the frame containing
    /// the cue's first settled beat (`startBeat + transitionBeats`), the beat that
    /// `--out --beat <first settled beat>` renders.
    pub beat: f64,
    pub frame_index: u64,
    pub width: u32,
    pub height: u32,
    pub profile: String,
    pub total_ms: f64,
    /// Base64 PNG; the deck tile's `<img src="data:image/png;base64,...">`.
    pub png_base64: String,
}

/// The preview state a thumbnail render swaps out and restores (issue #22): the open
/// document's tube and the export slots `save_rendered_png` reads.
struct PreviewState {
    sim: Option<ScopeSim>,
    key: Option<ProjectTubeKey>,
    deposited_beat: Option<f64>,
    live_frame: Option<u64>,
    image: Vec<u8>,
    is_rgb: bool,
    res: u32,
    frame: Option<u64>,
    downsampled: bool,
}

/// What a trigger does to the playhead (`project_trigger`, the #31 wiring point).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TriggerOutcome {
    /// `play` (jump the playhead), `hold` (freeze) or `resume` (continue).
    pub kind: String,
    /// The beat to jump to / freeze at.
    pub beat: Option<f64>,
    pub cue_index: Option<usize>,
}

impl TriggerOutcome {
    fn play(beat: f64, cue: Option<usize>) -> Self {
        Self {
            kind: "play".to_string(),
            beat: Some(beat),
            cue_index: cue,
        }
    }

    fn transport(kind: &str, beat: f64, cue: usize) -> Self {
        Self {
            kind: kind.to_string(),
            beat: Some(beat),
            cue_index: Some(cue),
        }
    }
}

fn transition_kind_name(kind: TransitionKind) -> &'static str {
    match kind {
        TransitionKind::Cut => "cut",
        TransitionKind::Blend => "blend",
        TransitionKind::Morph => "morph",
    }
}

fn ease_name(ease: Ease) -> &'static str {
    match ease {
        Ease::Linear => "linear",
        Ease::In => "in",
        Ease::Out => "out",
        Ease::InOut => "in_out",
    }
}

/// Where a trigger sends the playhead — the wiring point for issue #31's live session.
///
/// The rules are `owb_project::Session`'s button semantics applied to one beat: `next`
/// jumps to the following cue's start (wrapping when `loop`, holding the end otherwise),
/// `prev` restarts the current cue when it is more than one beat in and jumps to the
/// previous cue's start otherwise (cue 0 wraps to the last cue when `loop`), `goto`
/// resolves the cue reference, and `hold`/`resume` freeze/continue the transport at
/// `beat`. Pure — no clock, no I/O — so a future MIDI/OSC listener can call it from its
/// own thread against a cloned `Project`.
pub fn resolve_trigger(
    project: &Project,
    beat: f64,
    trigger: &Trigger,
) -> Result<TriggerOutcome, String> {
    let pos = project.locate(beat);
    let start = |index: usize| project.cue_start_beats(index);
    let count = project.cues.len();
    Ok(match &trigger.action {
        TriggerAction::Next => {
            if pos.cue_index + 1 < count {
                let next = pos.cue_index + 1;
                TriggerOutcome::play(start(next), Some(next))
            } else if project.looping && count > 0 {
                TriggerOutcome::play(0.0, Some(0))
            } else {
                // No loop: the last cue stays at its final beat (Project::locate).
                TriggerOutcome::play(project.total_beats(), Some(pos.cue_index))
            }
        }
        TriggerAction::Prev => {
            let target = if pos.beat_in_cue > 1.0 || count == 0 {
                pos.cue_index
            } else if pos.cue_index > 0 {
                pos.cue_index - 1
            } else if project.looping && count > 1 {
                count - 1
            } else {
                0
            };
            TriggerOutcome::play(start(target), Some(target))
        }
        TriggerAction::Goto(target) => {
            let index = project
                .resolve_cue(target)
                .ok_or_else(|| "goto names no cue of this project".to_string())?;
            TriggerOutcome::play(start(index), Some(index))
        }
        TriggerAction::Hold => TriggerOutcome::transport("hold", beat, pos.cue_index),
        TriggerAction::Resume => TriggerOutcome::transport("resume", beat, pos.cue_index),
        // Scenes and parameters are the show runtime's rows, not playhead moves: the GUI's
        // timeline transport has nothing to do with them, so say so instead of guessing.
        TriggerAction::Scene(_) | TriggerAction::Param(_) => {
            return Err(format!(
                "action {:?} is not a playhead action",
                trigger.action.name()
            ))
        }
    })
}

/// Bound a project's per-frame work by the documented sample ceiling (issue #74).
///
/// A project names its frame length twice: `settings.resolution` is the `FrameCtx` budget
/// every oscillation whose scan node has `n = 0` inherits, and a cue's scan node may pin
/// its own `n` up to the spec's 65 536. Either could make one GUI frame scan up to eight
/// times the ceiling the UI documents, and the replay loop multiplied that. Both are
/// clamped here, on the **compiled copy** only: the parsed document is what
/// `project_save` writes back, so an authored `n` survives an open/save round trip while
/// the workbench never scans more than [`MAX_SAMPLES`] in a frame (and
/// `project_doc`'s `samples_per_frame`, read from the engine, reports what is really
/// rendered).
fn bound_project_samples(project: &mut Project, max: u32) {
    project.settings.resolution = project.settings.resolution.clamp(1, max.max(1));
    for osc in &mut project.oscillations {
        clamp_scan_samples(&mut osc.graph, max);
    }
}

/// The open `.owb` document and its compiled engine.
///
/// `ProjectEngine` compiles every embedded oscillation once, so it stays on the render
/// worker with the rest of the mutable render state (like `Plan`/`ScopeSim`). The tube
/// is one slot: a cue (or a look) change rebuilds it, exactly as
/// `owb project render --video` starts a fresh tube when a cue's look differs.
struct ProjectSession {
    path: String,
    project: Project,
    engine: ProjectEngine,
    /// The first import failure of the document's asset paths, if any (issue #90).
    ///
    /// The document still opens — a moved `.owb` must be inspectable, and `project_save`
    /// writes the paths the author typed — but rendering a frame refuses with this message
    /// instead of showing a blank beat, which is what the workbench's message bar shows.
    import_error: Option<String>,
    /// The tube for the current cue/look/raster.
    sim: Option<ScopeSim>,
    key: Option<ProjectTubeKey>,
    /// The beat whose frame is currently deposited in `sim` (a re-render of the same
    /// beat composites the cached energy instead of exposing the frame twice).
    deposited_beat: Option<f64>,
    /// The frame index of the last live block deposited in `sim` (issue #36): the tube
    /// resets at the start of a live run or when the producer rewinds, the way the graph
    /// path resets on a rewind.
    live_frame: Option<u64>,
}

/// What a project tube was built for. The look's **physics** is in the key (the phosphor
/// time constant and the slow tail feed `Beam::new`/`set_slow_decay`); `exposure`,
/// `bloom` and `halo` are not — they are composite parameters refreshed in place, the
/// same split the editor's `SimKey` makes (#45).
#[derive(Debug, Clone, PartialEq)]
struct ProjectTubeKey {
    profile: String,
    /// Index of the oscillation whose tube this is.
    osc: usize,
    res: u32,
    fs_bits: u64,
    slow_frac_bits: u64,
    slow_tau_bits: u64,
}

impl ProjectSession {
    fn open(path: &str) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        Self::parse(path, &text)
    }

    fn parse(path: &str, text: &str) -> Result<Self, String> {
        let project = parse_project(text)?;
        Self::from_project(path.to_string(), project)
    }

    /// Build a session from an already-validated project: resolve its asset paths against
    /// the document's directory, read every import once, bound the sample budget and
    /// compile the project engine. This is the tail of [`ProjectSession::parse`] without
    /// the file read/parse, so `project_save` can rebuild the open session in memory.
    fn from_project(path: String, project: Project) -> Result<Self, String> {
        // Import paths are the document's, not the process CWD's (issue #90): opened from
        // the workbench, `assets/logo.svg` used to be read against whatever directory the
        // app was launched from, so the badge cue compiled to empty geometry and the scope
        // showed a blob with no error at all. Resolve a copy against the file's own
        // directory — that is the project the engine compiles — and read every import once,
        // keeping the first failure for the render path to refuse with. `project` stays as
        // parsed, because `project_save` writes this one back and must not pin absolute
        // paths into the document.
        let mut resolved = project.clone();
        let base = Path::new(&path).parent().unwrap_or_else(|| Path::new(""));
        resolve_import_paths(&mut resolved, base);
        // The oscillation mixer beds follow the same asset rule: a relative `mix.path`
        // (`assets/bed.wav` in the showcase) is the document's, not the CWD's.
        resolve_mix_paths(&mut resolved, base);
        let import_error = check_imports(&resolved).err();
        // Issue #74: a cue's scan node may pin `n` (up to the spec's 65 536) and
        // `settings.resolution` is the budget the rest inherit; both are bounded by the
        // GUI's documented per-frame ceiling before the engine compiles them.
        bound_project_samples(&mut resolved, MAX_SAMPLES);
        // The built-in catalogue, i.e. the same registry `owb project render` uses
        // (`ProjectEngine::new`), so a beat renders the same pixels here and in the CLI.
        // An empty `path` is the untitled draft (`project_new`): it may hold zero cues,
        // so it compiles under the draft rule (`ProjectEngine::new_draft`); a document
        // on disk still validates strictly.
        let engine = if path.is_empty() {
            ProjectEngine::new_draft(&resolved)?
        } else {
            ProjectEngine::new(&resolved)?
        };
        Ok(Self {
            path,
            project,
            engine,
            import_error,
            sim: None,
            key: None,
            deposited_beat: None,
            live_frame: None,
        })
    }

    /// The workbench's default document (`project_new`): an untitled, empty project — no
    /// cues, no oscillations, `path` empty — so SEQ is usable before any `.owb` exists.
    /// SAVE picks a path and writes the first file (`project_save` with a real path
    /// validates strictly, so an empty project still cannot be written).
    fn new_draft() -> Result<Self, String> {
        Self::from_project(String::new(), Project::new("untitled"))
    }
}

/// The reply for an open document: cues, oscillations, trigger map and settings.
fn project_doc(session: &ProjectSession) -> Result<ProjectDoc, String> {
    let project = &session.project;
    let cues = project
        .cues
        .iter()
        .enumerate()
        .map(|(index, cue)| {
            let start_beat = project.cue_start_beats(index);
            let resolved = project.cue_oscillation(cue);
            let resolved_oscillation = resolved.map(|osc| osc.name.clone()).unwrap_or_default();
            let profile = resolved.map(|osc| osc.profile.clone()).unwrap_or_default();
            CueInfo {
                index,
                oscillation: cue.oscillation.clone(),
                scene: cue.scene.clone(),
                resolved_oscillation,
                start_beat,
                length_beats: cue.length_beats,
                end_beat: start_beat + cue.length_beats,
                transition_kind: transition_kind_name(cue.transition.kind).to_string(),
                transition_beats: cue.transition.span_beats(),
                transition_stored_beats: cue.transition.beats,
                transition_ease: ease_name(cue.transition.ease).to_string(),
                profile,
            }
        })
        .collect();
    let oscillations = project
        .oscillations
        .iter()
        .map(|osc| {
            let graph_json = osc
                .graph
                .to_json_pretty()
                .unwrap_or_else(|err| format!("{{\"error\": \"{err}\"}}"));
            OscInfo {
                name: osc.name.clone(),
                profile: osc.profile.clone(),
                motion: osc.motion.preset.label().to_string(),
                motion_period_beats: osc.motion.period_beats,
                motion_amp: osc.motion.amp,
                motion_phase: osc.motion.phase,
                motion_tracks: osc.motion.tracks.clone(),
                exposure: osc.look.exposure,
                bloom: osc.look.bloom,
                halo: osc.look.halo,
                slow_frac: osc.look.slow_frac,
                slow_tau_ms: osc.look.slow_tau_ms,
                mix: osc.mix.as_ref().map(MixInfo::from_mix),
                graph_json,
                nodes: osc.graph.nodes.len(),
                cc_bindings: osc.cc_bindings.clone(),
                tap_modulators: osc.tap_modulators.clone(),
                camera: osc.camera.as_ref().and_then(|c| serde_json::to_value(c).ok()),
                morph: osc.morph.as_ref().and_then(|m| serde_json::to_value(m).ok()),
                notes: osc.notes.clone(),
            }
        })
        .collect();
    let scenes = project
        .scenes
        .iter()
        .map(|scene| SceneInfo {
            name: scene.name.clone(),
            oscillation: scene.oscillation.clone(),
            params: scene.params.clone(),
            look: scene.look.as_ref().map(LookInfo::from_look),
            motion: scene.motion.as_ref().map(MotionInfo::from_motion),
        })
        .collect();
    Ok(ProjectDoc {
        path: session.path.clone(),
        name: project.name.clone(),
        bpm: project.bpm,
        meter: project.meter,
        clock: project.clock.clone(),
        looping: project.looping,
        // What the engine really renders, not the authored number: the compiled copy is
        // clamped to the GUI's sample ceiling (`bound_project_samples`), and `resolution`
        // (the frame budget) must agree with `samples_per_frame` rather than report a
        // value the workbench never scans. `project` keeps the authored value for
        // `project_save`'s write-back.
        resolution: session.engine.project().settings.resolution,
        preview_resolution: session.engine.project().settings.preview_resolution,
        total_beats: project.total_beats(),
        samples_per_frame: session.engine.samples_per_frame(),
        cues,
        oscillations,
        scenes,
        triggers: project.triggers.clone(),
        automation: project.automation.clone(),
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileInfo {
    pub name: String,
    pub fs: f64,
    pub phosphor_tau_ms: f64,
    pub exposure: f64,
    pub coupling: String,
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModuleInfo {
    pub kind: String,
    pub output: String,
    pub ports: Vec<String>,
    pub params: Vec<ParamInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ParamInfo {
    pub name: String,
    pub min: f64,
    pub max: f64,
    pub default: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BootInfo {
    pub version: String,
    pub profiles: Vec<ProfileInfo>,
    pub modules: Vec<ModuleInfo>,
    pub profile_log: bool,
}

fn profile_description(name: &str) -> &'static str {
    match name {
        "ideal-dc" => "All defects off — the reference virtual scope",
        "ac-soundcard-15.9hz" => "Consumer sound-card path: 15.9 Hz AC coupling + 20 kHz band",
        "tek-2205-like" => "Tektronix 2205-like analog bandwidth",
        "vectrex-like" => "Vector monitor class, 20 kHz deflection",
        "dso-xy-like" => "Acquisition DSO in XY mode (no phosphor)",
        _ => "",
    }
}

fn coupling_name(c: &owb_sim::Coupling) -> String {
    match c {
        owb_sim::Coupling::Dc => "dc".into(),
        owb_sim::Coupling::HighPass { corner_hz } => format!("high-pass {corner_hz} Hz"),
    }
}

/// Boot-time catalogue: profiles and registry modules for the UI.
pub fn boot_info() -> BootInfo {
    let profiles = ScopeProfile::presets()
        .into_iter()
        .map(|p| ProfileInfo {
            note: profile_description(&p.name).to_string(),
            coupling: coupling_name(&p.coupling),
            name: p.name,
            fs: p.fs,
            phosphor_tau_ms: p.phosphor_tau_ms,
            exposure: p.exposure,
        })
        .collect();
    let reg = catalog_registry();
    let modules = reg
        .kinds()
        .into_iter()
        .filter_map(|kind| reg.describe(kind))
        .map(|d| ModuleInfo {
            kind: d.kind,
            output: d.output.name().to_string(),
            ports: d
                .ports
                .iter()
                .map(|p| format!("{}:{}", p.name, p.ty.name()))
                .collect(),
            params: d
                .params
                .iter()
                .map(|p| ParamInfo {
                    name: p.name.to_string(),
                    min: p.min,
                    max: p.max,
                    default: p.default,
                })
                .collect(),
        })
        .collect();
    BootInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        profiles,
        modules,
        profile_log: std::env::var("OWB_GUI_PROFILE_LOG")
            .map(|p| !p.is_empty())
            .unwrap_or(false),
    }
}

fn import_kind_static(kind: &str) -> Option<&'static str> {
    match kind {
        "import-svg" => Some("import-svg"),
        "import-dxf" => Some("import-dxf"),
        "import-gcode" => Some("import-gcode"),
        "import-mesh" => Some("import-mesh"),
        "import-raster" => Some("import-raster"),
        "import-csv" => Some("import-csv"),
        _ => None,
    }
}

/// Instantiate every `import-*` node of `graph` once and report the first failure with
/// the node's id: the validation `ensure_plan` and `save_project` share, so a graph the
/// app writes is one it can also render.
fn check_graph_imports(graph: &Graph) -> Result<(), String> {
    for node in &graph.nodes {
        if let Some(kind) = import_kind_static(&node.kind) {
            let module = ImportModule::new(kind, node.text.clone());
            if let Some(err) = module.last_error() {
                return Err(format!("Import node {:?} failed: {err}", node.id));
            }
        }
    }
    Ok(())
}

/// The 12-slot identity transform the animation base starts from when a graph has no
/// `transform` node (or after a reset).
fn identity_xform() -> Vec<f64> {
    vec![0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]
}

/// Write `bytes` to `path` atomically (issue R4): the bytes go to a sibling temp file in
/// the same directory, which is then renamed over the target, so a failed or interrupted
/// write never truncates a document the user already had. The directory is created when
/// needed, and the temp file is removed on any error.
///
/// The body is `settings::save`'s pattern; this is the one helper the `.owb`, graph-JSON
/// and PNG writers share.
fn write_atomic(path: &str, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
    }
    let tmp = format!("{path}.tmp");
    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("write {tmp}: {e}"));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("replace {path}: {e}"));
    }
    Ok(())
}

fn encode_png_rgb(res: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut buf, res, res);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(rgb).map_err(|e| e.to_string())?;
        writer.finish().map_err(|e| e.to_string())?;
    }
    Ok(buf)
}

fn encode_png_gray(res: u32, gray: &[u8]) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut buf, res, res);
        enc.set_color(png::ColorType::Grayscale);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(gray).map_err(|e| e.to_string())?;
        writer.finish().map_err(|e| e.to_string())?;
    }
    Ok(buf)
}

/// Area-average a square energy buffer down to `dst_res` (used for the live
/// preview composite; the beam/state stays at full `src_res`).
///
/// The band edges are **integer** boundaries of a tiling: band `d` covers source rows
/// `[d·src/dst, (d+1)·src/dst)`, so the bands partition `0..src` exactly. (Rounding the
/// edges independently with `floor`/`ceil` made a fractional ratio count a boundary row
/// in two cells, which over-weighted that row and could push a cell past its source
/// average.)
fn downsample_energy(src: &[f64], src_res: usize, dst_res: usize) -> Vec<f64> {
    if dst_res == 0 || src_res == 0 || src.len() != src_res * src_res {
        return Vec::new();
    }
    if dst_res == src_res {
        return src.to_vec();
    }
    let mut out = vec![0.0f64; dst_res * dst_res];
    for dy in 0..dst_res {
        let y0 = (dy * src_res) / dst_res;
        let y1 = (((dy + 1) * src_res) / dst_res).max(y0 + 1).min(src_res);
        for dx in 0..dst_res {
            let x0 = (dx * src_res) / dst_res;
            let x1 = (((dx + 1) * src_res) / dst_res).max(x0 + 1).min(src_res);
            let mut sum = 0.0;
            let mut cnt = 0usize;
            for y in y0..y1 {
                let row = y * src_res;
                for x in x0..x1 {
                    sum += src[row + x];
                    cnt += 1;
                }
            }
            out[dy * dst_res + dx] = if cnt > 0 { sum / cnt as f64 } else { 0.0 };
        }
    }
    out
}

/// `Option<f64>` override → key bits, clamped to `lo..=hi` (#70). A non-finite value is
/// "not set" (the look builder keeps its default), so it keys as `None`; everything else
/// keys as the value the builder will actually use, so two out-of-range slider values that
/// clamp to the same look produce the same key.
fn clamp_option_bits(v: Option<f64>, lo: f64, hi: f64) -> Option<u64> {
    v.filter(|x| x.is_finite())
        .map(|x| x.clamp(lo, hi).to_bits())
}

impl Engine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuild only the render caches after a panic caught by `guarded` (issue R5).
    ///
    /// An unwind can leave the compiled plan, the simulator's planes or the raster buffers
    /// half-written, so those are dropped — but the open `.owb` document and every
    /// `set_param` value are plain state that holds no partial arithmetic: they must
    /// survive a bad job, so the Show keeps its cues and the Rack its controls and the
    /// next request simply recompiles and replays from scratch. The project session's
    /// tube (sim, key, deposited beat) is a render cache of its own and is dropped too;
    /// the parsed document and its compiled engine stay.
    pub fn reset_caches(&mut self) {
        self.graph_src = None;
        self.plan = None;
        self.base_xform = identity_xform();
        self.sim = None;
        self.sim_key = None;
        self.last_frame = None;
        self.last_anim = None;
        self.tables = None;
        self.rgb_buf.clear();
        self.crt_scratch_preview = CrtScratch::default();
        self.crt_scratch_pause = CrtScratch::default();
        self.last_image.clear();
        self.last_image_is_rgb = false;
        self.last_res = 0;
        self.last_image_frame = None;
        self.last_preview_downsampled = false;
        if let Some(session) = self.project.as_mut() {
            session.sim = None;
            session.key = None;
            session.deposited_beat = None;
            session.live_frame = None;
        }
    }

    /// Per-pixel CRT composite tables for `look` at `res`: the cached slot when it
    /// still matches (`CrtTables::matches` — resolution, curvature, vignette, corner
    /// radius, graticule), a fresh build otherwise.
    ///
    /// The tables depend only on the look's geometry, never on the frame, so the
    /// live preview, the pause composite and the full-res export share one build.
    /// One slot is deliberate: the GUI alternates between at most one preview raster
    /// and one full raster, so the steady states the audit measured (N preview
    /// frames, then a pause; N pause re-renders) each need exactly one build. A
    /// slot per raster would only pay off for a UI that flips sizes every frame and
    /// would hold every size's tables at once (2.6 MB at 256², 20 MB at 1024²).
    fn tables_for(&mut self, look: &CrtLook, res: u32) -> Arc<CrtTables> {
        Self::cached_tables(&mut self.tables, &mut self.tables_builds, look, res)
    }

    /// [`Engine::tables_for`] over split borrows, so a caller that already holds a
    /// borrow of another `Engine` field (the simulator, for `sim.look`) can use it.
    fn cached_tables(
        cache: &mut Option<CachedTables>,
        builds: &mut u64,
        look: &CrtLook,
        res: u32,
    ) -> Arc<CrtTables> {
        if let Some(cached) = cache {
            if cached.res == res && cached.tables.matches(look) {
                return Arc::clone(&cached.tables);
            }
        }
        let tables = Arc::new(CrtTables::build(look));
        *cache = Some(CachedTables {
            res,
            tables: Arc::clone(&tables),
        });
        *builds += 1;
        tables
    }

    /// Number of `CrtTables` builds this engine has done (observability, and the
    /// #28 tests' evidence that steady-state renders do not rebuild them).
    /// Builds inside `ScopeSim::render_rgb` (a fresh simulator's first frame) are
    /// the simulator's own and are not counted here.
    pub fn tables_builds(&self) -> u64 {
        self.tables_builds
    }

    /// `(preview, pause)` — the two composite scratch slots' [`CrtScratch::grows`]
    /// counters (issue #71): how many times each slot has (re)sized its planes.
    ///
    /// The slots are per raster, so a steady-state play/pause alternation must leave both
    /// counters alone after the first frame at each raster (1 and 1). One shared scratch
    /// bumped one of them on every flip.
    pub fn crt_scratch_grows(&self) -> (u64, u64) {
        (
            self.crt_scratch_preview.grows(),
            self.crt_scratch_pause.grows(),
        )
    }

    /// Compile the project graph if it changed. Importer failures are surfaced
    /// here as errors instead of silently rendering an empty node.
    ///
    /// `seed_params` gates the store seeding: the Rack graph is rebuilt from the
    /// parameter store on every frame (motion writes animated xform values into it), so
    /// seeding the store back from it would overwrite the user's parameters with an
    /// animated frame. Only a loaded `.owb` document / custom graph seeds the store.
    fn ensure_plan(&mut self, graph_src: &str, seed_params: bool) -> Result<(), String> {
        if self.graph_src.as_deref() == Some(graph_src) && self.plan.is_some() {
            return Ok(());
        }
        // A different graph is a different document: a manual transform override made for
        // the previous graph does not carry into it. A recompile of the same graph
        // (`graph_src` cleared by `reset_params` / `reset_caches`) keeps the overrides.
        if let Some(previous) = self.graph_src.as_deref() {
            if previous != graph_src {
                self.xform_overrides.clear();
            }
        }
        let mut graph = Graph::from_json(graph_src).map_err(|e| format!("Project JSON: {e}"))?;
        // Issue #74: a scan node's `n` is the frame's sample count whatever the graph
        // pinned (the spec allows 65 536, eight times the ceiling this UI documents), so
        // the graph is bounded — before it is compiled — by the one shared constant the
        // frame budget below also uses. A graph with `n = 0` or an n already inside the
        // ceiling is untouched, so its frames stay byte-identical.
        clamp_scan_samples(&mut graph, MAX_SAMPLES);
        let registry = catalog_registry();
        let mut plan = graph
            .compile(&registry)
            .map_err(|e| format!("Graph compile: {e}"))?;
        check_graph_imports(&graph)?;
        let mut base_xform = plan
            .params("xform")
            .map(|p| p.to_vec())
            .unwrap_or_else(identity_xform);
        // Carry manual `set_param` overrides across the compile: a write the user made
        // after a reset (or before the graph was compiled) is authoritative for its slot,
        // so neither the graph's authored value nor the `seed_params` re-seed below may
        // discard it.
        if plan.params("xform").is_some() {
            let mut overridden = false;
            for (id, slot) in params::XFORM_SLOTS {
                if !self.xform_overrides.contains(&slot) {
                    continue;
                }
                if let Some(value) = self.params.get(id) {
                    if let Some(cell) = base_xform.get_mut(slot) {
                        *cell = value;
                        overridden = true;
                    }
                }
            }
            if overridden {
                plan.set_params("xform", &base_xform)
                    .map_err(|e| format!("set transform: {e}"))?;
            }
        }
        self.base_xform = base_xform;
        // the compiled document seeds the GUI's parameter store, so `get_params`
        // reports the transform the graph actually carries. The document is the base; a
        // later manual `set_param` rides on top until a new graph replaces it.
        //
        // Only when the caller asks for it (`seed_params`): the Rack graph is rebuilt
        // from the store on every frame (motion writes animated xform values into it), so
        // seeding the store back from it would overwrite the user's parameters with an
        // animated frame. `base_xform` still comes from the compiled graph either way.
        // An id the user wrote by hand is skipped: the store already holds the override.
        if seed_params {
            for (id, slot) in params::XFORM_SLOTS {
                if self.xform_overrides.contains(&slot) {
                    continue;
                }
                if let Some(value) = self.base_xform.get(slot) {
                    let _ = self.params.set(id, *value);
                }
            }
        }
        self.plan = Some(plan);
        self.graph_src = Some(graph_src.to_string());
        // A new plan invalidates simulator *history* (different geometry), not the tube:
        // keep `self.sim` so `render_frame` can reset it in place instead of dropping its
        // 9 MB of planes and paying the first-touch page faults inside the replay (#46).
        self.sim_key = None;
        self.last_frame = None;
        self.last_anim = None;
        Ok(())
    }

    /// Every registry id with its current resolved value (`get_params`): the
    /// spec defaults until a compiled document or [`Engine::set_param`] writes one.
    pub fn params(&self) -> HashMap<String, f64> {
        self.params.snapshot()
    }

    /// Reset every parameter to its registry default and the live transform to the
    /// identity defaults (`base_xform`), dropping the cached plan so the next render
    /// recompiles from the request graph; returns the fresh snapshot (Rack reset).
    pub fn reset_params(&mut self) -> HashMap<String, f64> {
        self.params.reset();
        self.base_xform = identity_xform();
        self.xform_overrides.clear();
        // Leave the plan's params alone: clearing the cache key makes the next render
        // recompile from the request graph, which drops every `set_param` override.
        self.graph_src = None;
        self.plan = None;
        self.params.snapshot()
    }

    /// Set one parameter by id (`set_param`).
    ///
    /// An unknown id is an `Err` and changes nothing; a finite value is clamped by its
    /// registry spec and a non-finite one resolves to the default (`owb_params::resolve`).
    /// The resolved value is stored, returned, and — for the ids that name a slot of the
    /// compiled graph's `transform` node ([`params::XFORM_SLOTS`]) — written through to the
    /// live document: the animation base [`Engine::base_xform`] and the plan's node, so
    /// the next frame renders it.
    ///
    /// The write is all-or-nothing: the value is resolved against the spec and the plan
    /// node written **before** the store and `base_xform` change, so an `Err` leaves the
    /// engine exactly as it was. A slot written here is remembered in
    /// [`Engine::xform_overrides`] and survives a recompile of the same graph.
    ///
    /// Every other registry id is stored in the registry-backed [`params::ParamValues`]
    /// store, which the Rack's `rack_graph` builder and `get_params` read.
    pub fn set_param(&mut self, id: &str, value: f64) -> Result<f64, String> {
        let spec = params::spec(id).ok_or_else(|| format!("unknown parameter id {id:?}"))?;
        let resolved = owb_params::resolve(spec, value);
        let Some(slot) = params::xform_slot(id) else {
            self.params.set(id, resolved)?;
            return Ok(resolved);
        };
        // Build the candidate animation base first; the plan write is the only fallible
        // step left, so it runs before anything is committed.
        let mut candidate = self.base_xform.clone();
        while candidate.len() < 5 {
            candidate.push(match candidate.len() {
                0 | 1 | 2 => 0.0,
                _ => 1.0,
            });
        }
        if let Some(cell) = candidate.get_mut(slot) {
            *cell = resolved;
        }
        if let Some(plan) = self.plan.as_mut() {
            if let Some(mut p) = plan.params("xform").map(|p| p.to_vec()) {
                if let Some(cell) = p.get_mut(slot) {
                    *cell = resolved;
                    plan.set_params("xform", &p)
                        .map_err(|e| format!("set transform: {e}"))?;
                }
            }
        }
        self.params.set(id, resolved)?;
        self.base_xform = candidate;
        self.xform_overrides.insert(slot);
        Ok(resolved)
    }

    /// The simulator key for this request. Deliberately *not* keyed on `exposure`,
    /// `bloom` or `halo` (#45): those never reach `Beam::new`/`AnalogChain::new`, so
    /// keying on them only cost a sim rebuild plus a replay of frames 0..req.frame.
    ///
    /// `persistence` is keyed at the value the look builder clamps it to (#70) and the
    /// sample budget is keyed (#66): the budget is the frame's `n`, which is what the
    /// replay advances by and what the phosphor deposits are shaped by.
    fn sim_key(req: &RenderRequest, profile: &str, res: u32, look: &str) -> SimKey {
        SimKey {
            profile: profile.to_string(),
            look: look.to_string(),
            res,
            fs_bits: req.stream_fs.to_bits(),
            persistence: clamp_option_bits(req.persistence, 0.0, 0.5),
            samples: req.samples.clamp(1, MAX_SAMPLES),
        }
    }

    fn make_look(req: &RenderRequest, res: u32) -> CrtLook {
        let mut l = CrtLook {
            res,
            ..CrtLook::default()
        };
        if let Some(v) = req.exposure.filter(|v| v.is_finite()) {
            l.exposure = v.clamp(0.1, 12.0);
        }
        if let Some(v) = req.bloom.filter(|v| v.is_finite()) {
            l.bloom = v.clamp(0.0, 1.0);
        }
        if let Some(v) = req.halo.filter(|v| v.is_finite()) {
            l.halo = v.clamp(0.0, 0.5);
        }
        if let Some(v) = req.persistence.filter(|v| v.is_finite()) {
            l.slow_frac = v.clamp(0.0, 0.5);
        }
        l
    }

    fn build_sim(
        req: &RenderRequest,
        profile: &ScopeProfile,
        res: u32,
        look: &str,
    ) -> Result<ScopeSim, String> {
        let mut profile = profile.clone();
        profile.fs = req.stream_fs;
        profile.res = res;
        if look == "oracle" {
            return Ok(ScopeSim::new(&profile));
        }
        Ok(ScopeSim::with_look(&profile, Self::make_look(req, res)))
    }

    /// The opt-in fast-seek window for this request, in frames (issue #46).
    ///
    /// `ceil(τ · fps · ln(48 · slow_frac / 0.04))` frames, where `fps` is the frame rate the
    /// scanner runs at (`stream_fs / n`) and `τ` the longest time constant the tube
    /// carries: the slow phosphor tail when persistence is on, the fast phosphor decay
    /// otherwise, and the AC-coupling corner (`1 / 2π fc`) when the profile is high-pass
    /// coupled — that blocker's pole is carried state too, and a fast-only tube would
    /// otherwise get a window of one frame and an unsettled DC blocker.
    ///
    /// Everything older than `τ · ln 48` has decayed to ≤ 1/48 of the standing image; that
    /// residual is what the opt-in frame shows as a faint ghost of the dropped figure,
    /// measured at ≤ 4 LSB per channel (≤ 1 LSB for a static figure and at `τ · ln 255`).
    /// The window is clamped to `1..=max_tail` (the Settings **Replay tail** cap,
    /// default [`DEFAULT_SEEK_TAIL`], at most [`MAX_SEEK_TAIL`]), and a replay that was
    /// going to be shorter stays shorter.
    ///
    /// This form sizes the window from the request's sample budget; the render path uses
    /// [`Engine::seek_tail_n`] with the sample count the replayed frames really carry (#67).
    /// Kept for the #46 anchor test, which states the window for a budget that the graph
    /// agrees with.
    #[cfg(test)]
    fn seek_tail(req: &RenderRequest, profile: &ScopeProfile, look: &str, res: u32) -> u64 {
        let n = f64::from(req.samples.clamp(1, MAX_SAMPLES));
        Self::seek_tail_n(req, profile, look, res, n, DEFAULT_SEEK_TAIL)
    }

    /// The configured fast-seek window cap in frames: the Settings value, or
    /// [`DEFAULT_SEEK_TAIL`] when nothing has set it (issue #22).
    fn seek_tail_cap(&self) -> u64 {
        self.seek_tail_max.unwrap_or(DEFAULT_SEEK_TAIL)
    }

    /// Apply the Settings **Replay tail (frames)** value (issue #22): `0` is kept as an
    /// explicit "exact only" marker the frontend honours by never sending `fastSeek`; any
    /// other value is the cap of the look-derived tail window, clamped to `1..=MAX_SEEK_TAIL`.
    pub fn set_seek_tail(&mut self, frames: u32) {
        self.seek_tail_max = Some(u64::from(frames.clamp(1, MAX_SEEK_TAIL as u32)));
    }

    /// `seek_tail` with the frame rate taken from the sample count the replayed frames
    /// really carry (`f.n`, issue #67), not from `req.samples`.
    ///
    /// The replay advances at `dt = f.n / stream_fs` per frame, where `f.n` is the scan
    /// node's `n` — the request's budget only when `scan params[0] == 0`. A graph that pins
    /// `n` (e.g. `n = 400` with `samples = 1600`) runs `n_graph / n_req` times faster than
    /// the budget implies, so sizing the window from the budget replays `n_req / n_graph`
    /// times too few frames and the residual stops being a faint ghost.
    fn seek_tail_n(
        req: &RenderRequest,
        profile: &ScopeProfile,
        look: &str,
        res: u32,
        n: f64,
        max_tail: u64,
    ) -> u64 {
        let (tau_s, slow_frac) = if look == "scope" {
            let l = Self::make_look(req, res);
            let slow = if l.slow_frac > 0.0 {
                l.slow_tau_ms / 1000.0
            } else {
                0.0
            };
            ((l.phosphor_tau_ms / 1000.0).max(slow), l.slow_frac)
        } else {
            (profile.phosphor_tau_ms / 1000.0, 0.0)
        };
        let hp_tau = match profile.coupling {
            Coupling::HighPass { corner_hz } if corner_hz.is_finite() && corner_hz > 0.0 => {
                1.0 / (2.0 * std::f64::consts::PI * corner_hz)
            }
            _ => 0.0,
        };
        let tau = tau_s.max(hp_tau);
        // A heavier slow tail carries the dropped history proportionally further, so the
        // window grows with `ln(slow_frac / 0.04)`: the residual stays at the drift the
        // default look was measured at.
        let span = if slow_frac > 0.0 {
            FAST_SEEK_DECAY.ln() + (slow_frac / FAST_SEEK_REF_FRAC).ln()
        } else {
            FAST_SEEK_DECAY.ln()
        };
        let fps = req.stream_fs / n.max(1.0);
        let frames = (tau * fps * span.max(1.0)).ceil();
        if !frames.is_finite() || frames <= 0.0 {
            return 1;
        }
        (frames as u64).clamp(1, max_tail.clamp(1, MAX_SEEK_TAIL))
    }

    /// The sample count the frames of a replay really carry (issue #67): `f.n` of the last
    /// frame that replay will evaluate (`req.frame - 1`).
    ///
    /// Every frame of one request evaluates to the same `n` — it is either the request's
    /// budget (`scan params[0] == 0`) or a frozen scan parameter — so probing the frame
    /// before the target is enough, and the probe costs one evaluation only on the opt-in
    /// path where a replay is already due. `plan`'s nodes are pure functions of the frame
    /// context (`scan` is the only frame-dependent module), so the probe leaves no state
    /// the loop behind it can observe. Falls back to the budget when the probe cannot be
    /// evaluated — the loop itself will then return that error.
    fn replayed_frame_n(plan: &mut Plan, req: &RenderRequest, samples: u32) -> f64 {
        let probe = FrameCtx::new(req.frame.saturating_sub(1), samples, req.stream_fs);
        match plan.eval_frame(&probe) {
            Ok(f) if f.n > 0 => f64::from(f.n),
            _ => f64::from(samples),
        }
    }

    /// Times a simulator was rebuilt **in place** for a graph edit / tube change (issue
    /// #46), instead of being dropped and re-allocated.
    pub fn sim_resets(&self) -> u64 {
        self.sim_resets
    }

    /// Frames the last render replayed before compositing (issue #46): the full history
    /// from frame 0 on the default path, the opt-in stale-tail window with `fast_seek`.
    pub fn seek_frames(&self) -> u64 {
        self.seek_frames
    }

    /// Apply the built-in transform animation for this frame (`animate`: `off`, `sway`,
    /// `spin`, `pulse`) and the Rack's registry motion tracks (`motion_*`, evaluated at
    /// the frame's beat) to the graph's `transform` node. Always writes the base
    /// transform back first, so switching animation off restores the graph.
    ///
    /// The write goes through only when the compiled plan actually has a node named
    /// `xform`: a custom graph without one renders unchanged (the computed params are
    /// still reported). The animation math works on the `transform` node's 12-parameter
    /// set, padded from the module defaults (`tx, ty, rot_deg, sx, sy, tz, rx, ry, sz,
    /// sh_xy, sh_xz, sh_yz`).
    ///
    /// Returns the transform vector written to the plan and, for the `custom` preset
    /// only, the effective track bundle that produced it: that bundle is the
    /// [`Engine::last_anim`] key element of issue #67, and `None` for every other preset
    /// because their tracks are a pure function of the motion request fields the key
    /// already carries.
    fn apply_animation(
        &mut self,
        req: &RenderRequest,
    ) -> Result<(Vec<f64>, Option<Vec<MotionTrack>>), String> {
        let plan = self.plan.as_mut().ok_or("no compiled plan")?;
        let mut p = self.base_xform.clone();
        while p.len() < 5 {
            p.push(match p.len() {
                0 | 1 | 2 => 0.0,
                _ => 1.0,
            });
        }
        let loop_n = req.loop_frames.clamp(1, MAX_LOOP) as f64;
        let mut effective_tracks: Option<Vec<MotionTrack>> = None;
        let frame = req.frame as f64;
        let phase = 2.0 * std::f64::consts::PI * (frame / loop_n);
        match req.animate.as_str() {
            "sway" => {
                p[2] += 9.0 * phase.sin();
                p[1] += 0.018 * (2.0 * phase).sin();
                p[4] *= 1.0 + 0.04 * (phase + 0.7).sin();
            }
            "spin" => {
                p[2] += 360.0 * (frame % loop_n) / loop_n;
            }
            "pulse" => {
                let s = 0.86 + 0.14 * (0.5 + 0.5 * phase.cos());
                p[3] *= s;
                p[4] *= s;
            }
            _ => {}
        }
        // Rack motion tracks: evaluated per frame here instead of being baked into a
        // per-frame graph. The graph stays identical across frames, so `ensure_plan`
        // keeps the compiled plan and the simulator keeps its beam history (no reset +
        // replay from frame 0 on every frame; that was ~1 fps with a motion preset on).
        if let Some(raw_preset) = req.motion_preset {
            let preset_label = params::discrete_label(
                "motion.preset",
                params::resolve("motion.preset", raw_preset),
            )
            .unwrap_or("off");
            let preset = owb_project::rack::preset_for(preset_label);
            let motion_value = |raw: Option<f64>, id: &str| -> f64 {
                let v = match raw {
                    Some(v) => v,
                    None => params::spec(id).map_or(0.0, |s| s.default),
                };
                params::resolve(id, v)
            };
            let amp = motion_value(req.motion_amp, "motion.amp");
            let period = motion_value(req.motion_period_beats, "motion.period_beats");
            let motion_phase = motion_value(req.motion_phase, "motion.phase");
            let bpm = match req.bpm {
                Some(v) if v.is_finite() && v > 0.0 => v,
                _ => 120.0,
            };
            // The beat grid mirrors `owb_project::rack::rack_graph`: n is the scan node's
            // pinned sample count when it is >= 1, otherwise the request's frame budget.
            let scan_n = plan
                .params("scan")
                .and_then(|v| v.first())
                .copied()
                .unwrap_or(0.0);
            let n = if scan_n >= 1.0 {
                scan_n.round().max(1.0) as u32
            } else {
                req.samples.clamp(1, MAX_SAMPLES)
            };
            let beats_per_frame = (f64::from(n) / req.stream_fs) * (bpm / 60.0);
            let beat = req.frame as f64 * beats_per_frame;
            let tracks = match preset {
                owb_project::MotionPreset::Custom => req.motion_tracks.clone().unwrap_or_default(),
                _ => owb_project::motion::preset_tracks(preset, amp, period, motion_phase),
            };
            let writes = owb_project::motion::eval_tracks(&tracks, beat);
            if preset == MotionPreset::Custom {
                // Keep the bundle the frame was evaluated with as the animation key
                // element (issue #67): an edited `custom` bundle must rewind like a
                // motion parameter, not reuse the cached beam.
                effective_tracks = Some(tracks);
            }

            const XFORM_DEFAULTS: [f64; 12] =
                [0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0];
            let mut full = XFORM_DEFAULTS;
            let copy = p.len().min(full.len());
            full[..copy].copy_from_slice(&p[..copy]);
            for (id, value, mode) in writes {
                let Some(slot) = owb_project::motion::xform_index(&id) else {
                    continue;
                };
                if slot >= full.len() {
                    continue;
                }
                // `Add` is relative to the base transform value (the same base
                // `rack_graph` adds to), not to the previous frame's animated value.
                let base = self
                    .base_xform
                    .get(slot)
                    .copied()
                    .unwrap_or(XFORM_DEFAULTS[slot]);
                full[slot] = match mode {
                    owb_project::motion::TrackMode::Add => base + value,
                    owb_project::motion::TrackMode::Set => value,
                };
            }
            p = full.to_vec();
        }
        // Only a graph with a `transform` node can take the write: `Plan::set_params` is
        // an error for an unknown id, so an unguarded call failed every render of a graph
        // that names its transform differently (or has none).
        if let Some(cur) = plan.params("xform") {
            let same =
                cur.len() == p.len() && cur.iter().zip(&p).all(|(a, b)| (a - b).abs() < 1e-12);
            if !same {
                plan.set_params("xform", &p)
                    .map_err(|e| format!("set transform: {e}"))?;
            }
        }
        Ok((p, effective_tracks))
    }

    /// The preview request with the app's MIDI CC bindings applied at the tick.
    ///
    /// A Rack preview snapshot carries the registry values and the source the graph
    /// was built from (`ccValues`, `ccSource`, `ccMix`). At the top of every frame the
    /// bindings' resolved CC values replace those values and the Rack graph is rebuilt
    /// from them — the same graph the front end would get from `rack_graph`, without a
    /// round trip — so a bound knob reaches the frame within the next tick. The motion
    /// preset is forced off in the graph and the engine's per-frame motion fields carry
    /// the (possibly CC-bound) motion values. While CC messages keep arriving the
    /// request is fast-seeked; once they stop for 300 ms the exact replay runs on the
    /// next frame. `None` when the request does not opt in, no CC has been seen, or the
    /// graph cannot be rebuilt (the unmodified request is rendered then).
    fn cc_override_request(&self, req: &RenderRequest) -> Option<RenderRequest> {
        if !req.cc_apply {
            return None;
        }
        let cc = self.cc.as_ref()?;
        // The map is the bound CCs' resolved values plus the live OSC param writes
        // (issue #33); empty means nothing has moved yet, so the request is unchanged.
        let overrides = cc.overrides();
        if overrides.is_empty() {
            return None;
        }
        let mut values = req.cc_values.clone()?;
        for (id, value) in &overrides {
            values.insert(id.clone(), *value);
        }
        let source = req.cc_source.clone()?;
        let mut graph_values = values.clone();
        // The preview graph stays static: the engine's motion path evaluates the
        // preset tracks per frame from `motion_*` fields (see `previewRackGraphRequest`).
        graph_values.insert("motion.preset".to_string(), 0.0);
        let rack_req = owb_project::rack::RackRequest {
            source,
            values: graph_values,
            frame: 0,
            samples: req.samples,
            fs: req.stream_fs,
            bpm: req.bpm.unwrap_or(120.0),
            mix: req.cc_mix.clone(),
            tap_modulators: Vec::new(),
            motion_tracks: None,
        };
        let graph = owb_project::rack::rack_graph(&rack_req).ok()?;
        let json = graph.to_json().ok()?;
        let mut out = req.clone();
        out.graph = json;
        out.cc_apply = false;
        if out.motion_preset.is_some() {
            if let Some(v) = values.get("motion.preset") {
                out.motion_preset = Some(*v);
            }
        }
        if out.motion_amp.is_some() {
            if let Some(v) = values.get("motion.amp") {
                out.motion_amp = Some(*v);
            }
        }
        if out.motion_period_beats.is_some() {
            if let Some(v) = values.get("motion.period_beats") {
                out.motion_period_beats = Some(*v);
            }
        }
        if out.motion_phase.is_some() {
            if let Some(v) = values.get("motion.phase") {
                out.motion_phase = Some(*v);
            }
        }
        // The mixer's gains come from the same registry values the graph does: a CC bound
        // to `mix.gain_a` / `mix.gain_b` / `mix.xfade` / `mix.law` must move the frame the
        // way it moves the play thread (`rack_play::RackRunner::target_gains`), not just
        // the header echo. Same rule: `has_b` = a file bed is attached; `mute` zeroes all
        // four gains.
        if out.mix_shape.is_some() || out.mix_music.is_some() || out.music.is_some() {
            let mute = req.cc_mix.as_ref().is_some_and(|m| m.mute);
            let has_b = req
                .cc_mix
                .as_ref()
                .is_some_and(|m| m.source == MixSource::File);
            let gains = if mute {
                owb_dsp::mix::MixGains::new([0.0, 0.0], [0.0, 0.0])
            } else {
                owb_project::rack::mix_gains(&values, has_b)
            };
            out.mix_shape = Some(gains.shape);
            out.mix_music = Some(gains.music);
        }
        out.fast_seek = req.fast_seek || cc.is_moving(Duration::from_millis(300));
        Some(out)
    }

    /// Render one frame — advance, evaluate, composite, and wrap the image the way
    /// the caller's transport wants — and return the frame plus its telemetry.
    ///
    /// Shared by the JSON command ([`Engine::render`], which base64-encodes the
    /// frame into `png_base64`) and the binary preview command
    /// ([`Engine::render_raw_preview`], which ships the RGB8 bytes as-is behind a
    /// meta header). The frame bytes are identical either way.
    ///
    /// `lean` skips the work a live preview never shows (issue #29): the energy
    /// statistics pass over the full-raster energy buffer (0.67–2.5 ms/frame) and
    /// the debug sample payload (~12.8 KB/frame). `req.debug` is still honoured
    /// when `lean` is false.
    fn render_frame(&mut self, req: &RenderRequest, lean: bool) -> Result<FrameOut, String> {
        let overridden = self.cc_override_request(req);
        let req = overridden.as_ref().unwrap_or(req);
        let samples = req.samples.clamp(1, MAX_SAMPLES);
        let res = req.resolution.clamp(MIN_RES, MAX_RES);
        if !(req.stream_fs.is_finite() && req.stream_fs > 0.0) {
            return Err("stream_fs must be finite and positive".into());
        }
        // Issue #68: `frame` is the one request input with no natural small range, and
        // reaching it means evaluating every frame below it. Reject the request instead of
        // queueing an hours-long replay on the single render worker.
        if req.frame > MAX_FRAME {
            return Err(format!(
                "frame {} exceeds the ceiling of {MAX_FRAME} frames",
                req.frame
            ));
        }
        let look = match req.look.as_str() {
            "oracle" => "oracle",
            _ => "scope",
        };
        let preview_res = req.preview_resolution.unwrap_or(res).clamp(MIN_RES, res);
        let profile_name = req.profile.clone();
        let mut profile = ScopeProfile::by_name(&profile_name)
            .ok_or_else(|| format!("unknown profile {profile_name:?}"))?;
        profile.fs = req.stream_fs;
        profile.res = res;

        self.ensure_plan(&req.graph, req.seed_params)?;
        let (xform_params, motion_tracks) = self.apply_animation(req)?;
        let opt_bits = |v: Option<f64>| v.map(f64::to_bits).unwrap_or(u64::MAX);
        let anim_key = (
            req.animate.clone(),
            req.loop_frames,
            [
                opt_bits(req.motion_preset),
                opt_bits(req.motion_amp),
                opt_bits(req.motion_period_beats),
                opt_bits(req.motion_phase),
                opt_bits(req.bpm),
            ],
            motion_tracks,
        );
        if self
            .last_anim
            .as_ref()
            .map(|k| k != &anim_key)
            .unwrap_or(false)
        {
            // Animation mode/loop, a motion parameter or the `custom` track bundle
            // changed under the same graph: rewind state. Per-frame sway/motion values
            // are not a rewind trigger.
            self.sim = None;
            self.sim_key = None;
            self.last_frame = None;
        }
        self.last_anim = Some(anim_key);

        let key = Self::sim_key(req, &profile_name, res, look);
        let key_changed = self.sim_key.as_ref() != Some(&key);
        if key_changed
            || req.reset
            || self.last_frame.is_none()
            || req.frame < self.last_frame.unwrap_or(0)
        {
            // Rebuild the tube **in place** (issue #46). A graph edit, a profile/raster
            // change or a rewind all want zeroed phosphor and analog state, but the same
            // planes: `ScopeSim::reset_for` is bit-for-bit `with_look`/`new` (owb-sim test
            // `issue_46_reset_sim_matches_fresh_sim`) without the 9 MB allocation, and the
            // replayed frames then write warm pages instead of faulting new ones in.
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
        let already_current = self.last_frame == Some(req.frame);

        // Look-only changes (#45): `exposure`/`bloom`/`halo` are CRT composite parameters,
        // not simulator state, so they are not in `sim_key` and must not rebuild the sim or
        // replay frames. Refresh the look in place on every scope render instead. One
        // refresh covers every consumer of `sim.look`: `ScopeSim::render_rgb` (this frame's
        // composite), the `already_current` pause composite below, and `save_last_png`'s
        // full-res re-composite of a downsampled preview. It is cheap because the look is
        // built for the composite raster (`res`) and `CrtTables::matches` does not key on
        // exposure/bloom/halo, so the cached tables still serve the new values.
        // The oracle path (`ScopeSim::new`) keeps `look == None` untouched.
        if look == "scope" {
            let refreshed = Self::make_look(req, res);
            if let Some(sim) = self.sim.as_mut() {
                sim.look = Some(refreshed);
            }
        }

        // CRT composite tables for this request (#28). They are frame-independent,
        // so build them once per (look geometry, raster) and reuse: the preview path
        // would otherwise rebuild the 256² tables on every frame and the pause path
        // the 512²/1024² tables on every pause (perf-audit-round2 P0). Computed
        // before the block below borrows `plan`/`sim` mutably, because filling the
        // cache needs `&mut self`.
        let preview_tables: Option<(CrtLook, Arc<CrtTables>)> =
            if look == "scope" && req.preview && preview_res < res {
                let preview_look = Self::make_look(req, preview_res);
                let tables = self.tables_for(&preview_look, preview_res);
                Some((preview_look, tables))
            } else {
                None
            };
        // Pause / full-res composite: only the `already_current` branch composites
        // from the cached beam state, so only that branch needs full-res tables.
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
        // Which scratch slot this frame's composite writes through (issue #71). One slot per
        // raster: the live preview composites at `preview_res` and the pause composite at
        // `res`, and `CrtScratch::prepare` is a no-op for a raster a scratch already holds, so
        // each slot sizes its planes once instead of the pair re-sizing one shared scratch on
        // every play/pause flip (~2.3 MB of `lum` + bloom + /8 planes at 512²).
        let preview_composite = preview_tables.is_some();

        // ---- replay the skipped frames and evaluate the target frame (issue R9) ----
        // Transactional: an error here can leave the simulator holding frames the request
        // deposited. On any `Err` the simulator key is dropped so the next request resets
        // the tube and replays from 0 instead of double-exposing a partial history.
        let start = self.last_frame.map(|k| k + 1).unwrap_or(0);
        let seek_cap = self.seek_tail_cap();
        let replayed = {
            let plan = self.plan.as_mut().ok_or("no compiled plan")?;
            let sim = self.sim.as_mut().ok_or("no simulator")?;
            Self::replay_and_eval(
                plan, sim, req, &profile, look, res, samples, start, seek_cap,
            )
        };
        let (frame, seek_frames, advance_ms, eval_ms) = match replayed {
            Ok(out) => out,
            Err(err) => {
                self.sim_key = None;
                self.last_frame = None;
                self.last_anim = None;
                return Err(err);
            }
        };
        let mut frame = frame;
        self.seek_frames = seek_frames;

        // The mixer (`music` / `mixShape` / `mixMusic` / `mixFrame`): channel A (the
        // graph) is scaled by `mixShape`, and a bed (`music`) is summed through the same
        // `mix_into` the Show preview and the live runner run. A request with none of the
        // fields skips this block, so the default path is unchanged; `[0, 0]` pairs give
        // the muted flat trace.
        if req.music.is_some() || req.mix_shape.is_some() || req.mix_music.is_some() {
            let music_gain = req
                .mix_music
                .unwrap_or(if req.music.is_some() { [1.0, 1.0] } else { [0.0, 0.0] });
            let gains = owb_dsp::mix::MixGains::new(
                req.mix_shape.unwrap_or([1.0, 1.0]),
                music_gain,
            )
            .sanitised();
            if let Some(path) = req.music.as_deref() {
                let k = req.mix_frame.unwrap_or(req.frame);
                let bed = music_bed_for(&mut self.music_bed, path)?;
                owb_dsp::mix::mix_into(&mut frame.xy, bed.frame(k, frame.n), gains);
            } else {
                for (i, x) in frame.xy.iter_mut().enumerate() {
                    *x *= gains.shape[i % 2];
                }
            }
        }

        // ---- composite and encode ----
        let composed = {
            let plan = self.plan.as_mut().ok_or("no compiled plan")?;
            let sim = self.sim.as_mut().ok_or("no simulator")?;
            let t_crt = Instant::now();
            let composite_res;
            let is_rgb;
            {
                // Every composite writes into the engine's one raster buffer (issue #46 /
                // #51): a frame now allocates no image at all (786 KB at 512², 3 MB at
                // 1024²), and the CRT planes come from the preview / pause scratch slots
                // (issue #71) or the sim's own.
                let out = &mut self.rgb_buf;
                // The composite's planes live in the slot for this raster (issue #71).
                let scratch = if preview_composite {
                    &mut self.crt_scratch_preview
                } else {
                    &mut self.crt_scratch_pause
                };
                if look == "oracle" {
                    composite_res = res;
                    is_rgb = false;
                    if already_current {
                        // Re-render of the same frame (e.g. UI tweak): reuse the
                        // beam state instead of depositing the frame twice.
                        out.clear();
                        out.resize((res * res) as usize, 0);
                        sim.beam.tonemap_into(out);
                    } else {
                        sim.render_into(&frame, out);
                    }
                } else if let Some((preview_look, tables)) = preview_tables.as_ref() {
                    // Live preview: keep the beam/analog state at the full raster
                    // and composite only the CRT look at `preview_res` from a
                    // downsampled energy buffer. Pausing then needs no replay.
                    if !already_current {
                        let out = sim.chain.process(&frame);
                        let dt = frame.n as f64 / sim.fs;
                        sim.beam.process_gated(&out.xy, out.z.as_deref(), out.n, dt);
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
                        // Re-render of the same frame (e.g. UI tweak): composite the
                        // cached beam state with the cached tables.
                        match pause_tables.as_ref() {
                            Some((look, tables)) => {
                                look.render_with_into(tables, sim.beam.energy(), out, scratch)
                            }
                            None => {
                                let look = sim.look.clone().unwrap_or_else(|| CrtLook {
                                    res,
                                    ..CrtLook::default()
                                });
                                let tables = CrtTables::build(&look);
                                look.render_with_into(&tables, sim.beam.energy(), out, scratch);
                            }
                        }
                    } else {
                        sim.render_rgb_into(&frame, out);
                    }
                }
            }
            let image: &[u8] = &self.rgb_buf;
            // Energy statistics feed the paused inspector only, so a lean (live
            // preview) render skips the full-raster sum/peak/lit pass entirely
            // (issue #29, perf-audit-round2 P3).
            let stats = if lean {
                None
            } else {
                let energy = sim.beam.energy();
                let sum = energy.iter().sum::<f64>();
                let peak = energy.iter().copied().fold(0.0f64, f64::max);
                let lit = if energy.is_empty() {
                    0.0
                } else {
                    energy.iter().filter(|&&e| e > 1e-6).count() as f64 / energy.len() as f64
                };
                Some((sum, peak, lit))
            };
            let crt_ms = t_crt.elapsed().as_secs_f64() * 1000.0;
            let preview = req.preview && is_rgb;
            let t_enc = Instant::now();
            let encoded = if is_rgb {
                if preview {
                    // Raw RGB8 for live preview: WebKit's image decode path cost
                    // ~75 ms/frame in software, dwarfing the CRT render.
                    Ok(image.to_vec())
                } else {
                    encode_png_rgb(composite_res, image)
                }
            } else {
                encode_png_gray(res, image)
            };
            let encode_ms = t_enc.elapsed().as_secs_f64() * 1000.0;
            let order = plan
                .order()
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<String>>();
            let sink = plan.sink().to_string();
            let nodes = plan.len();
            (
                composite_res,
                is_rgb,
                preview,
                stats,
                crt_ms,
                encode_ms,
                encoded,
                order,
                sink,
                nodes,
            )
        };
        let (composite_res, is_rgb, preview, stats, crt_ms, encode_ms, encoded, order, sink, nodes) =
            composed;
        let png_bytes = match encoded {
            Ok(bytes) => bytes,
            Err(err) => {
                // Same transactional rule as the replay: the frames of this request are
                // already in the simulator, so force a reset on the next one.
                self.sim_key = None;
                self.last_frame = None;
                self.last_anim = None;
                return Err(err);
            }
        };
        let render_ms = eval_ms + crt_ms + encode_ms;
        self.last_frame = Some(req.frame);
        // The raster buffer is reused next frame, so the export copy keeps its own
        // allocation (written, not reallocated: `last_image` only ever grows).
        self.last_image.clear();
        self.last_image.extend_from_slice(&self.rgb_buf);
        self.last_image_is_rgb = is_rgb;
        self.last_res = composite_res;
        // The export's identity (issue #72): the frame this raster belongs to, so a PNG job
        // that reaches the head of the queue after a later frame rendered can be refused
        // instead of writing a picture the user never saw.
        self.last_image_frame = Some(req.frame);
        self.last_preview_downsampled = preview && composite_res < res;

        let debug = if req.debug && !lean {
            Some(DebugData {
                n: frame.n,
                xy: frame.xy.clone(),
                z: frame.z.clone(),
                seam_jump: frame.seam_jump(),
            })
        } else {
            None
        };
        Ok(FrameOut {
            bytes: png_bytes,
            rgb: is_rgb,
            preview,
            width: composite_res,
            height: composite_res,
            frame_index: req.frame,
            frame_n: frame.n,
            stream_fs: req.stream_fs,
            scope_fps: req.stream_fs / f64::from(frame.n),
            render_ms,
            eval_ms,
            crt_ms,
            encode_ms,
            advance_ms,
            nodes,
            sink,
            order,
            profile: profile_name,
            look: look.to_string(),
            sim_resolution: res,
            xform_params,
            stats,
            debug,
        })
    }

    /// Advance the simulator through the skipped frames and evaluate the target frame —
    /// the replay half of [`Engine::render_frame`], separated so an evaluation error is
    /// handled transactionally by the caller (the tube may hold a partial history).
    ///
    /// Returns the target `Frame`, the frames replayed, and the advance/eval timings, ms.
    #[allow(clippy::too_many_arguments)]
    fn replay_and_eval(
        plan: &mut Plan,
        sim: &mut ScopeSim,
        req: &RenderRequest,
        profile: &ScopeProfile,
        look: &str,
        res: u32,
        samples: u32,
        start: u64,
        seek_cap: u64,
    ) -> Result<(Frame, u64, f64, f64), String> {
        // Issue #46, opt-in only: when a replay is needed anyway, begin it at the
        // oldest frame whose phosphor trace is still visible instead of frame 0. The
        // window is never longer than the replay that was already due (`max(start)`)
        // and never shorter than nothing, so the default path (`fast_seek == false`)
        // is exactly the full replay.
        //
        // #69: `reset` zeroes the tube *and* the history, so the replay it owes is
        // frames 0..frame — a tail of a zeroed tube is not the same picture. #67: the
        // window is sized from the sample count the replayed frames actually carry
        // (`f.n`, which the graph may pin), not from `req.samples`.
        let seek_start = if req.fast_seek && !req.reset && start < req.frame {
            let frame_n = Self::replayed_frame_n(plan, req, samples);
            start.max(req.frame.saturating_sub(Self::seek_tail_n(
                req, profile, look, res, frame_n, seek_cap,
            )))
        } else {
            start
        };
        let advance_start = Instant::now();
        // Advance through skipped frames without compositing so seeking and
        // loop restarts preserve the stateful analog chain + phosphor.
        for k in seek_start..req.frame {
            let ctx = FrameCtx::new(k, samples, req.stream_fs);
            let f = plan
                .eval_frame(&ctx)
                .map_err(|e| format!("frame {k}: {e}"))?;
            if f.n == 0 {
                return Err(format!("frame {k} holds no samples"));
            }
            let out = sim.chain.process(&f);
            let dt = f.n as f64 / sim.fs;
            sim.beam.process_gated(&out.xy, out.z.as_deref(), out.n, dt);
        }
        let seek_frames = req.frame.saturating_sub(seek_start);
        let advance_ms = advance_start.elapsed().as_secs_f64() * 1000.0;
        let t_eval = Instant::now();
        let ctx = FrameCtx::new(req.frame, samples, req.stream_fs);
        let frame = plan
            .eval_frame(&ctx)
            .map_err(|e| format!("frame {}: {e}", req.frame))?;
        if frame.n == 0 {
            return Err(format!("frame {} holds no samples", req.frame));
        }
        let eval_ms = t_eval.elapsed().as_secs_f64() * 1000.0;
        Ok((frame, seek_frames, advance_ms, eval_ms))
    }

    /// The JSON command's render: every frame (preview or not) comes back as
    /// `png_base64` in [`RenderResponse`], with the energy statistics and the debug
    /// payload. Used for pause, export and the oracle view; the live RGB preview
    /// goes through [`Engine::render_raw_preview`] instead (issue #29).
    pub fn render(&mut self, req: &RenderRequest) -> Result<RenderResponse, String> {
        let total_start = Instant::now();
        let out = self.render_frame(req, false)?;
        let image_bytes = out.bytes.len();
        let png_base64 = base64::engine::general_purpose::STANDARD.encode(&out.bytes);
        let total_ms = total_start.elapsed().as_secs_f64() * 1000.0;
        let (energy_sum, energy_peak, lit_fraction) = out.stats.unwrap_or_default();
        Ok(RenderResponse {
            png_base64,
            mime: if out.preview {
                "image/x-rgb"
            } else {
                "image/png"
            }
            .to_string(),
            width: out.width,
            height: out.height,
            rgb: out.rgb,
            frame_index: out.frame_index,
            frame_n: out.frame_n,
            stream_fs: out.stream_fs,
            scope_fps: out.scope_fps,
            total_ms,
            render_ms: out.render_ms,
            eval_ms: out.eval_ms,
            crt_ms: out.crt_ms,
            encode_ms: out.encode_ms,
            advance_ms: out.advance_ms,
            nodes: out.nodes,
            sink: out.sink,
            order: out.order,
            profile: out.profile,
            look: out.look,
            resolution: out.width,
            image_bytes,
            preview: out.preview,
            sim_resolution: out.sim_resolution,
            xform_params: out.xform_params,
            energy_sum,
            energy_peak,
            lit_fraction,
            debug: out.debug,
            warnings: Vec::new(),
        })
    }

    /// The binary preview command's render (issue #29): the same frame the JSON
    /// path produces, but returned as `[u32 LE meta_len][meta JSON][RGB8 bytes]`
    /// with no base64 and — when `req.preview` — no energy statistics and no debug
    /// payload. The frontend blits the bytes into a cached `ImageData`; the meta
    /// header carries the per-frame telemetry the OSD needs.
    ///
    /// `preview` is an **RGB8-only** contract (issue #76): `preview: true` promises
    /// `mime: "image/x-rgb"` and `width * height * 3` bytes, so a preview request for the
    /// grayscale oracle look — which has no RGB composite — is rejected here instead of being
    /// answered with a PNG in the same frame slot (a payload type the client cannot see coming
    /// under a `preview` flag it set). Oracle frames belong on the JSON `render` command, which
    /// returns `image/png` and says so in `mime`.
    pub fn render_raw_preview(&mut self, req: &RenderRequest) -> Result<Vec<u8>, String> {
        if req.preview && req.look == "oracle" {
            return Err(
                "render_raw: `preview` returns raw RGB8 and the oracle look has no RGB \
                 composite — ask for look `scope`, or call the `render` command for the \
                 grayscale PNG"
                    .to_string(),
            );
        }
        let total_start = Instant::now();
        let out = self.render_frame(req, req.preview)?;
        let total_ms = total_start.elapsed().as_secs_f64() * 1000.0;
        let (energy_sum, energy_peak, lit_fraction) = match out.stats {
            Some((sum, peak, lit)) => (Some(sum), Some(peak), Some(lit)),
            None => (None, None, None),
        };
        let image_bytes = out.bytes.len();
        let meta = RawMeta {
            mime: if out.preview {
                "image/x-rgb"
            } else {
                "image/png"
            }
            .to_string(),
            rgb: out.rgb,
            preview: out.preview,
            width: out.width,
            height: out.height,
            resolution: out.width,
            sim_resolution: out.sim_resolution,
            frame_index: out.frame_index,
            frame_n: out.frame_n,
            stream_fs: out.stream_fs,
            scope_fps: out.scope_fps,
            total_ms,
            render_ms: out.render_ms,
            eval_ms: out.eval_ms,
            crt_ms: out.crt_ms,
            encode_ms: out.encode_ms,
            advance_ms: out.advance_ms,
            nodes: out.nodes,
            sink: out.sink,
            order: out.order,
            profile: out.profile,
            look: out.look,
            image_bytes,
            xform_params: out.xform_params,
            energy_sum,
            energy_peak,
            lit_fraction,
            debug: out.debug,
        };
        let meta_json = serde_json::to_vec(&meta).map_err(|e| format!("preview meta JSON: {e}"))?;
        let meta_len = u32::try_from(meta_json.len())
            .map_err(|_| "preview meta JSON exceeds the 4-byte length header".to_string())?;
        // Header + meta + frame, one allocation, no base64 and no JSON wrapper
        // around the pixels (the WebKit profile's `WTF::base64DecodeToString`).
        let mut payload = Vec::with_capacity(4 + meta_json.len() + out.bytes.len());
        payload.extend_from_slice(&meta_len.to_le_bytes());
        payload.extend_from_slice(&meta_json);
        payload.extend_from_slice(&out.bytes);
        Ok(payload)
    }

    /// Write the last rendered raster (or its full-raster re-composite) as a PNG, whatever
    /// frame the worker holds now.
    ///
    /// This job runs at the head of the worker queue, so by the time it executes the engine may
    /// hold a *later* frame than the one the user saw (a playback or coalesced-edit render
    /// already queued ahead of the export). Callers that know which frame is on screen should
    /// use [`Engine::save_last_png_for`], which refuses that mismatch (issue #72).
    pub fn save_last_png(&mut self, path: &str) -> Result<(), String> {
        self.save_last_png_for(path, None)
    }

    /// [`Engine::save_last_png`] pinned to the frame the client saw (issue #72).
    ///
    /// `expect_frame` is the frame index the caller believes is on screen — the `frameIndex` of
    /// the reply that drew it. When it does not match the raster the worker holds, the export is
    /// refused with an error naming both frames and **nothing is written**, instead of exporting
    /// a later frame the user never looked at.
    pub fn save_last_png_for(
        &mut self,
        path: &str,
        expect_frame: Option<u64>,
    ) -> Result<(), String> {
        if self.last_image.is_empty() {
            return Err("no rendered frame to export yet".into());
        }
        if let Some(expect) = expect_frame {
            if self.last_image_frame != Some(expect) {
                return Err(match self.last_image_frame {
                    Some(have) => format!(
                        "the frame on screen changed before the export ran: asked for frame \
                         {expect}, the worker now holds frame {have} (a newer render reached the \
                         queue first) — export refused, nothing was written; pause and export again"
                    ),
                    None => format!(
                        "the render worker holds no frame index to export as frame {expect} — \
                         export refused, nothing was written"
                    ),
                });
            }
        }
        let png = if self.last_preview_downsampled {
            // Re-composite the live preview's current simulator state at the
            // full raster so export stays full-resolution without a re-advance.
            // The tables are the same ones the pause composite uses (the full
            // raster and the look geometry did not change), so a pause-then-save
            // export rebuilds nothing; a save straight from preview builds the
            // full-res tables once.
            //
            // #72: the frame identity above guarantees this state is the frame the
            // user saw, so the re-composite cannot disagree with the `last_image` preview
            // they looked at.
            let sim = self.sim.as_ref().ok_or("no simulator state to export")?;
            let look = sim.look.clone().unwrap_or_else(|| CrtLook {
                res: sim.res,
                ..CrtLook::default()
            });
            let energy = sim.beam.energy();
            if energy.len() != (look.res as usize) * (look.res as usize) {
                return Err("simulator energy buffer does not match full raster".into());
            }
            let tables =
                Self::cached_tables(&mut self.tables, &mut self.tables_builds, &look, look.res);
            let rgb = look.render_with(&tables, energy);
            encode_png_rgb(look.res, &rgb)?
        } else if self.last_image_is_rgb {
            encode_png_rgb(self.last_res, &self.last_image)?
        } else {
            encode_png_gray(self.last_res, &self.last_image)?
        };
        write_atomic(path, &png)
    }

    // ------------------------------------------------------------------------
    // Project workbench (#30). The document lives here, on the render worker,
    // because `ProjectEngine` owns compiled `Plan`s: `project_open` /
    // `project_save` hand the UI a plain summary and `project_frame_raw`
    // renders any beat through the same `ScopeSim` + `CrtTables` as the editor.

    /// Install the default untitled document (`project_new`): SEQ opens on it when no
    /// `.owb` is open, so the cue field (`+ OSC`, `IMPORT .osc`, `+ CUE`) is live and SAVE
    /// can write the first file. It has no cues and no oscillations; any open project —
    /// a document or an earlier draft — is replaced.
    pub fn project_new(&mut self) -> Result<ProjectDoc, String> {
        let session = ProjectSession::new_draft()?;
        let doc = project_doc(&session)?;
        self.project = Some(session);
        Ok(doc)
    }

    /// Read a graph document back into registry values (`graph_read_params`): the
    /// inverse of `owb_project::rack::rack_graph`, used when the Rack adopts the SEQ
    /// oscillation selected on a cue.
    ///
    /// Every registry id with a graph slot in the document, plus `warp.kind` from the first
    /// warp node's kind, is read through `owb_project::rack::graph_values`; ids with no node
    /// here are left out of the map. The source node (`text` or `import-…`) is reported as
    /// [`RackSeedSource`]. The document must parse; it is not compiled — a missing import is
    /// the renderer's error, not the load's.
    pub fn graph_read_params(&self, graph_src: &str) -> Result<RackSeed, String> {
        let graph = Graph::from_json(graph_src).map_err(|e| format!("Project JSON: {e}"))?;
        let values = owb_project::rack::graph_values(&graph);
        let source = match owb_project::rack::source_node_index(&graph).map(|i| &graph.nodes[i]) {
            Some(n) if n.kind == "text" => RackSeedSource {
                mode: "text".into(),
                text: n.text.clone(),
                node_kind: "text".into(),
            },
            Some(n) => RackSeedSource {
                mode: "file".into(),
                text: n.text.clone(),
                node_kind: n.kind.clone(),
            },
            None => RackSeedSource::default(),
        };
        Ok(RackSeed { values, source })
    }

    /// Open a `.owb` document (`project_open`), replacing any open project.
    ///
    /// Parse errors are `owb_project::parse_project`'s own messages (they name the
    /// offending cue/oscillation/trigger); the document is only installed once it
    /// parses, validates and compiles, so a broken file leaves the old one open.
    pub fn project_open(&mut self, path: &str) -> Result<ProjectDoc, String> {
        let session = ProjectSession::open(path)?;
        let doc = project_doc(&session)?;
        self.project = Some(session);
        Ok(doc)
    }

    /// Apply `edits` to the open document, validate, write it, and re-open the file
    /// (`project_save`), so the reply is exactly what the file now holds — the save
    /// *is* the round trip.
    ///
    /// `to_project_json` validates before any byte is written: an invalid edit (bpm out
    /// of 20..=300, a trigger naming no cue, a transition longer than its cue, …) is an
    /// error and the file is untouched.
    pub fn project_save(&mut self, path: &str, edits: &ProjectEdits) -> Result<ProjectDoc, String> {
        let mut project = {
            let session = self.project.as_ref().ok_or("no project open")?;
            session.project.clone()
        };
        // Cue/scene ops validate on every step (an invalid one changes nothing) and run
        // before the flat fields so a removed/reordered cue is reflected in `cue_length_beats`.
        for op in &edits.ops {
            apply_project_edit(&mut project, op)?;
        }
        if let Some(bpm) = edits.bpm {
            project.bpm = bpm;
        }
        if let Some(looping) = edits.looping {
            project.looping = looping;
        }
        if let Some(lengths) = &edits.cue_length_beats {
            if lengths.len() != project.cues.len() {
                return Err(format!(
                    "cue lengths: {} values for {} cues",
                    lengths.len(),
                    project.cues.len()
                ));
            }
            for (cue, length) in project.cues.iter_mut().zip(lengths) {
                cue.length_beats = *length;
            }
        }
        if let Some(triggers) = &edits.triggers {
            project.triggers = triggers.clone();
        }
        // An empty `path` is the untitled draft (`project_new`): there is no file to
        // write, so the edit lands in memory and the reply is the rebuilt document. A
        // draft may hold zero cues (`validate_draft`); a real `.owb` below goes through
        // `to_project_json`, which refuses an empty project.
        if path.is_empty() {
            project.validate_draft()?;
            let draft = ProjectSession::from_project(String::new(), project)?;
            let doc = project_doc(&draft)?;
            self.project = Some(draft);
            return Ok(doc);
        }
        let text = to_project_json(&project)?;
        write_atomic(path, text.as_bytes())?;
        // The open session's own file: rebuild the session from the project already in
        // memory (no disk re-read, no JSON re-parse). A save-as to another path still
        // re-opens the written file.
        let same_path = self
            .project
            .as_ref()
            .is_some_and(|session| session.path == path);
        let reopened = if same_path {
            ProjectSession::from_project(path.to_string(), project)?
        } else {
            ProjectSession::open(path)?
        };
        let doc = project_doc(&reopened)?;
        self.project = Some(reopened);
        Ok(doc)
    }

    /// The open project, for `project_trigger` (the #31 wiring point).
    pub fn project(&self) -> Option<&Project> {
        self.project.as_ref().map(|session| &session.project)
    }

    /// Preview-only transport override for the open document's engine: bpm and loop
    /// from the SEQ deck before SAVE (the file and the parsed document stay as read;
    /// `project_save` writes the deck's values when the user saves).
    pub fn project_transport(&mut self, bpm: f64, looping: bool) -> Result<(), String> {
        let Some(session) = self.project.as_mut() else {
            return Err("project: no document is open".to_string());
        };
        session.engine.set_transport(bpm, looping)
    }

    /// Render one beat of the open project to its RGB8 image and metadata — the body
    /// [`Engine::project_frame_raw`] wraps, and the frame the preview thread pushes
    /// through its RGBA8 transport (`preview.rs`).
    ///
    /// Composition is the editor's, not a second one:
    ///
    /// 1. `ProjectEngine::frame_at(beat)` gives the `Frame` (cue, transition amount,
    /// motion and scanner frame index — the same call `owb project render` makes).
    /// 2. The tube is the **incoming cue's** oscillation look (`OscLook::to_crt_look`),
    /// i.e. the "look of the cue that owns the beat" rule of `docs/project.md` §5,
    /// and the profile is the project's render profile (the first cue's oscillation
    /// profile) unless the request overrides it — `owb project render`'s rule.
    /// 3. The frame is deposited into the cue's `ScopeSim` (`chain.process` +
    /// `beam.process_gated`), and the look composites the beam energy with the
    /// engine's cached `CrtTables` — the editor's preview path, byte for byte.
    ///
    /// `req.reset` (or a cue/look/raster change) builds a fresh tube and deposits this
    /// one frame: that is the single-exposure frame `owb project render --out` writes,
    /// so a paused/scrubbed beat is pixel-identical to the CLI's render of that beat.
    /// Playback sends `reset: false`, so the phosphor carries from beat to beat exactly
    /// as `owb project render --video` does while a cue's look is unchanged.
    pub fn project_frame_image(
        &mut self,
        req: &ProjectRenderRequest,
    ) -> Result<(Vec<u8>, ProjectFrameMeta), String> {
        self.project_frame_from(req, None)
    }

    /// The live show's published post-mix block (issue #36): deposit the block's `xy`
    /// in the document's own tube — the frame the live thread fed the DAC — instead of
    /// evaluating `frame_at(beat)` and summing the bed a second time. The block's beat
    /// is the frame's own playhead, not the request's (the UI polls the status at 15 Hz).
    pub fn project_live_frame(
        &mut self,
        block: &FrameBlock,
        req: &ProjectRenderRequest,
    ) -> Result<(Vec<u8>, ProjectFrameMeta), String> {
        if !block.is_complete() {
            return Err(format!(
                "live frame needs {} samples for {} frames, got {}",
                block.samples(),
                block.n,
                block.xy.len()
            ));
        }
        let mut req = req.clone();
        req.beat = block.beat;
        // The tube resets at the start of a run (frame 0) or when the producer rewinds.
        // The request's own `reset` is the paused-preview flag: a live snapshot carrying
        // it would wipe the phosphor on every frame.
        req.reset = match self.project.as_ref().map(|session| session.live_frame) {
            Some(Some(last)) => block.frame <= last,
            _ => true,
        };
        let frame = Frame::from_xy(block.frame, block.n, block.xy[..block.samples()].to_vec());
        self.project_frame_from(&req, Some((&frame, block.gains)))
    }

    /// The project frame for `req`, from the engine's own evaluation (`live: None`) or
    /// from a post-mix block the audio thread already built (`Some((frame, gains))`).
    fn project_frame_from(
        &mut self,
        req: &ProjectRenderRequest,
        live: Option<(&Frame, [f32; 4])>,
    ) -> Result<(Vec<u8>, ProjectFrameMeta), String> {
        let total_start = Instant::now();
        if !req.beat.is_finite() {
            return Err(format!("beat must be finite, got {}", req.beat));
        }
        let res = req.resolution.clamp(MIN_RES, MAX_RES);
        let preview_res = req.preview_resolution.unwrap_or(res).clamp(MIN_RES, res);
        let Engine {
            project,
            tables,
            tables_builds,
            last_image,
            last_image_is_rgb,
            last_res,
            last_image_frame,
            last_preview_downsampled,
            music_bed,
            ..
        } = self;
        let session = project
            .as_mut()
            .ok_or("no project open: open a .owb document first")?;

        // A document whose asset is missing renders nothing at that cue, and before issue
        // #90 the render path had no way to notice: the frame came back blank, the message
        // bar still read `opened …`, and the blob looked like art. Refuse instead, with the
        // node and the (resolved) path, the way the editor's import node reports a bad file.
        if let Some(err) = &session.import_error {
            return Err(format!("beat {}: {err}", req.beat));
        }

        // The cue the beat falls in, and everything the meta reports about it.
        let pos = session.project.locate(req.beat);
        let cue_index = pos.cue_index;
        let cue = session
            .project
            .cues
            .get(cue_index)
            .ok_or_else(|| format!("project has no cue {cue_index}"))?
            .clone();
        let (scene_look, resolved_osc) = session.project.appearance_at(req.beat);
        let cue_look: OscLook = match scene_look {
            Some(look) => *look,
            None => session
                .project
                .oscillation(resolved_osc)
                .map(|osc| osc.look)
                .ok_or_else(|| format!("cue {cue_index}: unknown oscillation {resolved_osc:?}"))?,
        };
        let resolved_osc = resolved_osc.to_string();
        let osc_index = session
            .project
            .oscillations
            .iter()
            .position(|osc| osc.name == resolved_osc)
            .ok_or_else(|| format!("cue {cue_index}: unknown oscillation {resolved_osc:?}"))?;
        // Transport values come from the engine's project: `project_transport` overrides
        // the engine's bpm / looping for the preview before SAVE (the parsed document and
        // the file are untouched until `project_save` carries the deck's values).
        let (cue_start, total_beats, bpm, looping) = {
            let transport = session.engine.project();
            (
                transport.cue_start_beats(cue_index),
                transport.total_beats(),
                transport.bpm,
                transport.looping,
            )
        };
        let profile_name = match &req.profile {
            Some(name) => name.clone(),
            // `owb project render` plays one profile for the whole set: the first cue's.
            None => session
                .project
                .cues
                .first()
                .and_then(|first| session.project.cue_oscillation(first))
                .map(|osc| osc.profile.clone())
                .ok_or_else(|| {
                    format!(
                        "project {:?} has no playable cue (no cues, or a cue naming no oscillation)",
                        session.project.name
                    )
                })?,
        };

        // 1. The frame, from the project engine (the CLI's oracle for the same beat) —
        // or the post-mix block the live thread published (issue #36): the producer
        // already evaluated the document and mixed the bed, so nothing is re-evaluated.
        let (mut frame, eval_ms) = match live {
            Some((frame, _)) => (frame.clone(), 0.0),
            None => {
                let t_eval = Instant::now();
                let frame = session.engine.frame_at(req.beat)?;
                (frame, t_eval.elapsed().as_secs_f64() * 1000.0)
            }
        };

        // 1b. The music bed (`music`): the preview draws the post-mix signal. Frame k takes
        // bed samples k·n .. k·n+n with the live runner's own index (`mixFrame` = the live
        // frame count − 1), so the picture is the pair the device was fed; a scrubbed beat
        // with no live index falls back to floor(beat / bpf), bpf = n/LIVE_FS·bpm/60.
        if live.is_none() {
            if let Some(path) = req.music.as_deref() {
            let gains = owb_dsp::mix::MixGains::new(
                req.mix_shape.unwrap_or([1.0, 1.0]),
                req.mix_music.unwrap_or([1.0, 1.0]),
            );
            let bpf = frame.n as f64 / LIVE_FS * (bpm / 60.0);
            let k = match req.mix_frame {
                Some(k) => k,
                None if bpf > 0.0 => ((req.beat / bpf) + 1.0e-9).floor().max(0.0) as u64,
                None => 0,
            };
            let bed = music_bed_for(music_bed, path)?;
            owb_dsp::mix::mix_into(&mut frame.xy, bed.frame(k, frame.n), gains);
            }
        }

        // 2. The tube: the cue's look, the project's profile, the request's overrides.
        let mut profile = ScopeProfile::by_name(&profile_name)
            .ok_or_else(|| format!("unknown profile {profile_name:?}"))?;
        profile.res = res;
        let mut look = cue_look.to_crt_look();
        look.res = res;
        if let Some(v) = req.exposure.filter(|v| v.is_finite()) {
            look.exposure = v.clamp(0.1, 12.0);
        }
        if let Some(v) = req.bloom.filter(|v| v.is_finite()) {
            look.bloom = v.clamp(0.0, 1.0);
        }
        if let Some(v) = req.halo.filter(|v| v.is_finite()) {
            look.halo = v.clamp(0.0, 0.5);
        }
        if let Some(v) = req.persistence.filter(|v| v.is_finite()) {
            look.slow_frac = v.clamp(0.0, 0.5);
        }
        let key = ProjectTubeKey {
            profile: profile_name.clone(),
            osc: osc_index,
            res,
            fs_bits: profile.fs.to_bits(),
            slow_frac_bits: look.slow_frac.to_bits(),
            slow_tau_bits: look.slow_tau_ms.to_bits(),
        };
        let fresh = req.reset || session.sim.is_none() || session.key.as_ref() != Some(&key);
        if fresh {
            session.sim = Some(ScopeSim::with_look(&profile, look.clone()));
            session.key = Some(key);
            session.deposited_beat = None;
        }
        // 3. Deposit the beat's frame (once: re-rendering the same beat composites the
        // cached energy instead of exposing the frame twice, like the editor's pause).
        let reexpose = session.deposited_beat != Some(req.beat);
        {
            let sim = session.sim.as_mut().ok_or("no project tube")?;
            if reexpose {
                let out = sim.chain.process(&frame);
                let dt = frame.n as f64 / sim.fs;
                sim.beam.process_gated(&out.xy, out.z.as_deref(), out.n, dt);
            }
        }
        // 4. Composite through the engine's CRT tables (one cache, both screens).
        let t_crt = Instant::now();
        let (image, composite_res) = {
            let sim = session.sim.as_ref().ok_or("no project tube")?;
            let energy = sim.beam.energy();
            if preview_res < res {
                let small = downsample_energy(energy, res as usize, preview_res as usize);
                let mut small_look = look;
                small_look.res = preview_res;
                let tables = Self::cached_tables(tables, tables_builds, &small_look, preview_res);
                (small_look.render_with(&tables, &small), preview_res)
            } else {
                let tables = Self::cached_tables(tables, tables_builds, &look, res);
                (look.render_with(&tables, energy), res)
            }
        };
        let crt_ms = t_crt.elapsed().as_secs_f64() * 1000.0;
        session.deposited_beat = Some(req.beat);
        session.live_frame = match live {
            Some((frame, _)) => Some(frame.index),
            None => None,
        };

        // Remember the project frame in the export slots `save_rendered_png` reads: on the
        // Show surface the export must write the frame the user is looking at, not the
        // Rack's last frame. The recorded index is the scanner's own index for this beat
        // (the same number `ProjectFrameMeta::frame_index` carries), and
        // `last_preview_downsampled` stays false — this raster is self-contained, the
        // editor's simulator is not its tube.
        last_image.clear();
        last_image.extend_from_slice(&image);
        *last_image_is_rgb = true;
        *last_res = composite_res;
        *last_image_frame = Some(frame.index);
        *last_preview_downsampled = false;

        let meta = ProjectFrameMeta {
            mime: "image/x-rgb".to_string(),
            rgb: true,
            preview: preview_res < res,
            width: composite_res,
            height: composite_res,
            resolution: composite_res,
            sim_resolution: res,
            image_bytes: image.len(),
            total_ms: total_start.elapsed().as_secs_f64() * 1000.0,
            eval_ms,
            crt_ms,
            frame_index: frame.index,
            frame_n: frame.n,
            stream_fs: profile.fs,
            profile: profile_name,
            look: "scope".to_string(),
            beat: req.beat,
            total_beats,
            bpm,
            looping,
            cue_index,
            cue_oscillation: resolved_osc,
            cue_start_beat: cue_start,
            cue_length_beats: cue.length_beats,
            beat_in_cue: pos.beat_in_cue,
            transition_kind: transition_kind_name(cue.transition.kind).to_string(),
            transition_beats: cue.transition.span_beats(),
            transition_ease: ease_name(cue.transition.ease).to_string(),
            transition_progress: pos.transition_progress,
            transition_amount: pos.amount(cue.transition.ease),
            outgoing_cue: pos.outgoing,
            // The document mixer gains the cue's oscillation applied (the request-carried
            // show bed path is reported from its own pairs instead); a live block echoes
            // the gains the audio thread actually applied.
            gains: match live {
                Some((_, echo)) => Some(echo),
                None if req.music.is_some() => None,
                None => Some(session.engine.last_mix_gains()),
            },
        };
        Ok((image, meta))
    }

    /// Render one cue's deck-rail thumbnail (issue #22): the full render of the cue's
    /// first settled frame — the cue's look, the project's first-cue profile, the
    /// full-raster CRT composite, single exposure (`reset: true`) — PNG-encoded.
    ///
    /// The sampled beat is the cue's first **settled** frame, `startBeat +
    /// transitionBeats`: for a `cut` that is the cue's start beat (its literal first
    /// frame); for a `blend` / `morph` the literal first frame is the outgoing cue at
    /// amount 0 (`Project::locate` keeps `outgoing` while `beat_in_cue < span`), so the
    /// first frame that shows the cue itself is the settled one. The beat is quantized
    /// to the render grid exactly as `owb project render --out --beat` does
    /// ([`owb_project::Project::cue_settled_beat`]), so the PNG equals that command's
    /// frame byte for byte at the same raster.
    ///
    /// The thumbnail renders on a throwaway tube: the preview's tube (`sim` / `key` /
    /// `deposited_beat`) and the export slots `save_rendered_png` reads are swapped out
    /// around the render, and the engine transport is pinned to the document's own
    /// bpm/looping, so a `project_transport` preview override never leaks into a
    /// thumbnail and a preview frame is left exactly as it was.
    pub fn project_thumbnail(
        &mut self,
        req: &ProjectThumbnailRequest,
    ) -> Result<ProjectThumbnail, String> {
        let total_start = Instant::now();
        let res = req.resolution.clamp(MIN_RES, MAX_RES);
        let (doc_bpm, doc_looping, profile_name, n, previous_transport) = {
            let session = self
                .project
                .as_ref()
                .ok_or("no project open: open a .owb document first")?;
            let profile_name = session
                .project
                .cues
                .first()
                .and_then(|first| session.project.cue_oscillation(first))
                .map(|osc| osc.profile.clone())
                .ok_or_else(|| {
                    format!(
                        "project {:?} has no playable cue (no cues, or a cue naming no oscillation)",
                        session.project.name
                    )
                })?;
            let transport = session.engine.project();
            (
                session.project.bpm,
                session.project.looping,
                profile_name,
                session.engine.samples_per_frame(),
                (transport.bpm, transport.looping),
            )
        };
        let fs = ScopeProfile::by_name(&profile_name)
            .ok_or_else(|| format!("unknown profile {profile_name:?}"))?
            .fs;
        let beat = {
            let session = self
                .project
                .as_ref()
                .ok_or("no project open: open a .owb document first")?;
            session
                .project
                .cue_settled_beat(req.cue_index, n, fs, doc_bpm)?
        };
        if let Some(session) = self.project.as_mut() {
            session.engine.set_transport(doc_bpm, doc_looping)?;
        }
        let saved = self.take_preview_state();
        let frame_req = ProjectRenderRequest {
            beat,
            resolution: res,
            reset: true,
            ..Default::default()
        };
        let rendered = self.project_frame_image(&frame_req);
        self.restore_preview_state(saved);
        if let Some(session) = self.project.as_mut() {
            let _ = session
                .engine
                .set_transport(previous_transport.0, previous_transport.1);
        }
        let (image, meta) = rendered?;
        let png = encode_png_rgb(meta.width, &image)?;
        Ok(ProjectThumbnail {
            cue_index: req.cue_index,
            beat: meta.beat,
            frame_index: meta.frame_index,
            width: meta.width,
            height: meta.height,
            profile: meta.profile,
            total_ms: total_start.elapsed().as_secs_f64() * 1000.0,
            png_base64: base64::engine::general_purpose::STANDARD.encode(&png),
        })
    }

    /// Swap the open document's preview tube and the Rack export slots out of the engine
    /// so a thumbnail render on a throwaway tube cannot disturb them (issue #22).
    fn take_preview_state(&mut self) -> PreviewState {
        let (sim, key, deposited_beat, live_frame) = match self.project.as_mut() {
            Some(session) => (
                session.sim.take(),
                session.key.take(),
                session.deposited_beat.take(),
                session.live_frame.take(),
            ),
            None => (None, None, None, None),
        };
        PreviewState {
            sim,
            key,
            deposited_beat,
            live_frame,
            image: std::mem::take(&mut self.last_image),
            is_rgb: self.last_image_is_rgb,
            res: self.last_res,
            frame: self.last_image_frame,
            downsampled: self.last_preview_downsampled,
        }
    }

    /// Put back what [`Engine::take_preview_state`] took (always called, even when the
    /// thumbnail render failed).
    fn restore_preview_state(&mut self, saved: PreviewState) {
        if let Some(session) = self.project.as_mut() {
            session.sim = saved.sim;
            session.key = saved.key;
            session.deposited_beat = saved.deposited_beat;
            session.live_frame = saved.live_frame;
        }
        self.last_image = saved.image;
        self.last_image_is_rgb = saved.is_rgb;
        self.last_res = saved.res;
        self.last_image_frame = saved.frame;
        self.last_preview_downsampled = saved.downsampled;
    }

    /// Render the project frame at `req.beat` (`project_render`) and return the binary
    /// preview payload: `[u32 LE meta_len][ProjectFrameMeta JSON][RGB8 pixels]` — the
    /// `render_raw` layout, so the workbench blits it with the editor's parser and
    /// `ImageData` cache.
    pub fn project_frame_raw(&mut self, req: &ProjectRenderRequest) -> Result<Vec<u8>, String> {
        let (image, meta) = self.project_frame_image(req)?;
        let meta_json = serde_json::to_vec(&meta).map_err(|e| format!("project meta JSON: {e}"))?;
        let meta_len = u32::try_from(meta_json.len())
            .map_err(|_| "project meta JSON exceeds the 4-byte length header".to_string())?;
        let mut payload = Vec::with_capacity(4 + meta_json.len() + image.len());
        payload.extend_from_slice(&meta_len.to_le_bytes());
        payload.extend_from_slice(&meta_json);
        payload.extend_from_slice(&image);
        Ok(payload)
    }
}

// ---------------------------------------------------------------------------
// Live playback (issue #31): audio-device output, MIDI clock input and the OSC
// session surface, all with a device-free dry mode.
//
// `owb project play` (`crates/owb-cli/src/cmd/live.rs`) is the reference, and the
// pieces are the same: a beat source (the internal clock at the project's tempo, or
// an incoming MIDI clock through `MidirSource`) drives `owb_project::Session`, and
// every frame it produces — `Project::samples_per_frame` samples at 96 kHz, so the
// usual 1600-sample scan runs at 60 fps — is written to the
// `owb_audio::cpal_sink::CpalSink` ring that `owb play` feeds (ALSA on Linux,
// WASAPI on Windows). While the transport has no beat (stopped, or a MIDI clock
// that has not locked) a silence frame keeps the device fed, exactly as the CLI
// does.
//
// The run lives on its own thread (`owb-live`) — `cpal::Stream` is not `Send`, so
// the sink is opened and written on that one thread — and publishes a
// [`LiveStatus`] snapshot after every frame. The UI polls `live_status` and draws
// the beat the snapshot reports through the existing `project_render` path, so the
// audio frame and the drawn frame come from the same `Session` beat without the
// render worker ever waiting on a device.
//
// `owb_project::Session`'s OSC surface (`Session::on_osc`, docs/contracts.md Rev 3)
// is fed by a non-blocking `UdpSocket` bound to loopback:
//
// /owb/session/next | prev | hold | resume          (quantised by `quantise`)
// /owb/session/goto <cue index>
// /owb/session/transport [0 stop | 1 start | 2 continue; bare = start]
// /owb/session/tempo <bpm>                          (internal clock only)
//
// `dry: true` builds the session, the OSC listener and the clock and drops every
// frame: the whole glue runs with no audio/MIDI hardware, which is what the
// `issue_31_*` tests drive. The device and MIDI clock paths themselves need the
// real hardware (real WASAPI hardware, a DAW sending clock) and are CI-gated.

/// Stream rate of the live frames (the `ideal-dc` preset's rate, as in
/// `owb project render` and `owb project play`).
const LIVE_FS: f64 = 96_000.0;

/// Production lead of the live feeder for the internal clock: frames are
/// produced this far ahead of the device, so the ring holds a cushion and a
/// slow preview render or a UI stall cannot drain it to silence. The same
/// rule (and the same default) as `owb project play --lead-ms`.
const LIVE_LEAD_S: f64 = 0.1;

/// Largest wall-clock step one turn may add to the internal clock: a stalled turn
/// must not jump the beat over a whole section (the `owb project play` rule).
const LIVE_MAX_CLOCK_STEP: f64 = 0.25;

/// Longest `live_start` waits for the transport thread to open the project, the
/// inputs and the device before it reports a timeout instead of hanging the UI.
const LIVE_START_TIMEOUT: Duration = Duration::from_secs(15);

/// Longest a desk command (`live_arm` / `live_record` / `live_fire`) waits for the
/// transport thread to drain it and reply with the post-command snapshot (issue #71).
/// One live frame is ~16.7 ms at the 96 kHz stream rate; two seconds covers a slow
/// frame while still bounding a wedged transport instead of hanging the webview.
const LIVE_COMMAND_TIMEOUT: Duration = Duration::from_secs(2);

/// Longest one frame write waits for ring room before the device is declared
/// wedged (the `owb project play` rule: five seconds of 1 ms turns).
const LIVE_RING_WAIT: Duration = Duration::from_secs(5);

/// `live_start` options (camelCase from the webview; every field optional).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LiveOptions {
    /// `"internal"` (default) or `"midi"`.
    pub clock: Option<String>,
    /// Internal-clock tempo override, 20..=300 (inert under a MIDI clock).
    pub bpm: Option<f64>,
    /// MIDI input port to follow (MIDI clock only); absent = the first port.
    pub midi_port: Option<String>,
    /// `"now"` | `"beat"` (default) | `"bar"` — when a jump/hold/resume applies.
    pub quantise: Option<String>,
    /// UDP port for the OSC session surface. `0` (default) = off.
    pub osc_port: u16,
    /// Render and drop every frame: no device, no MIDI, no hardware at all.
    pub dry: bool,
    /// cpal output device id or name; absent = the host's default device.
    pub device: Option<String>,
    /// Path to a stereo WAV music bed mixed into every frame (the CLI's `--music`).
    pub music: Option<String>,
    /// Per-channel gain on the shape pair `[X, Y]`, default 1,1 (`--mix-shape`).
    pub mix_shape: Option<[f32; 2]>,
    /// Per-channel gain on the music pair `[left, right]`, default 1,1 (`--mix-music`).
    pub mix_music: Option<[f32; 2]>,
}

/// One output device, as `live_devices` lists it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// The live transport as `live_status` reports it: what is running, on which
/// inputs, and where the playhead is.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveStatus {
    /// The transport thread is alive (a stopped thread keeps the last snapshot).
    pub running: bool,
    pub dry: bool,
    pub clock: String,
    pub quantise: String,
    /// Tempo of the active clock (the project's, `bpm`'s, or the MIDI estimate).
    pub bpm: f64,
    /// The opened device (`"name" (id)`), when not dry.
    pub device: Option<String>,
    /// The music bed path the run mixes (`LiveOptions.music`), when one is set.
    pub music: Option<String>,
    /// The shape gains the run mixes with (present with `music`).
    pub mix_shape: Option<[f32; 2]>,
    /// The music gains the run mixes with (present with `music`).
    pub mix_music: Option<[f32; 2]>,
    pub midi_port: Option<String>,
    /// The bound OSC port (`0` = off); the listener is loopback-only.
    pub osc_port: u16,
    pub beat: f64,
    pub cue_index: usize,
    pub cue_name: String,
    pub beat_in_cue: f64,
    pub total_beats: f64,
    /// The clock is running.
    pub playing: bool,
    /// A hold is in force; the beat is frozen.
    pub held: bool,
    /// `"playing"` | `"held"` | `"stopped"` (the transport, not the thread).
    pub state: String,
    pub frames: u64,
    /// Frames written as silence (no beat: stopped, or a MIDI clock before lock).
    pub silent_frames: u64,
    /// OSC datagrams the session acted on.
    pub osc_messages: u64,
    pub last_message: Option<String>,
    /// `/owb/param/<group>/<name>` writes applied to the registry automation lane (also
    /// counted in `osc_messages`), issue #33.
    pub osc_params: u64,
    /// `/owb/param/...` datagrams ignored — an unknown id, a non-numeric or wrong-arity
    /// argument, or the reply-less query form: counted, never fatal.
    pub osc_ignored: u64,
    /// Device underruns since the run started (0 in dry mode), all causes summed.
    pub underruns: u64,
    /// Underrun samples before the first frame was queued (device startup, #49).
    pub underruns_startup: u64,
    /// Underrun samples after the producer finished the stream (drain tail; `0`
    /// for a live run, which never drains).
    pub underruns_drain: u64,
    /// Underrun samples while a primed producer was late: real xruns (#49).
    pub underruns_xrun: u64,
    /// Estimated output latency in milliseconds: the ring fill plus the device's
    /// own lead (`OutputCallbackInfo` `playback - callback`). `0` in dry mode, or
    /// when the backend reports no device timestamp (issue #49).
    pub latency_ms: f64,
    /// The backend refused the real-time priority promotion (`RealtimeDenied`):
    /// the audio thread runs at normal priority. `false` in dry mode and on a
    /// backend that did not attempt promotion (not proof the thread is real-time).
    pub realtime_denied: bool,
    /// The jack bay is armed: a row fired from it lands on the run's quantise (`live_arm`).
    pub armed: bool,
    /// The take recorder is armed (`live_record`).
    pub recording: bool,
    /// Moves in the take so far. `live_take` returns them; `live_record` publishes the final
    /// take when it disarms.
    pub take_moves: usize,
    /// What the last hand-fired row did (`fired row 2 · scene "intro"`, or why nothing
    /// happened). The status echo for the jack bay.
    pub last_fire: Option<String>,
    /// The scene the run has launched (`None` until a `scene` trigger row or
    /// `/owb/session/scene/<name>` lands).
    pub scene: Option<String>,
    /// A run that ended by itself leaves its error here; `None` while healthy.
    pub error: Option<String>,
}

impl Default for LiveStatus {
    fn default() -> Self {
        Self {
            running: false,
            dry: false,
            clock: "internal".to_string(),
            quantise: "beat".to_string(),
            bpm: 0.0,
            device: None,
            music: None,
            mix_shape: None,
            mix_music: None,
            midi_port: None,
            osc_port: 0,
            beat: 0.0,
            cue_index: 0,
            cue_name: String::new(),
            beat_in_cue: 0.0,
            total_beats: 0.0,
            playing: false,
            held: false,
            state: "stopped".to_string(),
            frames: 0,
            silent_frames: 0,
            osc_messages: 0,
            last_message: None,
            osc_params: 0,
            osc_ignored: 0,
            underruns: 0,
            underruns_startup: 0,
            underruns_drain: 0,
            underruns_xrun: 0,
            latency_ms: 0.0,
            realtime_denied: false,
            armed: false,
            recording: false,
            take_moves: 0,
            last_fire: None,
            scene: None,
            error: None,
        }
    }
}

/// How the status names a trigger row's action (`fired row 2 · scene "intro"`).
fn describe_trigger_action(action: &TriggerAction) -> String {
    match action {
        TriggerAction::Next => "next".to_string(),
        TriggerAction::Prev => "prev".to_string(),
        TriggerAction::Hold => "hold".to_string(),
        TriggerAction::Resume => "resume".to_string(),
        TriggerAction::Goto(target) => format!("goto {target:?}"),
        TriggerAction::Scene(name) => format!("scene {name:?}"),
        TriggerAction::Param(param) => format!("param {:?}", param.id),
    }
}

/// Where the beat comes from (`clock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClockKind {
    Internal,
    Midi,
}

impl ClockKind {
    /// `clock` option; anything but the two names is a refused start.
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "internal" => Ok(Self::Internal),
            "midi" => Ok(Self::Midi),
            other => Err(format!(
                "live: clock needs \"internal\" or \"midi\", got {other:?}"
            )),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::Midi => "midi",
        }
    }

    /// The live transport's clock: the run is a `ShowRuntime`, so the two names map onto
    /// [`ShowClock`]'s internal/MIDI pair (the host clock belongs to the CLI's show).
    fn show_clock(self) -> ShowClock {
        match self {
            Self::Internal => ShowClock::Internal,
            Self::Midi => ShowClock::Midi,
        }
    }
}

/// `quantise` option: when a jump/hold/resume applies (`Session`'s `Quantise`).
fn parse_quantise(raw: &str) -> Result<Quantise, String> {
    match raw {
        "now" => Ok(Quantise::Now),
        "beat" => Ok(Quantise::NextBeat),
        "bar" => Ok(Quantise::NextBar),
        other => Err(format!(
            "live: quantise needs \"now\", \"beat\" or \"bar\", got {other:?}"
        )),
    }
}

fn quantise_name(quantise: Quantise) -> &'static str {
    match quantise {
        Quantise::Now => "now",
        Quantise::NextBeat => "beat",
        Quantise::NextBar => "bar",
    }
}

/// A MIDI input drained once per turn. `MidirSource` is the device; `ByteSource`
/// is the scripted stream the tests feed (`owb_control`'s own byte pump, so the
/// split-message carry rule is the one a port has).
trait MidiPump {
    fn drain_messages(&mut self) -> Vec<MidiMsg>;
}

impl MidiPump for MidirSource {
    fn drain_messages(&mut self) -> Vec<MidiMsg> {
        MidirSource::drain_messages(self)
    }
}

#[cfg(test)]
impl MidiPump for ByteSource {
    fn drain_messages(&mut self) -> Vec<MidiMsg> {
        ByteSource::drain_messages(self)
    }
}

/// One live run's transport — project session, clock, inputs and counters — with
/// no device and no thread. `turn` is one frame's worth of work; the live thread
/// and the tests both drive it, so the tested path is the path that plays.
/// A control the workbench posts into a running transport (issue #24).
///
/// The run owns its thread, so the desk's buttons — the jack-bay fire, the take recorder and
/// the jack-bay arm — reach it as messages, drained once per frame. Nothing here carries
/// audio or MIDI: the commands are the same gestures a controller could make, applied on the
/// run's own quantise, so the two surfaces cannot drift apart.
#[derive(Debug)]
enum LiveCommand {
    /// Arm (`true`) or disarm the jack bay: only an armed bay fires a row (`live_arm`).
    Arm(bool),
    /// Arm (`true`) or disarm the take recorder (`live_record`). Disarming publishes the
    /// take for `live_take`; the run keeps playing.
    Record(bool),
    /// Fire trigger row `row` by hand, on the run's quantise (`live_fire`).
    Fire(usize),
    /// Internal: reply with the snapshot *after* the commands queued before it, so a
    /// command's reply carries the run's post-command state (`LiveHandle::command`, issue
    /// #71 — a disarm reply read before the run processes it still said `recording: true`
    /// and the UI fetched an empty `live_take`).
    Sync(mpsc::SyncSender<LiveStatus>),
}

/// The finished take, shared between the transport thread and the handle that serves
/// `live_take`: the moves of the last recorded pass, sample-stamped on the show grid.
#[derive(Default)]
struct TakeSlot {
    moves: Vec<AutoMove>,
    /// How many takes have been published, so the UI can tell a new take from the last one.
    takes: u64,
}

struct LiveRunner {
    /// The live transport: `Session` plus the scene runtime, so a `scene` trigger row (from
    /// a controller or the jack bay) actually switches the picture, with its crossfade.
    show: ShowRuntime,
    clock: ClockKind,
    quantise: Quantise,
    dry: bool,
    /// Samples per frame: the engine's own budget for this project.
    n: u32,
    /// Frame period in seconds (`n / LIVE_FS`).
    dt: f64,
    cue_names: Vec<String>,
    total_beats: f64,
    midi: Option<(Box<dyn MidiPump>, String)>,
    osc: Option<UdpSocket>,
    osc_port: u16,
    osc_messages: u64,
    last_message: Option<String>,
    osc_params: u64,
    osc_ignored: u64,
    /// The app's controller runtime: live OSC parameter writes are mirrored into its
    /// override map (the Rack preview/play and preview header `cc` echo path, issue #33).
    cc: Option<CcRuntime>,
    frames: u64,
    silent: u64,
    /// The last beat/tempo the session reported (kept across a stop, for the panel).
    last_beat: f64,
    last_bpm: f64,
    /// Set by the live thread once the device is open.
    device: Option<String>,
    underruns: u64,
    /// The underrun breakdown and latency the live thread reads off the sink (#49).
    underruns_startup: u64,
    underruns_drain: u64,
    underruns_xrun: u64,
    latency_ms: f64,
    realtime_denied: bool,
    /// The music bed (`music`), already converted to `LIVE_FS`; `None` = shape only.
    music: Option<owb_audio::music::MusicBed>,
    /// The bed's path as given (`music`), published in `LiveStatus` so the preview can
    /// draw the post-mix signal the device is fed.
    music_path: Option<String>,
    /// The mixer gains (`mixShape` / `mixMusic`, default 1,1 each).
    mix_gains: owb_dsp::mix::MixGains,
    /// Commands posted by the workbench, drained at the top of every turn.
    commands: Option<mpsc::Receiver<LiveCommand>>,
    /// The jack bay is armed: a row only fires from the bay while this is true.
    armed: bool,
    /// The take recorder is armed (explicit arm/record/disarm, `docs/architecture.md` §16.4).
    recording: bool,
    /// The take so far: one move per changed value, stamped on the show grid.
    take: Vec<AutoMove>,
    /// The last value recorded per id, so a held value writes one move, not one per frame.
    take_last: BTreeMap<String, f64>,
    /// The registry ids a take can hold: the ids this document's `param` trigger rows write.
    /// A live run's control surface is its trigger table, so this is the whole of it.
    take_ids: Vec<String>,
    /// The last row fired by hand, as the status echoes it.
    last_fire: Option<String>,
    /// Where a take is published for `live_take` (shared with the handle).
    take_out: Option<Arc<Mutex<TakeSlot>>>,
    /// The audio tap on the music bed (pre-mix), one tap frame per video frame
    /// (`owb_react::TapPump::for_frames`); `None` without a music bed. Feed it frame k's bed
    /// slice before the turn renders: it latches the document's `tap_modulators` once per
    /// tap frame (`Layer::Track`) and offers the frame's eight `AudioEvent`s to the
    /// project's `audio` trigger rows on the same clock.
    tap: Option<owb_react::TapPump>,
    /// Tap frames the music bed delivered so far (panel / tests).
    tap_frames: u64,
    /// The frame bus: every turn's post-mix frame (the slice the sink gets) is published
    /// here for the preview and the Stage (issue #36). `None` in the host-free tests.
    bus: Option<FrameBus>,
}

impl LiveRunner {
    /// Read, validate and compile `path`: everything a run needs except the MIDI
    /// port (opened by `open`), so the tests can script the clock instead.
    ///
    /// Pure project work first, so a typo in the options or a broken document is
    /// refused before any device, port or socket is touched — the order the CLI
    /// uses (`prepare` runs before `CpalSink::open`).
    fn prepare(path: &str, options: &LiveOptions) -> Result<Self, String> {
        let clock = ClockKind::parse(options.clock.as_deref().unwrap_or("internal"))?;
        let quantise = parse_quantise(options.quantise.as_deref().unwrap_or("beat"))?;
        if let Some(bpm) = options.bpm {
            if !(bpm.is_finite() && (20.0..=300.0).contains(&bpm)) {
                return Err(format!(
                    "live: bpm must be a tempo between 20 and 300, got {bpm}"
                ));
            }
            if clock == ClockKind::Midi {
                return Err(
                    "live: bpm sets the internal clock's tempo; a MIDI clock has \
                            its own (use clock \"internal\")"
                        .to_string(),
                );
            }
        }
        if options.midi_port.as_deref() == Some("") {
            return Err("live: midiPort must not be empty".to_string());
        }
        if options.midi_port.is_some() && clock != ClockKind::Midi {
            return Err(
                "live: midiPort names the MIDI input to follow; it needs clock \
                        \"midi\""
                    .to_string(),
            );
        }
        if options.dry && clock == ClockKind::Midi {
            return Err(
                "live: dry steps the internal clock deterministically; use clock \
                        \"internal\" (or turn dry off)"
                    .to_string(),
            );
        }

        // Mixer options: the music bed is read and converted to LIVE_FS here, before any
        // device or port is touched (the CLI's order), and the gains are range-checked.
        let music = match options.music.as_deref() {
            Some("") => return Err("live: music must not be empty".to_string()),
            Some(path) => Some(
                owb_audio::music::MusicBed::load(Path::new(path), LIVE_FS)
                    .map_err(|err| format!("live: music {err}"))?,
            ),
            None => None,
        };
        let music_path = options.music.clone();
        let mix_shape = options.mix_shape.unwrap_or([1.0, 1.0]);
        let mix_music = options.mix_music.unwrap_or([1.0, 1.0]);
        for (name, g) in [
            ("mixShape", mix_shape[0]),
            ("mixShape", mix_shape[1]),
            ("mixMusic", mix_music[0]),
            ("mixMusic", mix_music[1]),
        ] {
            if !(g.is_finite() && g.abs() <= 8.0) {
                return Err(format!(
                    "live: {name} gain {g} is out of range (|g| <= 8)"
                ));
            }
        }
        if options.mix_music.is_some() && music.is_none() {
            return Err("live: mixMusic needs music (a stereo WAV path)".to_string());
        }
        let mix_gains = owb_dsp::mix::MixGains::new(mix_shape, mix_music);

        let text = fs::read_to_string(path).map_err(|err| format!("live: read {path}: {err}"))?;
        let mut project =
            parse_project(&text).map_err(|err| format!("live: load {path}: {err}"))?;
        if let Some(bpm) = options.bpm {
            project.bpm = bpm;
            project
                .validate()
                .map_err(|err| format!("live: cannot play {path}: {err}"))?;
        }
        // Import paths belong to the document, not the process CWD (issue #90): the GUI
        // may have been launched from anywhere, and a missing asset must fail here
        // rather than play a blank cue.
        prepare_project(
            &mut project,
            Path::new(path).parent().unwrap_or_else(|| Path::new("")),
        )
        .map_err(|err| format!("live: cannot play {path}: {err}"))?;

        let cue_names: Vec<String> = project
            .cues
            .iter()
            .map(|cue| cue.oscillation.clone())
            .collect();
        let total_beats = project.total_beats();
        let project_bpm = project.bpm;
        // The ids a take can hold: every parameter a `param` trigger row of this document
        // writes. Read before the project moves into the runtime.
        let mut take_ids: Vec<String> = Vec::new();
        for trigger in &project.triggers {
            if let TriggerAction::Param(param) = &trigger.action {
                if !take_ids.iter().any(|id| id == &param.id) {
                    take_ids.push(param.id.clone());
                }
            }
        }
        let show = ShowRuntime::new(project, clock.show_clock())
            .map_err(|err| format!("live: cannot play {path}: {err}"))?;
        let n = show
            .project()
            .samples_per_frame(&Registry::default())
            .map_err(|err| format!("live: cannot play {path}: {err}"))?;
        let tap = music
            .as_ref()
            .map(|_| owb_react::TapPump::for_frames(LIVE_FS, n));

        Ok(Self {
            show,
            clock,
            quantise,
            dry: options.dry,
            n,
            dt: f64::from(n) / LIVE_FS,
            cue_names,
            total_beats,
            midi: None,
            osc: None,
            osc_port: 0,
            osc_messages: 0,
            last_message: None,
            osc_params: 0,
            osc_ignored: 0,
            cc: None,
            frames: 0,
            silent: 0,
            last_beat: 0.0,
            last_bpm: project_bpm,
            device: None,
            underruns: 0,
            underruns_startup: 0,
            underruns_drain: 0,
            underruns_xrun: 0,
            latency_ms: 0.0,
            realtime_denied: false,
            music,
            music_path,
            mix_gains,
            commands: None,
            armed: false,
            recording: false,
            take: Vec::new(),
            take_last: BTreeMap::new(),
            take_ids,
            last_fire: None,
            take_out: None,
            tap,
            tap_frames: 0,
            bus: None,
        })
    }

    /// [`LiveRunner::prepare`] plus the MIDI input a `clock: "midi"` run follows.
    /// A dead port is an error naming the port and listing what the host could hear
    /// instead, the CLI's rule.
    #[cfg(test)]
    fn open(path: &str, options: &LiveOptions) -> Result<Self, String> {
        Self::open_with_cc(path, options, None)
    }

    /// [`LiveRunner::open`] with the app's MIDI CC runtime: when the MIDI-IN reader
    /// already owns the port the run wants to follow, the clock/transport messages are
    /// taken from it instead of opening the device a second time.
    fn open_with_cc(
        path: &str,
        options: &LiveOptions,
        cc: Option<&CcRuntime>,
    ) -> Result<Self, String> {
        let mut runner = Self::prepare(path, options)?;
        // The controller runtime is shared with the preview/play threads so a live OSC
        // parameter write reaches the Rack surfaces and the preview header echo (issue #33).
        runner.cc = cc.cloned();
        if runner.clock == ClockKind::Midi {
            if let Some(cc) = cc {
                if let Some(pump) = cc.shared_clock_pump(options.midi_port.as_deref()) {
                    let name = cc.input_port().unwrap_or_default();
                    runner.midi = Some((Box::new(pump) as Box<dyn MidiPump>, name));
                    return Ok(runner);
                }
            }
            match MidirSource::open(options.midi_port.as_deref()) {
                Ok((source, name)) => {
                    runner.midi = Some((Box::new(source) as Box<dyn MidiPump>, name));
                }
                Err(err) => {
                    let ports = match MidirSource::ports() {
                        Ok(names) if names.is_empty() => "(none)".to_string(),
                        Ok(names) => names.join(", "),
                        Err(list_err) => format!("(cannot list them: {list_err})"),
                    };
                    return Err(format!(
                        "live: cannot follow the MIDI clock: {err}\n  available MIDI input \
                         ports: {ports}\n  live_ports lists them; clock \"internal\" plays \
                         without one"
                    ));
                }
            }
        }
        Ok(runner)
    }

    /// A session with a scripted MIDI stream instead of a port (tests): no hardware.
    #[cfg(test)]
    fn scripted(path: &str, bytes: &[u8], chunk: usize) -> Result<Self, String> {
        let options = LiveOptions {
            clock: Some("midi".to_string()),
            dry: false,
            ..LiveOptions::default()
        };
        let mut runner = Self::prepare(path, &options)?;
        runner.midi = Some((
            Box::new(ByteSource::chunked(bytes, chunk)) as Box<dyn MidiPump>,
            "script".to_string(),
        ));
        Ok(runner)
    }

    /// Bind the OSC listener (`port` 0 = an ephemeral one, the tests' choice) and
    /// return the bound port. Loopback only: a controller on another host would
    /// need the bind address changed, deliberately not a UI option.
    fn listen(&mut self, port: u16) -> Result<u16, String> {
        let socket = UdpSocket::bind(("127.0.0.1", port))
            .map_err(|err| format!("live: cannot listen for OSC on 127.0.0.1:{port}: {err}"))?;
        socket
            .set_nonblocking(true)
            .map_err(|err| format!("live: cannot make the OSC socket non-blocking: {err}"))?;
        let bound = socket
            .local_addr()
            .map_err(|err| format!("live: cannot read the OSC socket address: {err}"))?
            .port();
        self.osc = Some(socket);
        self.osc_port = bound;
        Ok(bound)
    }

    /// `Start`: beat 0, playing (the CLI's `transport_start(0.0)`).
    fn start_transport(&mut self) {
        self.show.transport_start(0.0);
    }

    /// Advance the internal clock (a no-op under a MIDI clock).
    fn advance(&mut self, step: f64) {
        self.show.advance_internal(step);
    }

    /// Attach the command channel the workbench posts the desk's buttons to.
    fn set_commands(&mut self, commands: mpsc::Receiver<LiveCommand>) {
        self.commands = Some(commands);
    }

    /// Attach the frame bus the run publishes its post-mix frames on (issue #36).
    fn set_bus(&mut self, bus: FrameBus) {
        self.bus = Some(bus);
    }

    /// Publish a finished take for `live_take` (bumping the take counter).
    fn publish_take(&mut self) {
        let Some(slot) = self.take_out.as_ref() else {
            return;
        };
        if let Ok(mut slot) = slot.lock() {
            slot.moves = self.take.clone();
            slot.takes += 1;
        }
    }

    /// Drain the desk's commands. Bounded per turn like the OSC surface: a flood must not
    /// starve the frame clock.
    ///
    /// `Fire` is refused (counted nowhere, the status says so) while the bay is disarmed —
    /// the arm is the safety a live desk needs, and an unarmed click must do nothing rather
    /// than jump the show.
    fn drain_commands(&mut self, now_secs: f64) {
        let Some(commands) = self.commands.take() else {
            return;
        };
        for _ in 0..64 {
            match commands.try_recv() {
                Ok(LiveCommand::Arm(armed)) => self.armed = armed,
                Ok(LiveCommand::Record(armed)) => {
                    self.recording = armed;
                    if !armed {
                        // Disarm publishes the take (the explicit record/disarm pair of
                        // §16.4): the UI then decides whether to write it into the show.
                        self.publish_take();
                    }
                }
                Ok(LiveCommand::Fire(row)) => self.fire_row(row, now_secs),
                Ok(LiveCommand::Sync(reply)) => {
                    // The snapshot is built after the preceding commands were applied:
                    // this is what `live_record`/`live_arm`/`live_fire` return.
                    let status = self.snapshot(now_secs, true, None);
                    let _ = reply.try_send(status);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                // The handle dropped the sender: the run keeps playing, unarmed/no desk.
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.commands = None;
                    return;
                }
            }
        }
        self.commands = Some(commands);
    }

    /// Land one hand-fired row on the run's quantise (`Session::fire_row`), echoing what
    /// happened in the status. A disarmed bay, a row past the end and a row whose action the
    /// session refuses all leave the show where it was.
    fn fire_row(&mut self, row: usize, _now_secs: f64) {
        if !self.armed {
            self.last_fire = Some(format!("row {row}: bay is disarmed"));
            return;
        }
        match self.show.fire_row(row, self.quantise) {
            Ok(()) => {
                let action = self
                    .show
                    .project()
                    .triggers
                    .get(row)
                    .map(|trigger| describe_trigger_action(&trigger.action))
                    .unwrap_or_else(|| "row".to_string());
                self.last_fire = Some(format!("fired row {row} · {action}"));
            }
            Err(err) => self.last_fire = Some(format!("row {row}: {err}")),
        }
    }

    /// Record every trigger-written parameter that changed since the last frame, stamped on
    /// the show grid from `beat` (so the take replays where it was performed even if the
    /// tempo is edited later).
    ///
    /// Only ids the desk has actually written are recorded: the trigger engine's own layer
    /// must hold a value for the id, so an untouched parameter never lands in the take as
    /// its registry default (which would overwrite the document's own graph value on replay).
    fn record_take(&mut self, beat: f64) {
        if !self.recording {
            return;
        }
        let sample = automation_sample(beat, self.show.project().bpm);
        let mut changed: Vec<(String, f64)> = Vec::new();
        for id in &self.take_ids {
            if self
                .show
                .trigger_engine()
                .params()
                .stored(owb_params::Layer::Trigger, id)
                .is_none()
            {
                continue;
            }
            let Some(value) = self.show.param_value(id) else {
                continue;
            };
            if self.take_last.get(id).copied() == Some(value) {
                continue;
            }
            changed.push((id.clone(), value));
        }
        for (id, value) in changed {
            self.take_last.insert(id.clone(), value);
            self.take.push(AutoMove::new(sample, id, value));
        }
    }

    /// One turn: drain the desk's commands, the OSC surface and the MIDI input, then ask the
    /// session for the frame at `now_secs`. `Ok(None)` means the transport has no beat, and
    /// the caller writes a silence frame instead of skipping the turn.
    fn turn(&mut self, now_secs: f64) -> Result<Option<Frame>, String> {
        self.drain_commands(now_secs);
        self.drain_osc(now_secs);
        if let Some((source, _)) = self.midi.as_mut() {
            for msg in source.drain_messages() {
                self.show.on_midi(&msg, now_secs, self.quantise);
            }
        }
        // The audio tap reads the music bed, pre-mix: frame k's slice k·n .. k·n+n is the
        // live music input, pushed before the turn renders so a latched modulator
        // (`Layer::Track`) drives this frame's picture and the bed's onsets fire the
        // project's `audio` trigger rows on the same clock. Without a bed the tap is idle.
        if let (Some(pump), Some(bed)) = (self.tap.as_mut(), self.music.as_ref()) {
            let frames = pump
                .push(
                    self.show.session_mut(),
                    bed.frame(self.frames, self.n),
                    2,
                    self.quantise,
                )
                .map_err(|err| format!("live: audio tap: {err}"))?;
            self.tap_frames += frames.len() as u64;
        }
        let mut frame = self.show.frame_now(now_secs)?;
        // The mixer: frame k (the count before this one) takes bed samples k·n .. k·n+n and
        // sums them into the shape (shape·gs + music·gm) — the offline `--music` rule. A
        // stopped transport still plays the music (the shape is the silence frame).
        if let Some(bed) = &self.music {
            let target = frame.get_or_insert_with(|| Frame::new(0, self.n));
            owb_dsp::mix::mix_into(&mut target.xy, bed.frame(self.frames, self.n), self.mix_gains);
        }
        // The post-mix frame the device is fed goes on the frame bus (issue #36): the
        // preview and the Stage draw this block instead of evaluating the document at the
        // polled beat. With no beat the block is the zeroed frame the thread writes to the
        // sink (the same `n`, so the tube draws the flat trace).
        if let Some(bus) = &self.bus {
            let beat = match self.show.beat_now(now_secs) {
                Ok(Some(beat)) => beat,
                _ => self.last_beat,
            };
            let (n, xy) = match &frame {
                Some(f) => (f.n, f.xy.clone()),
                None => (self.n, vec![0.0; self.n as usize * 2]),
            };
            let echo = if self.music.is_some() {
                [
                    self.mix_gains.shape[0],
                    self.mix_gains.shape[1],
                    self.mix_gains.music[0],
                    self.mix_gains.music[1],
                ]
            } else {
                // No channel B: the shape plays at unity, the music pair is silent.
                [1.0, 1.0, 0.0, 0.0]
            };
            bus.publish(FrameBlock::new(self.frames, n, LIVE_FS, xy, echo, beat));
        }
        // The take records after the frame it belongs to: the beat the desk heard is the one
        // the move is stamped with (absolute time, so asking twice changes nothing).
        if self.recording {
            if let Ok(Some(beat)) = self.show.beat_now(now_secs) {
                self.record_take(beat);
            }
        }
        self.frames += 1;
        if frame.is_none() {
            self.silent += 1;
        }
        Ok(frame)
    }

    /// Feed every datagram the listener holds to `ShowRuntime::on_osc` at `now_secs`.
    ///
    /// Bounded per turn (a flood must not starve the frame clock); a malformed
    /// datagram, an unknown address and an argument the verb refuses are all
    /// counted out by `on_osc` itself and simply not tallied here.
    ///
    /// Issue #33: a `/owb/param/<group>/<name>` write is the registry route. `to_param`
    /// clamps the value through the spec; `ShowRuntime::on_osc` writes it into the session's
    /// automation lane (`Layer::Automation`) so the next frame renders it, and the clamped
    /// value is mirrored into the app's controller runtime so the Rack preview, the Rack
    /// play thread and the preview header `cc` echo follow it (the same route a CC binding
    /// takes). The write counts in `osc_params` (and `osc_messages`); a malformed or
    /// unknown route is ignored and counted in `osc_ignored`, never fatal.
    fn drain_osc(&mut self, now_secs: f64) {
        let Some(socket) = self.osc.as_ref() else {
            return;
        };
        let mut buf = [0u8; 2048];
        for _ in 0..64 {
            let (len, _from) = match socket.recv_from(&mut buf) {
                Ok(received) => received,
                // WouldBlock (nothing queued) and any socket error end the turn.
                Err(_) => break,
            };
            let Some(msg) = osc::decode(&buf[..len]) else {
                continue;
            };
            let address = msg.address.clone();
            if let Some(route) = osc::to_param(&msg) {
                match route {
                    Ok(osc::ParamRoute::Set(param)) => {
                        if self.show.on_osc(&msg, now_secs, self.quantise) {
                            self.osc_messages += 1;
                            self.osc_params += 1;
                            self.last_message = Some(address);
                            if let Some(cc) = self.cc.as_ref() {
                                cc.set_live_param(param.param.id, param.value);
                            }
                        } else {
                            // A trigger row bound to the same path refused it (or the
                            // session refused the write): not applied, so not counted as one.
                            self.osc_ignored += 1;
                        }
                    }
                    // The query form has no reply path and a malformed route is one of the
                    // `ParamError` cases: ignored and counted, never fatal.
                    Ok(osc::ParamRoute::Query(_)) | Err(_) => self.osc_ignored += 1,
                }
                continue;
            }
            if self.show.on_osc(&msg, now_secs, self.quantise) {
                self.osc_messages += 1;
                self.last_message = Some(address);
            }
        }
    }

    /// The snapshot the UI polls, built right after a turn: the playhead from
    /// `Session::position`, the inputs, and the run's counters. `running` is
    /// false for the final snapshot.
    fn snapshot(&mut self, now_secs: f64, running: bool, error: Option<String>) -> LiveStatus {
        // A run that ends (STOP, or a refusal after it started) publishes whatever take it
        // was holding, so a stop mid-recording does not lose the moves already recorded.
        if !running && !self.take.is_empty() {
            self.publish_take();
        }
        let playing = self.show.is_playing(now_secs);
        let held = self.show.is_held();
        let (beat, cue_index, beat_in_cue, bpm, total_beats);
        // `position` reports a refused scene launch as an error; the playhead itself is still
        // valid, so a failed launch falls back to the last reported position instead of
        // blanking the panel.
        match self.show.position(now_secs).unwrap_or(None) {
            Some(pos) => {
                beat = pos.beat;
                cue_index = pos.cue_index;
                beat_in_cue = pos.beat_in_cue;
                bpm = pos.bpm;
                total_beats = pos.total_beats;
                self.last_beat = beat;
                self.last_bpm = bpm;
            }
            None => {
                // A stopped transport (or a MIDI clock before lock) has no beat: report
                // where the playhead stood, so the panel does not blank.
                beat = self.last_beat;
                bpm = self.last_bpm;
                total_beats = self.total_beats;
                let pos = self.show.project().locate(beat);
                cue_index = pos.cue_index;
                beat_in_cue = pos.beat_in_cue;
            }
        }
        let state = if !running {
            "stopped"
        } else if held {
            "held"
        } else if playing {
            "playing"
        } else {
            "stopped"
        };
        LiveStatus {
            running,
            dry: self.dry,
            clock: self.clock.name().to_string(),
            quantise: quantise_name(self.quantise).to_string(),
            bpm,
            device: self.device.clone(),
            music: self.music_path.clone(),
            mix_shape: self.music_path.as_ref().map(|_| self.mix_gains.shape),
            mix_music: self.music_path.as_ref().map(|_| self.mix_gains.music),
            midi_port: self.midi.as_ref().map(|(_, port)| port.clone()),
            osc_port: self.osc_port,
            beat,
            cue_index,
            cue_name: self.cue_names.get(cue_index).cloned().unwrap_or_default(),
            beat_in_cue,
            total_beats,
            playing,
            held,
            state: state.to_string(),
            frames: self.frames,
            silent_frames: self.silent,
            osc_messages: self.osc_messages,
            last_message: self.last_message.clone(),
            osc_params: self.osc_params,
            osc_ignored: self.osc_ignored,
            underruns: self.underruns,
            underruns_startup: self.underruns_startup,
            underruns_drain: self.underruns_drain,
            underruns_xrun: self.underruns_xrun,
            latency_ms: self.latency_ms,
            realtime_denied: self.realtime_denied,
            armed: self.armed,
            recording: self.recording,
            take_moves: self.take.len(),
            last_fire: self.last_fire.clone(),
            scene: self.show.current_scene().map(str::to_string),
            error,
        }
    }
}

/// Why one frame write stopped: the transport is shutting down, or the device is
/// not draining.
enum PushError {
    Stopped,
    Failed(String),
}

/// Queue one frame on the device, waiting for ring room instead of failing when
/// the producer runs ahead of the callback (the `owb project play` rule), and
/// giving up when the run is being stopped or the device has stopped draining.
fn push_live_frame(sink: &mut CpalSink, frame: &Frame, stop: &AtomicBool) -> Result<(), PushError> {
    let need = sink.slots_for(frame.n as usize);
    if need > sink.ring_capacity_samples() {
        return Err(PushError::Failed(format!(
            "live: one frame needs {need} ring slots but the ring holds {}",
            sink.ring_capacity_samples()
        )));
    }
    let deadline = Instant::now() + LIVE_RING_WAIT;
    while sink.queued_samples() + need > sink.ring_capacity_samples() {
        if stop.load(Ordering::Relaxed) {
            return Err(PushError::Stopped);
        }
        if Instant::now() >= deadline {
            return Err(PushError::Failed(format!(
                "live: the audio device stopped draining (queued {} of {} samples); \
                 last error: {:?}",
                sink.queued_samples(),
                sink.ring_capacity_samples(),
                sink.last_error()
            )));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    sink.write(frame)
        .map_err(|err| PushError::Failed(format!("live: cannot write to the device: {err}")))
}

/// The live thread's shared state: the stop flag, the snapshot the UI polls, the channel the
/// desk's buttons post to and the take the recorder publishes.
struct LiveShared {
    stop: AtomicBool,
    status: Mutex<LiveStatus>,
    /// The running transport's command channel; `None` before the thread has opened (and
    /// after the handle dropped it).
    commands: Mutex<Option<mpsc::Sender<LiveCommand>>>,
    /// The last finished take, read by `live_take`.
    take: Arc<Mutex<TakeSlot>>,
    /// The show's frame bus (issue #36): the live thread publishes the post-mix block
    /// the sink is fed, the preview reads it latest-wins.
    frames: FrameBus,
}

impl LiveShared {
    fn new(frames: FrameBus) -> Self {
        Self {
            stop: AtomicBool::new(false),
            status: Mutex::new(LiveStatus::default()),
            commands: Mutex::new(None),
            take: Arc::new(Mutex::new(TakeSlot::default())),
            frames,
        }
    }

    /// Post one command into the run. `Err` when no transport thread is listening.
    fn post(&self, command: LiveCommand) -> Result<(), String> {
        let sender = self
            .commands
            .lock()
            .map_err(|_| "live: the command channel is unavailable".to_string())?
            .clone();
        match sender {
            Some(sender) => sender
                .send(command)
                .map_err(|_| "live: the transport thread has ended".to_string()),
            None => Err("live: no run is listening for commands (start the transport)".to_string()),
        }
    }

    /// The last finished take.
    fn take(&self) -> Vec<AutoMove> {
        self.take
            .lock()
            .map(|slot| slot.moves.clone())
            .unwrap_or_default()
    }
}

fn publish_live_status(shared: &LiveShared, status: LiveStatus) {
    if let Ok(mut slot) = shared.status.lock() {
        *slot = status;
    }
}

/// Force the shared snapshot to report a stopped run: the belt-and-braces invariant
/// `LiveHandle::stop` applies after joining the thread, so a thread that died between
/// publishing `running: true` and its final snapshot cannot leave `live_status` showing
/// a live transport that no longer exists.
fn force_live_stopped(shared: &LiveShared) {
    if let Ok(mut slot) = shared.status.lock() {
        slot.running = false;
    }
}

/// The error a `live_start` whose thread never completed its ready handshake reports
/// (issue R10): a timeout and a thread that exited before answering are different
/// failures — a dead thread (a panic in the audio/MIDI backend) must not be shown to
/// the user as a 15-second timeout that did not take 15 seconds.
fn live_start_failure(error: &mpsc::RecvTimeoutError, timeout: Duration) -> String {
    match error {
        mpsc::RecvTimeoutError::Timeout => format!(
            "live: the transport did not start within {} s",
            timeout.as_secs()
        ),
        mpsc::RecvTimeoutError::Disconnected => {
            "live: the transport thread exited before it started (a panic in the audio/MIDI \
             backend?)"
                .to_string()
        }
    }
}

/// One live run's thread: open everything (reporting any refusal through `ready`
/// before the loop starts), then pump frames until stopped.
fn live_thread(
    path: String,
    options: LiveOptions,
    shared: Arc<LiveShared>,
    ready: mpsc::Sender<Result<LiveStatus, String>>,
    cc: Option<CcRuntime>,
) {
    let mut runner = match LiveRunner::open_with_cc(&path, &options, cc.as_ref()) {
        Ok(runner) => runner,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    // Inputs next, then the device (the CLI's order: a dead OSC port or MIDI port
    // never opens the device, and a dead device never starts the transport).
    if options.osc_port != 0 {
        if let Err(err) = runner.listen(options.osc_port) {
            let _ = ready.send(Err(err));
            return;
        }
    }
    let mut sink = if options.dry {
        None
    } else {
        let mut sink = CpalSink::new();
        if let Some(device) = &options.device {
            sink = sink.with_device(device.clone());
        }
        if let Err(err) = sink.open(LIVE_FS, 2) {
            let label = options
                .device
                .as_deref()
                .map(|device| format!("device {device:?}"))
                .unwrap_or_else(|| "the default output device".to_string());
            let _ = ready.send(Err(format!(
                "live: cannot open audio output at {LIVE_FS} Hz stereo on {label}: {err}\n  \
                 start the transport with dry mode (device-free) or pick an output from \
                 live_devices"
            )));
            return;
        }
        runner.device = Some(format!("{:?} ({})", sink.device_name(), sink.device_id()));
        Some(sink)
    };

    // The show's frame bus (issue #36): a previous run's blocks are gone, and this run's
    // turns publish the post-mix frame the sink is fed for the preview to draw.
    let bus = shared.frames.clone();
    bus.clear();
    runner.set_bus(bus.clone());
    // The desk's buttons: the channel is created here, its sender published to the handle,
    // and the take slot shared so `live_take` reads what the recorder publishes.
    let (command_tx, command_rx) = mpsc::channel();
    runner.set_commands(command_rx);
    runner.take_out = Some(Arc::clone(&shared.take));
    if let Ok(mut slot) = shared.commands.lock() {
        *slot = Some(command_tx);
    }
    // A take from a previous run is not this run's: the slot starts empty.
    if let Ok(mut slot) = shared.take.lock() {
        slot.moves.clear();
    }

    runner.start_transport();
    let startup = runner.snapshot(0.0, true, None);
    publish_live_status(&shared, startup.clone());
    if ready.send(Ok(startup)).is_err() {
        // The command that asked for this run timed out (or its receiver was dropped):
        // do not play on, and publish a final stopped snapshot so `live_status` / `stop`
        // never report a dead run as running.
        if let Some(mut sink) = sink {
            sink.close();
        }
        let final_status = runner.snapshot(0.0, false, Some("live: start canceled".to_string()));
        publish_live_status(&shared, final_status);
        return;
    }

    let dt = runner.dt;
    let dry = runner.dry;
    // Lead of the internal-clock feeder (0 in dry mode and under a MIDI clock:
    // the dry run steps a deterministic grid, and a MIDI clock is the beat
    // itself). Frame k is due at max(0, k - lead) . dt; the first `lead` frames
    // are written back to back, each advancing the clock one dt, so they are
    // the grid beats 0, dt, 2.dt ... and not `lead` copies of beat 0.
    let lead_frames: u64 = if dry || runner.clock != ClockKind::Internal {
        0
    } else {
        (LIVE_LEAD_S / dt).round().max(0.0) as u64
    };
    let start = Instant::now();
    let mut last_wall = start;
    let mut k: u64 = 0;
    let mut error: Option<String> = None;
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        let now = if dry {
            k as f64 * dt
        } else {
            start.elapsed().as_secs_f64()
        };
        if !dry && runner.clock == ClockKind::Internal {
            if k == 0 {
                last_wall = Instant::now();
            } else if k <= lead_frames {
                // Prefill: the next grid beat, one dt per frame.
                runner.advance(dt);
                last_wall = Instant::now();
            } else {
                let tick = Instant::now();
                let step = tick
                    .saturating_duration_since(last_wall)
                    .as_secs_f64()
                    .min(LIVE_MAX_CLOCK_STEP);
                last_wall = tick;
                runner.advance(step);
            }
        }
        let frame = match runner.turn(now) {
            Ok(frame) => frame,
            Err(err) => {
                error = Some(format!("live: frame {k}: {err}"));
                break;
            }
        };
        if let Some(sink) = sink.as_mut() {
            let silence;
            let frame = match &frame {
                Some(frame) => frame,
                None => {
                    // No beat (stopped, or a MIDI clock before lock): a silence frame keeps
                    // the device fed at the frame rate, so a later Start lands on an
                    // unbroken stream.
                    silence = Frame::new(0, runner.n);
                    &silence
                }
            };
            match push_live_frame(sink, frame, &shared.stop) {
                Ok(()) => {}
                Err(PushError::Stopped) => break,
                Err(PushError::Failed(err)) => {
                    error = Some(err);
                    break;
                }
            }
        }
        // Issue #49: the same telemetry the Rack status carries — underruns split by
        // cause, the estimated output latency (ring fill + device lead) and whether
        // the backend refused the real-time promotion.
        match sink.as_ref() {
            Some(sink) => {
                let counts = sink.underruns();
                runner.underruns = counts.total();
                runner.underruns_startup = counts.startup;
                runner.underruns_drain = counts.drain;
                runner.underruns_xrun = counts.xrun;
                let rate = f64::from(sink.sample_rate()).max(1.0);
                let fill_ms = sink.queued_samples() as f64 / (2.0 * rate) * 1000.0;
                runner.latency_ms = fill_ms + sink.device_latency_ms();
                runner.realtime_denied = sink.realtime_denied();
            }
            None => {
                runner.underruns = 0;
                runner.underruns_startup = 0;
                runner.underruns_drain = 0;
                runner.underruns_xrun = 0;
                runner.latency_ms = 0.0;
                runner.realtime_denied = false;
            }
        }
        publish_live_status(&shared, runner.snapshot(now, true, None));
        k += 1;
        if dry {
            // The deterministic clock: frame k is produced at beat k . dt . bpm / 60.
            runner.advance(dt);
        }
        // Pace to the frame rate: frame k is due at t0 + max(0, k - lead) . dt.
        // The ring alone would pace the run, but the lead keeps the frame the
        // device is playing and the frame `live_status` reports close together,
        // without letting the ring go dry on a hiccup.
        let due = k as f64 - lead_frames as f64;
        if due > 0.0 {
            let target = start + Duration::from_secs_f64(due * dt);
            let now_i = Instant::now();
            if target > now_i {
                std::thread::sleep(target - now_i);
            }
        }
    }
    if let Some(mut sink) = sink {
        sink.close();
    }
    // The run's live OSC parameter writes were live control, not document state: release
    // them so the Rack surfaces fall back to the authored values now that the run ended.
    if let Some(cc) = runner.cc.as_ref() {
        cc.clear_live_params();
    }
    let now = if dry {
        k as f64 * dt
    } else {
        start.elapsed().as_secs_f64()
    };
    let final_status = runner.snapshot(now, false, error);
    publish_live_status(&shared, final_status);
    bus.clear();
}

/// The app's one live transport. `live_start` refuses a second run by stopping the
/// previous one (joining its thread) first; `live_stop` leaves the last snapshot in
/// place so the panel still shows where the playhead stopped.
#[derive(Clone, Default)]
pub struct LiveHandle {
    slot: Arc<Mutex<LiveSlot>>,
    /// The app's MIDI CC runtime: a `clock: "midi"` run follows the port its reader
    /// already opened instead of opening the device twice.
    cc: Option<CcRuntime>,
    /// The show's one frame bus: every run publishes its post-mix frames here and the
    /// preview handle reads it (issue #36). One bus across runs so the preview's seq
    /// cursor stays meaningful (the bus never recycles a seq).
    frames: FrameBus,
}

#[derive(Default)]
struct LiveSlot {
    shared: Option<Arc<LiveShared>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LiveHandle {
    #[cfg(test)]
    fn new() -> Self {
        Self::default()
    }

    fn with_cc(cc: Option<CcRuntime>) -> Self {
        Self {
            slot: Arc::new(Mutex::new(LiveSlot::default())),
            cc,
            frames: FrameBus::new(),
        }
    }

    /// The show's frame bus, shared with the preview handle (issue #36).
    pub fn frame_bus(&self) -> FrameBus {
        self.frames.clone()
    }

    /// Start a run and return its first snapshot. Blocks until the thread has opened
    /// the project, the OSC listener, the MIDI port and the device, so a refusal (a
    /// missing file, a busy port, a dead device, a MIDI clock with no port) comes
    /// back as this call's error instead of a run that silently plays nothing.
    fn start(&self, path: String, options: LiveOptions) -> Result<LiveStatus, String> {
        self.stop();
        let shared = Arc::new(LiveShared::new(self.frames.clone()));
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        let thread_cc = self.cc.clone();
        let thread = std::thread::Builder::new()
            .name("owb-live".into())
            .spawn(move || live_thread(path, options, thread_shared, ready_tx, thread_cc))
            .map_err(|err| format!("live: cannot spawn the transport thread: {err}"))?;
        {
            let mut slot = self
                .slot
                .lock()
                .map_err(|_| "live transport unavailable".to_string())?;
            slot.shared = Some(Arc::clone(&shared));
            slot.thread = Some(thread);
        }
        match ready_rx.recv_timeout(LIVE_START_TIMEOUT) {
            Ok(Ok(status)) => Ok(status),
            Ok(Err(err)) => {
                self.stop();
                Err(err)
            }
            Err(kind) => {
                self.stop();
                Err(live_start_failure(&kind, LIVE_START_TIMEOUT))
            }
        }
    }

    /// Stop the run (if any), join its thread and return the last snapshot.
    fn stop(&self) -> LiveStatus {
        let (shared, thread) = match self.slot.lock() {
            Ok(mut slot) => (slot.shared.clone(), slot.thread.take()),
            Err(_) => (None, None),
        };
        if let Some(shared) = &shared {
            shared.stop.store(true, Ordering::Relaxed);
        }
        if let Some(thread) = thread {
            let _ = thread.join();
        }
        if let Some(shared) = &shared {
            // After the join no thread can publish again: a snapshot still claiming
            // `running: true` (the ready handshake failed before the final publish, or the
            // thread panicked) would keep the UI's LIVE pill lit for the rest of the process.
            force_live_stopped(shared);
        }
        self.status()
    }

    /// Post one command into the running transport (`live_arm` / `live_record` /
    /// `live_fire`) and return the snapshot **after** the run has applied it (issue #71).
    ///
    /// The command is followed by a `LiveCommand::Sync` on the same channel; the run drains
    /// in FIFO order and replies from its next turn's drain with a snapshot of the state the
    /// command produced (for `live_record(false)` the take is already published and
    /// `recording` is false). Before this, the reply was the snapshot at the time of the
    /// call, so the UI's immediate `live_take` read an empty slot.
    fn command(&self, command: LiveCommand) -> Result<LiveStatus, String> {
        let shared = self.slot.lock().ok().and_then(|slot| slot.shared.clone());
        let Some(shared) = shared else {
            return Err("live: no run is listening for commands (start the transport)".to_string());
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        shared.post(command)?;
        shared.post(LiveCommand::Sync(reply_tx))?;
        match reply_rx.recv_timeout(LIVE_COMMAND_TIMEOUT) {
            Ok(status) => Ok(status),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
                "live: the transport did not apply the command within {} s",
                LIVE_COMMAND_TIMEOUT.as_secs()
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("live: the transport thread ended before applying the command".to_string())
            }
        }
    }

    /// The last finished take (empty when nothing has been recorded this run).
    fn take(&self) -> Vec<AutoMove> {
        let shared = self.slot.lock().ok().and_then(|slot| slot.shared.clone());
        shared.map(|shared| shared.take()).unwrap_or_default()
    }

    /// The last snapshot; `running: false` once the thread has ended.
    fn status(&self) -> LiveStatus {
        let shared = self.slot.lock().ok().and_then(|slot| slot.shared.clone());
        match shared {
            Some(shared) => shared
                .status
                .lock()
                .map(|status| status.clone())
                .unwrap_or_default(),
            None => LiveStatus::default(),
        }
    }
}

// ----------------------------------------------------------------------------
// Worker thread + Tauri commands

/// Longest a command waits for the render worker before it reports a timeout (issue #73).
///
/// The reply used to be an unbounded `recv()`: a job that hangs (a pathological graph, a wedged
/// import, a deadlocked band barrier) left the `spawn_blocking` thread and the webview's promise
/// waiting forever — no banner, no retry, no way back except restarting the app. The longest
/// *legitimate* job is a full replay to the [`MAX_FRAME`] ceiling (10 000 frames, ~2 min 47 s of
/// timeline) plus its composite: seconds on the dev box, well under a minute on a slow host, so
/// two minutes keeps the headroom and still bounds a hang.
///
/// A timeout is reported, not enforced: the job keeps running on the worker (a Rust thread
/// cannot be killed safely), and the next command queues behind it.
const REPLY_TIMEOUT: Duration = Duration::from_secs(120);

enum Job {
    Render(RenderRequest, mpsc::Sender<Result<RenderResponse, String>>),
    /// Binary preview (issue #29): `[u32 LE meta_len][meta JSON][frame bytes]`.
    RenderRaw(RenderRequest, mpsc::Sender<Result<Vec<u8>, String>>),
    /// PNG export (issue #72): `expect_frame` is the frame index the client saw, refused if the
    /// worker has moved on by the time the job runs.
    SavePng {
        path: String,
        expect_frame: Option<u64>,
        reply: mpsc::Sender<Result<(), String>>,
    },
    /// Preview transport (`preview.rs`): one frame for the preview thread, through
    /// the same engine state as the Rack / project commands.
    Preview(
        crate::preview::PreviewJob,
        mpsc::Sender<Result<crate::preview::PreviewFrame, String>>,
    ),
    /// Project screen (issue #30): open / save a `.owb`, render a beat, fire a trigger.
    ProjectOpen(String, mpsc::Sender<Result<ProjectDoc, String>>),
    /// The untitled empty document SEQ opens on when no `.owb` is open (`project_new`).
    ProjectNew(mpsc::Sender<Result<ProjectDoc, String>>),
    /// Read a graph document back into registry values (`graph_read_params`).
    GraphReadParams(String, mpsc::Sender<Result<RackSeed, String>>),
    ProjectSave {
        path: String,
        edits: ProjectEdits,
        reply: mpsc::Sender<Result<ProjectDoc, String>>,
    },
    ProjectRender(ProjectRenderRequest, mpsc::Sender<Result<Vec<u8>, String>>),
    /// SEQ deck-rail thumbnail (issue #22): one cue's first settled frame as PNG.
    ProjectThumbnail(
        ProjectThumbnailRequest,
        mpsc::Sender<Result<ProjectThumbnail, String>>,
    ),
    /// Apply the Settings **Replay tail (frames)** value to the Rack renderer (#22).
    ReplayPolicy {
        tail_frames: u32,
        reply: mpsc::Sender<Result<(), String>>,
    },
    /// Preview-only transport override: bpm / loop of the open document's engine (no
    /// file write).
    ProjectTransport {
        bpm: f64,
        looping: bool,
        reply: mpsc::Sender<Result<(), String>>,
    },
    ProjectTrigger {
        beat: f64,
        trigger: Trigger,
        reply: mpsc::Sender<Result<TriggerOutcome, String>>,
    },
    /// Parameter IPC: the registry-backed value store lives with the engine, so
    /// reads and writes round-trip the render worker like every other document operation.
    GetParams(mpsc::Sender<Result<HashMap<String, f64>, String>>),
    SetParam {
        id: String,
        value: f64,
        reply: mpsc::Sender<Result<f64, String>>,
    },
    /// Reset every parameter to its registry default and the live transform to identity,
    /// replying with the fresh snapshot (Rack reset).
    ResetParams(mpsc::Sender<Result<HashMap<String, f64>, String>>),
    /// Test-only (issue #73): panics or sleeps *inside the job body*, so the worker's panic
    /// recovery and the reply timeout can be exercised without a GTK/WebKit window.
    #[cfg(test)]
    Probe {
        panic: bool,
        sleep_ms: u64,
        reply: mpsc::Sender<Result<(), String>>,
    },
}

/// The message of a caught panic payload, for the error the UI shows.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Run one job body **catching a panic**, so the worker loop survives it (issue #73).
///
/// A panic inside a job used to unwind the worker thread: the in-flight reply channel closed
/// ("render worker dropped reply"), the next `rx.recv()` returned `Err`, and the thread exited —
/// so every later command failed with "render worker stopped" and rendering stayed dead for the
/// rest of the process, with no restart path. A job is arithmetic over the caller's graph; one
/// bad input must cost one frame, not the session.
///
/// The engine's **render caches** are rebuilt after a panic rather than the whole engine
/// (issue R5): an unwind can leave the cached plan, the simulator's planes or the raster
/// buffers half-written, so `reset_caches` drops those while keeping the open `.owb`
/// document and the parameter store — the session survives a bad job and the next request
/// compiles its own graph and replays from scratch. The panic is still reported through
/// the job's reply channel, so the UI shows a banner instead of a frame that never arrives.
fn guarded<T, F>(engine: &mut Engine, what: &str, reply: mpsc::Sender<Result<T, String>>, body: F)
where
    F: FnOnce(&mut Engine) -> Result<T, String>,
{
    let out = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(engine))) {
        Ok(out) => out,
        Err(payload) => {
            engine.reset_caches();
            Err(format!(
                "{what} panicked in the render worker ({}); the worker recovered and the next \
                 request re-renders from scratch",
                panic_message(payload.as_ref())
            ))
        }
    };
    let _ = reply.send(out);
}

struct EngineHandle {
    tx: Mutex<Sender<Job>>,
}

impl EngineHandle {
    #[cfg(test)]
    fn start() -> Self {
        Self::start_with_cc(None)
    }

    fn start_with_cc(cc: Option<CcRuntime>) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("owb-render".into())
            .spawn(move || {
                let mut engine = Engine::new();
                engine.cc = cc;
                // The loop outlives every job (issue #73): `guarded` turns a panic into an error
                // reply, so `recv()` keeps answering until the last sender is dropped.
                while let Ok(job) = rx.recv() {
                    match job {
                        Job::Render(req, reply) => {
                            guarded(&mut engine, "render", reply, |e| e.render(&req))
                        }
                        Job::RenderRaw(req, reply) => {
                            guarded(&mut engine, "render_raw", reply, |e| {
                                e.render_raw_preview(&req)
                            })
                        }
                        Job::SavePng {
                            path,
                            expect_frame,
                            reply,
                        } => guarded(&mut engine, "save_png", reply, |e| {
                            e.save_last_png_for(&path, expect_frame)
                        }),
                        Job::Preview(job, reply) => {
                            guarded(&mut engine, "preview", reply, |e| e.preview_frame(job))
                        }
                        Job::ProjectOpen(path, reply) => {
                            guarded(&mut engine, "project_open", reply, |e| {
                                e.project_open(&path)
                            })
                        }
                        Job::ProjectNew(reply) => {
                            guarded(&mut engine, "project_new", reply, |e| e.project_new())
                        }
                        Job::GraphReadParams(graph, reply) => {
                            guarded(&mut engine, "graph_read_params", reply, |e| {
                                e.graph_read_params(&graph)
                            })
                        }
                        Job::ProjectSave { path, edits, reply } => {
                            guarded(&mut engine, "project_save", reply, |e| {
                                e.project_save(&path, &edits)
                            })
                        }
                        Job::ProjectRender(req, reply) => {
                            guarded(&mut engine, "project_render", reply, |e| {
                                e.project_frame_raw(&req)
                            })
                        }
                        Job::ProjectThumbnail(req, reply) => {
                            guarded(&mut engine, "project_thumbnail", reply, |e| {
                                e.project_thumbnail(&req)
                            })
                        }
                        Job::ReplayPolicy { tail_frames, reply } => {
                            guarded(&mut engine, "replay_policy", reply, |e| {
                                e.set_seek_tail(tail_frames);
                                Ok(())
                            })
                        }
                        Job::ProjectTransport {
                            bpm,
                            looping,
                            reply,
                        } => guarded(&mut engine, "project_transport", reply, |e| {
                            e.project_transport(bpm, looping)
                        }),
                        Job::ProjectTrigger {
                            beat,
                            trigger,
                            reply,
                        } => guarded(&mut engine, "project_trigger", reply, |e| {
                            match e.project() {
                                Some(project) => resolve_trigger(project, beat, &trigger),
                                None => Err("no project open".to_string()),
                            }
                        }),
                        Job::GetParams(reply) => {
                            guarded(&mut engine, "get_params", reply, |e| Ok(e.params()))
                        }
                        Job::SetParam { id, value, reply } => {
                            guarded(&mut engine, "set_param", reply, |e| e.set_param(&id, value))
                        }
                        Job::ResetParams(reply) => {
                            guarded(&mut engine, "reset_params", reply, |e| Ok(e.reset_params()))
                        }
                        #[cfg(test)]
                        Job::Probe {
                            panic,
                            sleep_ms,
                            reply,
                        } => guarded(&mut engine, "probe", reply, |_e| {
                            if panic {
                                panic!("probe job (issue #73)");
                            }
                            std::thread::sleep(Duration::from_millis(sleep_ms));
                            Ok(())
                        }),
                    }
                }
            })
            .expect("spawn render worker");
        Self { tx: Mutex::new(tx) }
    }

    fn sender(&self) -> Result<Sender<Job>, String> {
        self.tx
            .lock()
            .map(|s| s.clone())
            .map_err(|_| "render worker unavailable".to_string())
    }
}

/// Send one job and wait for its reply, with a **bounded** wait (issue #73).
///
/// The three failure modes are distinct on purpose, because the UI shows the string:
/// - `"render worker stopped"` — the queue is gone (the worker thread is dead).
/// - `"render worker did not answer within …"` — the job is still running; the reply channel is
/// alive but nothing came back inside [`REPLY_TIMEOUT`].
/// - `"render worker dropped reply"` — the worker dropped the reply sender without answering
/// (it can no longer happen through a job panic, which `guarded` catches).
fn roundtrip<T, F>(tx: Sender<Job>, timeout: Duration, make: F) -> Result<Result<T, String>, String>
where
    T: Send + 'static,
    F: FnOnce(mpsc::Sender<Result<T, String>>) -> Job,
{
    let (reply_tx, reply_rx) = mpsc::channel();
    tx.send(make(reply_tx))
        .map_err(|_| "render worker stopped".to_string())?;
    match reply_rx.recv_timeout(timeout) {
        Ok(out) => Ok(out),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
            "render worker did not answer within {} s — the job is still running and the next \
             command queues behind it",
            timeout.as_secs_f64()
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err("render worker dropped reply".to_string()),
    }
}

/// Round-trip one job through the render worker. Generic over the reply type so the
/// JSON command (`RenderResponse`) and the binary preview command (`Vec<u8>`) share
/// the queue, the blocking bridge and the error strings.
async fn on_worker<T, F>(handle: &EngineHandle, make: F) -> Result<Result<T, String>, String>
where
    T: Send + 'static,
    F: FnOnce(mpsc::Sender<Result<T, String>>) -> Job + Send + 'static,
{
    let tx = handle.sender()?;
    tauri::async_runtime::spawn_blocking(move || {
        // The annotation pins `roundtrip`'s reply type to this call's `T`.
        let queued: Result<Result<T, String>, String> = roundtrip(tx, REPLY_TIMEOUT, make);
        queued
    })
    .await
    // The join error and the queue/timeout layer collapse here; the job's own reply is `out`.
    .map_err(|e| format!("render task failed: {e}"))?
}

#[tauri::command]
fn boot() -> BootInfo {
    boot_info()
}

/// The parameter registry (`docs/live-design.md` §4) in table order: every
/// `owb-params` spec as JSON — id, label, unit, min/max/default/step, class
/// (`"signal" | "screen" | "verb"`), `automatable`, and the ordered `discrete` list for
/// a stepped selector (or `null`). The Rack builds its controls from this one table.
#[tauri::command]
fn param_registry() -> Vec<params::ParamView> {
    params::registry_views()
}

/// Every registry id with its current resolved value. Values start at the spec
/// defaults and follow `set_param` and the compiled document's `transform` node; an id
/// is never absent.
#[tauri::command]
async fn get_params(handle: State<'_, EngineHandle>) -> Result<HashMap<String, f64>, String> {
    on_worker(&handle, Job::GetParams).await?
}

/// Set one parameter by id: an unknown id is an `Err`; otherwise the value is
/// clamped by its registry spec, stored, written through to the live document where the
/// id names a graph parameter (today the `transform` node's `tx/ty/rz/sx/sy`), and the
/// clamped value is returned.
#[tauri::command]
async fn set_param(handle: State<'_, EngineHandle>, id: String, value: f64) -> Result<f64, String> {
    on_worker(&handle, move |reply| Job::SetParam { id, value, reply }).await?
}

/// Reset every parameter to its registry default and the live transform to identity
/// (Rack reset); replies with the fresh parameter snapshot.
#[tauri::command]
async fn reset_params(handle: State<'_, EngineHandle>) -> Result<HashMap<String, f64>, String> {
    on_worker(&handle, Job::ResetParams).await?
}

/// Build the Rack's single-oscillation graph from the registry values (pure — no
/// worker round-trip) and return it as graph JSON.
#[tauri::command]
fn rack_graph(req: owb_project::rack::RackRequest) -> Result<String, String> {
    owb_project::rack::rack_graph(&req)?
        .to_json()
        .map_err(|e| e.to_string())
}

/// The track bundle of a motion preset (`owb_project::motion::preset_tracks`) — the
/// Motion Tracks sheet opens on a preset as a read-only list of exactly the tracks the
/// engine evaluates, and **Copy to custom** materialises them as the oscillation's own
/// `tracks`. `custom` has no bundle of its own (the sheet edits the document's tracks);
/// the legacy `spin` spelling resolves like `spin_z`.
#[tauri::command]
fn motion_preset_tracks(
    preset: String,
    amp: f64,
    period_beats: f64,
    phase: f64,
) -> Result<Vec<owb_project::MotionTrack>, String> {
    let parsed = MotionPreset::parse(&preset)
        .ok_or_else(|| format!("unknown motion preset {preset:?}"))?;
    Ok(owb_project::motion::preset_tracks(
        parsed,
        amp,
        period_beats,
        phase,
    ))
}

/// The app settings from `<app config dir>/settings.json`; defaults when the file is
/// missing or malformed. `Err` when the config directory cannot be resolved.
#[tauri::command]
fn get_settings(app: tauri::AppHandle) -> Result<AppSettings, String> {
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("app config dir: {e}"))?;
    Ok(settings::load(&dir))
}

/// Normalize and save the app settings to `<app config dir>/settings.json` atomically,
/// then apply the MIDI-IN choice to the CC runtime (open / close the input reader) and
/// the **Replay tail (frames)** value to the render worker's fast-seek cap (issue #22).
/// `Err` when the config directory cannot be resolved, the write fails or the worker
/// does not answer the replay-policy job.
#[tauri::command]
async fn save_settings(
    app: tauri::AppHandle,
    cc: State<'_, CcRuntime>,
    handle: State<'_, EngineHandle>,
    video_out: State<'_, video_out::VideoOutHandle>,
    mut settings: AppSettings,
) -> Result<(), String> {
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("app config dir: {e}"))?;
    crate::settings::normalize(&mut settings);
    crate::settings::save(&dir, &settings)?;
    cc.apply_midi_settings(settings.midi_in_enabled, settings.midi_in_port.as_deref());
    video_out.configure(settings.video_out, &settings.video_out_name);
    let tail_frames = settings.replay_tail_frames;
    on_worker(&handle, move |reply| Job::ReplayPolicy {
        tail_frames,
        reply,
    })
    .await?
}

#[tauri::command]
async fn render(
    handle: State<'_, EngineHandle>,
    req: RenderRequest,
) -> Result<RenderResponse, String> {
    match on_worker(&handle, move |tx| Job::Render(req, tx)).await? {
        Ok(resp) => Ok(resp),
        Err(err) => Err(err),
    }
}

/// Binary live-preview render (issue #29): replies with
/// `[u32 LE meta_len][meta JSON][frame bytes]` as an `ipc::Response` body, which
/// Tauri delivers to the webview as an `ArrayBuffer` (content type
/// `application/octet-stream` → `response.arrayBuffer()` in the IPC protocol),
/// so the pixels never pass through base64 or a JSON string. Errors go back as the
/// normal JSON error reply.
#[tauri::command]
async fn render_raw(
    handle: State<'_, EngineHandle>,
    req: RenderRequest,
) -> Result<tauri::ipc::Response, String> {
    let payload = on_worker(&handle, move |tx| Job::RenderRaw(req, tx)).await??;
    Ok(tauri::ipc::Response::new(payload))
}

/// Write the raster the worker holds now to `path` as a PNG (issue #29/#72).
///
/// `frame` is the frame index the client believes is on screen — the `frameIndex` of the reply
/// that drew it. When it is given, the export refuses to write a *different* frame: this job runs
/// at the head of the worker queue, so a playback or coalesced-edit render may already have
/// moved the engine past the picture the user is looking at (issue #72). Omit it (the argument is
/// optional, so the existing `invoke('save_rendered_png', { path })` call keeps working) to export
/// whatever is rendered now.
#[tauri::command]
async fn save_rendered_png(
    handle: State<'_, EngineHandle>,
    path: String,
    frame: Option<u64>,
) -> Result<(), String> {
    let tx = handle.sender()?;
    tauri::async_runtime::spawn_blocking(move || {
        let queued: Result<Result<(), String>, String> =
            roundtrip(tx, REPLY_TIMEOUT, move |reply| Job::SavePng {
                path,
                expect_frame: frame,
                reply,
            });
        // Queue/timeout failure → error; otherwise the job's own result (the #72 refusal).
        queued?
    })
    .await
    .map_err(|e| format!("save task failed: {e}"))?
}

/// Open a `.owb` document (project screen, #30) and return its cue list, oscillation
/// summaries and trigger map. The document stays on the render worker.
#[tauri::command]
async fn project_open(handle: State<'_, EngineHandle>, path: String) -> Result<ProjectDoc, String> {
    on_worker(&handle, move |tx| Job::ProjectOpen(path, tx)).await?
}

/// The default untitled document (`project_new`): an empty project (no cues, no
/// oscillations, no file) that SEQ opens on, so the cue field works before any `.owb`
/// exists and SAVE can write the first one.
#[tauri::command]
async fn project_new(handle: State<'_, EngineHandle>) -> Result<ProjectDoc, String> {
    on_worker(&handle, move |tx| Job::ProjectNew(tx)).await?
}

/// Read a graph document back into registry values + its source node
/// (`graph_read_params`): what the Rack needs to adopt the SEQ oscillation selected on
/// the current cue (source text/file, every parameter the graph carries).
#[tauri::command]
async fn graph_read_params(handle: State<'_, EngineHandle>, graph: String) -> Result<RackSeed, String> {
    on_worker(&handle, move |tx| Job::GraphReadParams(graph, tx)).await?
}

/// Patch a bound graph in place with the Rack's state (`graph_patch_params`): the
/// write-back side of `graph_read_params` for the SEQ ↔ Rack binding. The Rack's source,
/// `warp.kind` and every registry value that has a target in the graph are written in
/// place (`owb_project::rack::patch_rack_graph`), so the nodes the Rack does not build
/// (hatch, resample, select, morph …) and their edges survive the round trip. Pure, like
/// `rack_graph`; replies with the patched graph as JSON.
#[tauri::command]
fn graph_patch_params(
    graph: String,
    source: owb_project::rack::RackSource,
    values: std::collections::BTreeMap<String, f64>,
) -> Result<String, String> {
    let mut patched = Graph::from_json(&graph).map_err(|e| format!("Project JSON: {e}"))?;
    owb_project::rack::patch_rack_graph(&mut patched, &source, &values)?;
    patched.to_json().map_err(|e| e.to_string())
}

/// Apply bpm / loop / cue lengths / trigger-map edits, write the `.owb`, and reply with
/// the re-opened document (what the file now holds). An invalid edit never writes.
#[tauri::command]
async fn project_save(
    handle: State<'_, EngineHandle>,
    path: String,
    edits: ProjectEdits,
) -> Result<ProjectDoc, String> {
    on_worker(&handle, move |reply| Job::ProjectSave {
        path,
        edits,
        reply,
    })
    .await?
}

/// Preview-only transport override: the SEQ deck's bpm / loop edits applied to the open
/// document's engine without writing the file (the preview follows the deck before SAVE;
/// `project_save` writes the same values when the user saves).
#[tauri::command]
async fn project_transport(
    handle: State<'_, EngineHandle>,
    bpm: f64,
    looping: bool,
) -> Result<(), String> {
    on_worker(&handle, move |reply| Job::ProjectTransport {
        bpm,
        looping,
        reply,
    })
    .await?
}

/// Render one beat of the open project through the shared CRT composite. Replies with
/// the `render_raw` payload layout: `[u32 LE meta_len][ProjectFrameMeta JSON][RGB8]`,
/// i.e. an `ArrayBuffer` in the webview (octet-stream → `response.arrayBuffer()`).
#[tauri::command]
async fn project_render(
    handle: State<'_, EngineHandle>,
    req: ProjectRenderRequest,
) -> Result<tauri::ipc::Response, String> {
    let payload = on_worker(&handle, move |tx| Job::ProjectRender(req, tx)).await??;
    Ok(tauri::ipc::Response::new(payload))
}

/// Render one cue's deck-rail thumbnail (issue #22): the full single-exposure frame of
/// the cue's first settled beat, equal to `owb project render --out --beat <that beat>`
/// at the same raster, as a base64 PNG. Runs on the render worker (off the UI thread)
/// without disturbing the preview tube or the export slots.
#[tauri::command]
async fn project_thumbnail(
    handle: State<'_, EngineHandle>,
    req: ProjectThumbnailRequest,
) -> Result<ProjectThumbnail, String> {
    on_worker(&handle, move |tx| Job::ProjectThumbnail(req, tx)).await?
}

/// Fire one trigger row against a beat — the backend hook issue #31's MIDI/OSC listener
/// will call (see [`resolve_trigger`]). The GUI's trigger table uses it as a "fire"
/// button, which is also the proof that the map does something before audio exists.
#[tauri::command]
async fn project_trigger(
    handle: State<'_, EngineHandle>,
    beat: f64,
    trigger: Trigger,
) -> Result<TriggerOutcome, String> {
    on_worker(&handle, move |reply| Job::ProjectTrigger {
        beat,
        trigger,
        reply,
    })
    .await?
}

/// Start live playback of `path` (the open `.owb`) through `owb-audio`'s cpal sink,
/// with the internal clock or a MIDI clock, and the OSC session listener when
/// `oscPort` is not 0. Returns the first [`LiveStatus`]; a refusal (bad options, a
/// broken document, a busy OSC port, a dead MIDI port or no audio device) is this
/// call's `Err`, naming the input and — for a device — the dry alternative.
///
/// The run is on its own thread: this waits only for the inputs and the device to
/// open (`LIVE_START_TIMEOUT` at worst), never for playback.
#[tauri::command]
async fn live_start(
    handle: State<'_, LiveHandle>,
    path: String,
    options: LiveOptions,
) -> Result<LiveStatus, String> {
    let handle = handle.inner().clone();
    tauri::async_runtime::spawn_blocking(move || handle.start(path, options))
        .await
        .map_err(|err| format!("live start task failed: {err}"))?
}

/// Stop live playback (joining the transport thread) and return the last snapshot.
#[tauri::command]
async fn live_stop(handle: State<'_, LiveHandle>) -> Result<LiveStatus, String> {
    let handle = handle.inner().clone();
    tauri::async_runtime::spawn_blocking(move || Ok(handle.stop()))
        .await
        .map_err(|err| format!("live stop task failed: {err}"))?
}

/// The live transport's last snapshot — `running`, the playhead (`beat`,
/// `cueIndex`, `cueName`), the session state and the run's counters. The UI polls
/// this and draws the reported beat through `project_render`.
#[tauri::command]
fn live_status(handle: State<'_, LiveHandle>) -> LiveStatus {
    handle.status()
}

/// Arm (`true`) or disarm the jack bay: while armed, `live_fire` lands a trigger row on the
/// running transport's quantise; disarmed, a click does nothing and the status says so.
///
/// The arm is a live-desk safety, not document data: a controller's mapped note/CC still
/// fires its row whether the bay is armed or not — the arm only gates the UI's own button
/// (issue #24's "a live CC binding stays live control").
#[tauri::command]
async fn live_arm(handle: State<'_, LiveHandle>, armed: bool) -> Result<LiveStatus, String> {
    handle.command(LiveCommand::Arm(armed))
}

/// Arm (`true`) or disarm the take recorder. Disarming publishes the take, which `live_take`
/// returns; writing it into the `.owb` is the document's own edit (`project_save` with an
/// `automationSet` op), so a recording never rewrites the show behind the user's back.
#[tauri::command]
async fn live_record(handle: State<'_, LiveHandle>, armed: bool) -> Result<LiveStatus, String> {
    handle.command(LiveCommand::Record(armed))
}

/// Fire trigger row `row` from the jack bay, on the running transport's quantise. A refused
/// row (no such row, or a disarmed bay) is reported in the reply's `lastFire`, not as an
/// error: a live desk must not lose the run over a mis-click.
#[tauri::command]
async fn live_fire(handle: State<'_, LiveHandle>, row: usize) -> Result<LiveStatus, String> {
    handle.command(LiveCommand::Fire(row))
}

/// The last finished take: the recorded control moves (sample-stamped on the 96 kHz show
/// grid), ready to be written into the `.owb` with an `automationSet` edit.
#[tauri::command]
fn live_take(handle: State<'_, LiveHandle>) -> Vec<AutoMove> {
    handle.take()
}

/// The host's MIDI input ports (for the MIDI-clock selector). `Err` when the MIDI
/// subsystem itself is unavailable; an empty `Ok` means "no ports connected".
#[tauri::command]
fn live_ports() -> Result<Vec<String>, String> {
    MidirSource::ports()
}

/// The host's audio output devices (for the device selector; `id` is what
/// `LiveOptions::device` wants). `Err` when the host reports none or cannot list
/// them — dry mode works regardless.
#[tauri::command]
fn live_devices() -> Result<Vec<LiveDevice>, String> {
    output_devices().map(|devices| {
        devices
            .into_iter()
            .map(|device| LiveDevice {
                id: device.id,
                name: device.name,
                is_default: device.is_default,
            })
            .collect()
    })
}

/// One audio input device for the Rack mixer's `STREAM` source (`audio_inputs`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioInput {
    pub id: String,
    pub name: String,
    /// `"input"` (a capture endpoint) or `"loopback"` (a WASAPI / CoreAudio output
    /// endpoint captured in loopback mode).
    pub kind: String,
    /// True for the host's default device of that kind.
    pub is_default: bool,
}

/// The host's audio input devices (`audio_inputs`): the Rack mixer's `STREAM` source is
/// offered when this list is non-empty. `[]` when the host reports none or cannot
/// enumerate — the Rack keeps the `STREAM` row hidden then (issue #11).
#[tauri::command]
fn audio_inputs() -> Vec<AudioInput> {
    owb_audio::capture::input_devices()
        .unwrap_or_default()
        .into_iter()
        .map(|device| AudioInput {
            id: device.id,
            name: device.name,
            kind: device.kind.as_str().to_string(),
            is_default: device.is_default,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// MIDI CC control: MIDI-IN input → lock-free CC tap → document bindings

/// One learn request's outcome (returned once by `midi_learn_status`).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MidiLearnResult {
    pub ok: bool,
    pub cc: Option<u8>,
    pub param_id: Option<String>,
    pub error: Option<String>,
}

/// The MIDI-IN / CC-learn status polled by the Settings sheet and the learn gesture.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MidiLearnStatus {
    /// The registry id a learn is armed for (`None` when not learning).
    pub learning: Option<String>,
    /// A completed learn outcome, returned once.
    pub result: Option<MidiLearnResult>,
    /// The port the MIDI-IN reader thread opened, when one is running.
    pub input_port: Option<String>,
    /// The last error opening or running the MIDI-IN input, when one failed.
    pub input_error: Option<String>,
}

/// Change-detection state behind [`CcRuntime::is_moving`]: the pair is the CC tap's
/// sequence and the live-OSC write counter, so either input marks the stream as moving.
struct CcActivity {
    seq: (u64, u64),
    last_change: Option<Instant>,
}

struct CcLearnSlot {
    target: Option<String>,
    result: Option<MidiLearnResult>,
}

/// A running MIDI-IN reader thread: the port it opened, its stop flag and its handle.
struct CcInputThread {
    port: String,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct CcRuntimeInner {
    tap: CcTap,
    bindings: Mutex<Arc<Vec<CcBinding>>>,
    learn: Mutex<CcLearnSlot>,
    activity: Mutex<CcActivity>,
    /// Last resolved value echoed per overridden id: the frame header only carries ids
    /// whose value changed since the previous echo.
    last_echo: Mutex<BTreeMap<String, f64>>,
    /// Latest live OSC parameter write per registry id (`/owb/param/<group>/<name>`, issue
    /// #33): clamped by the route parser, merged into [`CcRuntime::overrides`] so the Rack
    /// preview, the Rack play thread and the preview header `cc` echo follow it. Live
    /// control only — never stored in the document — and cleared when a live run ends.
    live_params: Mutex<BTreeMap<String, f64>>,
    /// Bumped on every live OSC parameter write/clear so the preview watcher (`cc_watch_loop`)
    /// and [`CcRuntime::is_moving`] notice it while the preview is paused.
    live_seq: AtomicU64,
    /// The current Rack preview snapshot, kept so the CC watcher can ask for one more
    /// frame while the preview is paused.
    preview: Mutex<Option<preview::PreviewRequest>>,
    input: Mutex<Option<CcInputThread>>,
    input_error: Mutex<Option<String>>,
    /// Clock / transport and note/CC messages the reader thread is receiving, handed to
    /// a live transport that follows the same port (so the MIDI device is opened once;
    /// issue #70 — control changes and notes must reach the live session too).
    clock: Mutex<Option<Arc<Mutex<Vec<MidiMsg>>>>>,
}

/// The pump a `clock: "midi"` live run reads when the app's MIDI-IN reader already
/// owns the port: every message a live `Session::on_midi` acts on (clock/transport and
/// note/CC trigger inputs, issue #70) the reader has seen since the run attached.
struct SharedClockPump {
    queue: Arc<Mutex<Vec<MidiMsg>>>,
}

impl MidiPump for SharedClockPump {
    fn drain_messages(&mut self) -> Vec<MidiMsg> {
        let mut queue = match self.queue.lock() {
            Ok(queue) => queue,
            Err(poisoned) => poisoned.into_inner(),
        };
        std::mem::take(&mut *queue)
    }
}

/// The app's one MIDI CC runtime: a lock-free [`CcTap`] fed by the MIDI-IN reader
/// thread, the open document's [`CcBinding`] list, the learn state, the last-echo
/// values and the current preview snapshot. Cloned handles share one runtime.
#[derive(Clone)]
pub struct CcRuntime {
    inner: Arc<CcRuntimeInner>,
}

impl Default for CcRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl CcRuntime {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CcRuntimeInner {
                tap: CcTap::new(),
                bindings: Mutex::new(Arc::new(Vec::new())),
                learn: Mutex::new(CcLearnSlot {
                    target: None,
                    result: None,
                }),
                activity: Mutex::new(CcActivity {
                    seq: (0, 0),
                    last_change: None,
                }),
                last_echo: Mutex::new(BTreeMap::new()),
                live_params: Mutex::new(BTreeMap::new()),
                live_seq: AtomicU64::new(0),
                preview: Mutex::new(None),
                input: Mutex::new(None),
                input_error: Mutex::new(None),
                clock: Mutex::new(None),
            }),
        }
    }

    /// The lock-free latest-CC table (the render/play ticks and the tests read it).
    pub fn tap(&self) -> &CcTap {
        &self.inner.tap
    }

    /// The current document's bindings (a cheap clone of the shared list).
    pub fn bindings(&self) -> Arc<Vec<CcBinding>> {
        match self.inner.bindings.lock() {
            Ok(slot) => Arc::clone(&slot),
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    /// Replace the binding list with a validated one (the open document's list).
    pub fn set_bindings(&self, bindings: Vec<CcBinding>) -> Result<Vec<CcBinding>, String> {
        validate_cc_bindings(bindings.as_slice(), "midi")?;
        match self.inner.bindings.lock() {
            Ok(mut slot) => *slot = Arc::new(bindings.clone()),
            Err(poisoned) => *poisoned.into_inner() = Arc::new(bindings.clone()),
        }
        self.forget_echo();
        Ok(bindings)
    }

    fn forget_echo(&self) {
        if let Ok(mut last) = self.inner.last_echo.lock() {
            last.clear();
        }
    }

    /// Resolved overrides for the ids the controllers hold: `id → value` — the bound CC
    /// ids whose controller has been seen (`owb_project::apply_cc_overrides` over an empty
    /// map — the tap is the only input) plus the latest live OSC parameter writes
    /// (`set_live_param`, issue #33; the OSC write wins on the same id). The caller merges
    /// these onto its own registry values.
    pub fn overrides(&self) -> BTreeMap<String, f64> {
        let bindings = self.bindings();
        let mut values = BTreeMap::new();
        if !bindings.is_empty() {
            apply_cc_overrides(&mut values, bindings.as_slice(), &self.inner.tap);
        }
        // Live OSC writes ride the same override map: the Automation lane is shared by CC
        // and OSC (docs/live-design.md §4), so the Rack preview graph rebuild, the Rack
        // play thread and the preview header echo all see one map.
        for (id, value) in self.live_params() {
            values.insert(id, value);
        }
        values
    }

    /// The live OSC parameter writes (`id → clamped value`), a copy of the latest write
    /// per id.
    pub fn live_params(&self) -> BTreeMap<String, f64> {
        match self.inner.live_params.lock() {
            Ok(live) => live.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Record one live OSC parameter write (`/owb/param/<group>/<name>`, issue #33): the
    /// value the route parser already clamped becomes an override on the same path a CC
    /// binding takes — the Rack preview graph rebuild, the Rack play thread and the preview
    /// header `cc` echo read [`CcRuntime::overrides`]. Live control only: never written to
    /// the document, and cleared when the live run ends ([`CcRuntime::clear_live_params`]).
    pub fn set_live_param(&self, id: &str, value: f64) {
        {
            let mut live = match self.inner.live_params.lock() {
                Ok(live) => live,
                Err(poisoned) => poisoned.into_inner(),
            };
            live.insert(id.to_string(), value);
        }
        self.inner.live_seq.fetch_add(1, Ordering::Relaxed);
        self.note_activity(self.activity_key(), Instant::now());
    }

    /// Drop every live OSC parameter write (a live run stopped or a new one started) and
    /// wake the preview watcher so a paused Rack frame returns to the document values.
    pub fn clear_live_params(&self) {
        let had_any = {
            let mut live = match self.inner.live_params.lock() {
                Ok(live) => live,
                Err(poisoned) => poisoned.into_inner(),
            };
            let had_any = !live.is_empty();
            live.clear();
            had_any
        };
        if had_any {
            self.inner.live_seq.fetch_add(1, Ordering::Relaxed);
            self.note_activity(self.activity_key(), Instant::now());
        }
    }

    /// `true` when any override source is configured — a non-empty CC binding list or a
    /// live OSC write. The cheap gate before the per-frame preview header parse.
    pub fn has_overrides(&self) -> bool {
        if !self.bindings().is_empty() {
            return true;
        }
        match self.inner.live_params.lock() {
            Ok(live) => !live.is_empty(),
            Err(poisoned) => !poisoned.into_inner().is_empty(),
        }
    }

    /// The live-OSC write counter (paired with the CC tap sequence by the preview watcher).
    pub fn live_sequence(&self) -> u64 {
        self.inner.live_seq.load(Ordering::Relaxed)
    }

    /// The activity key: the CC tap's sequence paired with the live-OSC write counter, so
    /// a MIDI CC or an OSC param write both count as controller movement.
    fn activity_key(&self) -> (u64, u64) {
        (
            self.inner.tap.sequence(),
            self.inner.live_seq.load(Ordering::Relaxed),
        )
    }

    fn note_activity(&self, seq: (u64, u64), now: Instant) {
        let mut act = match self.inner.activity.lock() {
            Ok(act) => act,
            Err(poisoned) => poisoned.into_inner(),
        };
        if act.seq != seq {
            act.seq = seq;
            act.last_change = Some(now);
        }
    }

    /// `true` while control changes (a MIDI CC or a live OSC param write) were seen within
    /// `window` — the T8 "moving" state (fast seek while it moves, exact replay once it
    /// stops).
    pub fn is_moving(&self, window: Duration) -> bool {
        let seq = self.activity_key();
        let now = Instant::now();
        self.note_activity(seq, now);
        match self.inner.activity.lock() {
            Ok(act) => act
                .last_change
                .map(|at| now.saturating_duration_since(at) < window)
                .unwrap_or(false),
            Err(poisoned) => {
                let act = poisoned.into_inner();
                act.last_change
                    .map(|at| now.saturating_duration_since(at) < window)
                    .unwrap_or(false)
            }
        }
    }

    /// The echo entries for the next preview frame header: one per overridden id (a
    /// bound CC whose controller moved, or a live OSC param write) whose value changed
    /// since the previous echo. Empty when nothing moved, so the steady-state header stays
    /// the same size; an id that is no longer overridden is dropped from the echo memory.
    pub fn take_echo(&self) -> Vec<preview::CcEcho> {
        let overrides = self.overrides();
        if overrides.is_empty() {
            self.forget_echo();
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut last = match self.inner.last_echo.lock() {
            Ok(last) => last,
            Err(poisoned) => poisoned.into_inner(),
        };
        for (id, value) in &overrides {
            let changed = last.get(id).map(|prev| *prev != *value).unwrap_or(true);
            if changed {
                last.insert(id.clone(), *value);
                out.push(preview::CcEcho {
                    id: id.clone(),
                    value: *value,
                });
            }
        }
        last.retain(|id, _| overrides.contains_key(id));
        out
    }

    /// Arm (`Some(id)`) or cancel (`None`) MIDI learn. The target id is validated with
    /// the document rules; the next control change on the input binds to it.
    pub fn learn(&self, id: Option<String>) -> Result<MidiLearnStatus, String> {
        match id {
            Some(id) => {
                CcBinding::new(0, id.clone()).validate("midi")?;
                let mut slot = match self.inner.learn.lock() {
                    Ok(slot) => slot,
                    Err(poisoned) => poisoned.into_inner(),
                };
                slot.target = Some(id);
                slot.result = None;
            }
            None => {
                let mut slot = match self.inner.learn.lock() {
                    Ok(slot) => slot,
                    Err(poisoned) => poisoned.into_inner(),
                };
                slot.target = None;
                slot.result = None;
            }
        }
        Ok(self.learn_status())
    }

    /// The learn target, a completed outcome (returned once) and the input state.
    pub fn learn_status(&self) -> MidiLearnStatus {
        let (learning, result) = match self.inner.learn.lock() {
            Ok(mut slot) => (slot.target.clone(), slot.result.take()),
            Err(poisoned) => {
                let mut slot = poisoned.into_inner();
                (slot.target.clone(), slot.result.take())
            }
        };
        MidiLearnStatus {
            learning,
            result,
            input_port: self.input_port(),
            input_error: match self.inner.input_error.lock() {
                Ok(err) => err.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            },
        }
    }

    fn input_port(&self) -> Option<String> {
        match self.inner.input.lock() {
            Ok(input) => input.as_ref().map(|thread| thread.port.clone()),
            Err(poisoned) => poisoned
                .into_inner()
                .as_ref()
                .map(|thread| thread.port.clone()),
        }
    }

    /// Process a new control change: refresh the moving timestamp and complete an
    /// armed learn. Called by the MIDI-IN reader thread (and by the tests).
    fn on_cc(&self) {
        let seq = self.inner.tap.sequence();
        self.note_activity(self.activity_key(), Instant::now());
        self.try_complete_learn(seq);
    }

    fn try_complete_learn(&self, seq: u64) {
        let target = match self.inner.learn.lock() {
            Ok(slot) => slot.target.clone(),
            Err(poisoned) => poisoned.into_inner().target.clone(),
        };
        let Some(id) = target else {
            return;
        };
        let Some(cc) = latest_cc_at(&self.inner.tap, seq) else {
            return;
        };
        // Learning a parameter that is already bound re-binds it to the new CC; moving a
        // CC that was bound to another parameter moves it here (one CC drives one id).
        let current = self.bindings();
        let mut next: Vec<CcBinding> = current
            .iter()
            .filter(|binding| binding.param_id != id && binding.cc != cc)
            .cloned()
            .collect();
        next.push(CcBinding::new(cc, id.clone()));
        let outcome = match validate_cc_bindings(&next, "midi") {
            Ok(()) => {
                match self.inner.bindings.lock() {
                    Ok(mut slot) => *slot = Arc::new(next),
                    Err(poisoned) => *poisoned.into_inner() = Arc::new(next),
                }
                self.forget_echo();
                MidiLearnResult {
                    ok: true,
                    cc: Some(cc),
                    param_id: Some(id),
                    error: None,
                }
            }
            Err(err) => MidiLearnResult {
                ok: false,
                cc: Some(cc),
                param_id: Some(id),
                error: Some(err),
            },
        };
        let mut slot = match self.inner.learn.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        slot.target = None;
        slot.result = Some(outcome);
    }

    /// Open (or close) the MIDI-IN reader thread from the persisted settings. A port
    /// that cannot be opened is kept in `input_error`, never a panic or a failed save.
    pub fn apply_midi_settings(&self, enabled: bool, port: Option<&str>) {
        let want = if enabled {
            port.map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        } else {
            None
        };
        let mut slot = match self.inner.input.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !enabled {
            stop_cc_input(&self.inner, &mut slot);
            return;
        }
        let keep = match slot.as_ref() {
            Some(running) => match &want {
                Some(name) => running.port == *name,
                None => true,
            },
            None => false,
        };
        if keep {
            return;
        }
        stop_cc_input(&self.inner, &mut slot);
        match spawn_cc_reader(Arc::clone(&self.inner), want) {
            Ok(input) => {
                if let Ok(mut err) = self.inner.input_error.lock() {
                    *err = None;
                }
                *slot = Some(input);
            }
            Err(err) => {
                let mut slot_err = match self.inner.input_error.lock() {
                    Ok(slot_err) => slot_err,
                    Err(poisoned) => poisoned.into_inner(),
                };
                *slot_err = Some(err);
            }
        }
    }

    fn remember_preview(&self, req: &preview::PreviewRequest) {
        let mut slot = match self.inner.preview.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        *slot = if req.surface == preview::PreviewSurface::Rack {
            Some(req.clone())
        } else {
            None
        };
    }

    fn preview_snapshot(&self) -> Option<preview::PreviewRequest> {
        match self.inner.preview.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// The pump a `clock: "midi"` live run can follow on the port the MIDI-IN reader
    /// already owns (`want`: the run's `midi_port`; `None` = the first input port).
    /// `None` when no input is open or it is a different port — the run opens its own.
    fn shared_clock_pump(&self, want: Option<&str>) -> Option<SharedClockPump> {
        let port = self.input_port()?;
        let same_port = match want {
            Some(name) => name == port.as_str(),
            None => MidirSource::ports()
                .map(|ports| ports.first().map(String::as_str) == Some(port.as_str()))
                .unwrap_or(false),
        };
        if !same_port {
            return None;
        }
        let slot = match self.inner.clock.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        let queue = slot.as_ref()?;
        // A run starts clean: messages the reader saw before GO LIVE (a stale note,
        // a held CC, idle clock ticks) are not this run's input.
        if let Ok(mut queued) = queue.lock() {
            queued.clear();
        }
        Some(SharedClockPump {
            queue: Arc::clone(queue),
        })
    }
}

/// Stop and join a MIDI-IN reader thread (the loop sleeps 2 ms, so the join is quick).
fn stop_cc_input(inner: &CcRuntimeInner, slot: &mut Option<CcInputThread>) {
    if let Some(mut input) = slot.take() {
        input.stop.store(true, Ordering::Release);
        if let Some(thread) = input.thread.take() {
            let _ = thread.join();
        }
    }
    let mut clock = match inner.clock.lock() {
        Ok(clock) => clock,
        Err(poisoned) => poisoned.into_inner(),
    };
    *clock = None;
}

/// True for the MIDI messages a live `Session::on_midi` acts on: clock/transport and
/// the note/CC trigger inputs. The MIDI-IN reader forwards these to a `clock: "midi"`
/// live run sharing the port (issue #70); well-formed messages the session ignores
/// (aftertouch, program change, …) are not queued.
fn live_input_message(msg: &MidiMsg) -> bool {
    matches!(
        msg,
        MidiMsg::Clock
            | MidiMsg::Start
            | MidiMsg::Continue
            | MidiMsg::Stop
            | MidiMsg::NoteOn { .. }
            | MidiMsg::NoteOff { .. }
            | MidiMsg::ControlChange { .. }
    )
}

/// Append one drained MIDI batch's live-session messages to the shared queue (bounded
/// at 512, oldest dropped). The reader thread calls this for every batch, so a
/// `clock: "midi"` live run on the same port gets clock, transport, note and CC events
/// (issue #70).
fn forward_live_input(queue: &Mutex<Vec<MidiMsg>>, msgs: &[MidiMsg]) {
    if !msgs.iter().any(live_input_message) {
        return;
    }
    let mut queue = match queue.lock() {
        Ok(queue) => queue,
        Err(poisoned) => poisoned.into_inner(),
    };
    queue.extend(msgs.iter().copied().filter(live_input_message));
    // A live run that stops draining must not grow the queue forever.
    let excess = queue.len().saturating_sub(512);
    if excess > 0 {
        queue.drain(0..excess);
    }
}

/// Spawn the MIDI-IN reader: open the port (or the first available), then drain it
/// into the shared tap every 2 ms. The messages a live session acts on (clock,
/// transport, notes and CCs) are forwarded to the queue a `clock: "midi"` live run
/// follows on the same port. Opening happens on the caller's thread so a dead port or
/// a missing MIDI subsystem is the caller's `Err`.
fn spawn_cc_reader(
    inner: Arc<CcRuntimeInner>,
    port: Option<String>,
) -> Result<CcInputThread, String> {
    let (mut source, name) = MidirSource::open(port.as_deref())?;
    let clock_queue: Arc<Mutex<Vec<MidiMsg>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let mut slot = match inner.clock.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        *slot = Some(Arc::clone(&clock_queue));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread_inner = Arc::clone(&inner);
    let thread = std::thread::Builder::new()
        .name("owb-midi-cc".into())
        .spawn(move || {
            let runtime = CcRuntime {
                inner: Arc::clone(&thread_inner),
            };
            while !thread_stop.load(Ordering::Acquire) {
                let msgs = source.drain_messages();
                let busy = !msgs.is_empty();
                if busy {
                    let before = thread_inner.tap.sequence();
                    thread_inner.tap.absorb_messages(&msgs);
                    // Issue #70: forward clock/transport AND note/CC to a shared-port
                    // live run, not only the clock the runner needs to follow the beat.
                    forward_live_input(&clock_queue, &msgs);
                    if thread_inner.tap.sequence() != before {
                        runtime.on_cc();
                    }
                }
                // Idle backoff: 2 ms while messages are arriving (twitchy CC streams),
                // 10 ms once the port is quiet — the thread no longer wakes 500×/s
                // forever on a laptop.
                std::thread::sleep(Duration::from_millis(if busy { 2 } else { 10 }));
            }
        })
        .map_err(|err| format!("cannot spawn the MIDI reader thread: {err}"))?;
    Ok(CcInputThread {
        port: name,
        stop,
        thread: Some(thread),
    })
}

/// The controller number whose write produced sequence `seq` (the newest CC in the
/// tap), or `None` when the sequence did not come from a control change.
fn latest_cc_at(tap: &CcTap, seq: u64) -> Option<u8> {
    if seq == 0 {
        return None;
    }
    for cc in 0..128u8 {
        for channel in 0..16u8 {
            if tap.last_sequence(channel, cc) == seq {
                return Some(cc);
            }
        }
    }
    None
}

/// Rewrite one raw preview payload's header: the `cc` echo entries for changed
/// overridden ids (a bound CC or a live OSC param write, issue #33) and — while an
/// override drives a mixer id — the `gains` echo of the overridden values. Non-Rack
/// frames and payloads with nothing to add are returned untouched.
fn patch_preview_header(bytes: Vec<u8>, cc: &CcRuntime) -> Vec<u8> {
    if bytes.len() < 4 || !cc.has_overrides() {
        return bytes;
    }
    let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let Some(end) = 4usize.checked_add(len) else {
        return bytes;
    };
    if bytes.len() < end {
        return bytes;
    }
    // Cheap surface gate before the JSON parse: `encode_frame` writes the header with
    // serde_json (compact, `"surface":"rack"`), so a project frame is skipped without
    // deserialising its header on every tick.
    if !bytes[4..end]
        .windows(b"\"surface\":\"rack\"".len())
        .any(|w| w == b"\"surface\":\"rack\"")
    {
        return bytes;
    }
    let mut header: serde_json::Value = match serde_json::from_slice(&bytes[4..end]) {
        Ok(header) => header,
        Err(_) => return bytes,
    };
    if header.get("surface").and_then(|s| s.as_str()) != Some("rack") {
        return bytes;
    }
    let echo = cc.take_echo();
    let overrides = cc.overrides();
    if echo.is_empty() && overrides.is_empty() {
        return bytes;
    }
    let mut changed = false;
    if !echo.is_empty() {
        if let Ok(value) = serde_json::to_value(&echo) {
            header["cc"] = value;
            changed = true;
        }
    }
    if !overrides.is_empty() {
        if let Some(snap) = cc.preview_snapshot() {
            let mut values = snap.values.clone();
            for (id, value) in &overrides {
                values.insert(id.clone(), *value);
            }
            let gains = preview::mix_echo(&values, snap.has_b, snap.mute);
            let same = header
                .get("gains")
                .and_then(|g| g.as_array())
                .is_some_and(|arr| {
                    arr.len() == 4
                        && arr
                            .iter()
                            .zip(gains.iter())
                            .all(|(have, want)| have.as_f64().is_some_and(|v| v == *want))
                });
            if !same {
                if let Ok(value) = serde_json::to_value(gains) {
                    header["gains"] = value;
                    changed = true;
                }
            }
        }
    }
    if !changed {
        return bytes;
    }
    let json = match serde_json::to_vec(&header) {
        Ok(json) => json,
        Err(_) => return bytes,
    };
    let Ok(json_len) = u32::try_from(json.len()) else {
        return bytes;
    };
    let mut out = Vec::with_capacity(4 + json.len() + (bytes.len() - end));
    out.extend_from_slice(&json_len.to_le_bytes());
    out.extend_from_slice(&json);
    out.extend_from_slice(&bytes[end..]);
    out
}

/// Wrap the preview channel so every Rack frame header carries the CC echo and the
/// CC overridden mixer gains; everything else forwards unchanged.
fn preview_channel_with_cc(
    channel: Channel<InvokeResponseBody>,
    cc: CcRuntime,
) -> Channel<InvokeResponseBody> {
    Channel::new(move |body| match body {
        InvokeResponseBody::Raw(bytes) => {
            let patched = patch_preview_header(bytes, &cc);
            channel.send(InvokeResponseBody::Raw(patched))
        }
        other => channel.send(other),
    })
}

/// Keep a paused preview following the controller stream: when a control change or a
/// live OSC param write moved (or 300 ms after the stream stopped, for the exact replay)
/// ask the preview thread for one more frame of the current Rack snapshot. Playing
/// previews tick on their own.
fn cc_watch_loop(cc: CcRuntime, preview: preview::PreviewHandle) {
    let mut last_key = (0u64, 0u64);
    let mut was_moving = false;
    loop {
        std::thread::sleep(Duration::from_millis(16));
        let key = (cc.tap().sequence(), cc.live_sequence());
        let moving = cc.is_moving(Duration::from_millis(300));
        let fire = key != last_key || (was_moving && !moving);
        last_key = key;
        was_moving = moving;
        if !fire || !cc.has_overrides() {
            continue;
        }
        let Some(snap) = cc.preview_snapshot() else {
            continue;
        };
        if snap.playing {
            continue;
        }
        preview.update(snap);
    }
}

/// Start the preview thread (same wire contract as `preview::preview_start`): the
/// channel is wrapped so Rack frame headers carry the CC echo, and the snapshot is
/// kept for the CC watcher while the preview is paused. Registered under the wire name
/// `preview_start` (`rename`) so the contract with the front end is unchanged while
/// the Rust name cannot collide with `preview::preview_start`'s command macro.
#[tauri::command(rename = "preview_start")]
async fn cc_preview_start(
    handle: State<'_, preview::PreviewHandle>,
    cc: State<'_, CcRuntime>,
    channel: Channel<InvokeResponseBody>,
    req: preview::PreviewRequest,
) -> Result<(), String> {
    let handle = handle.inner().clone();
    let runtime = cc.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        runtime.remember_preview(&req);
        let wrapped = preview_channel_with_cc(channel, runtime.clone());
        handle.start(wrapped, req)
    })
    .await
    .map_err(|err| format!("preview start task failed: {err}"))?
}

/// Replace the preview snapshot (keeps the Rack snapshot for the CC watcher); wire
/// name `preview_update`.
#[tauri::command(rename = "preview_update")]
fn cc_preview_update(
    handle: State<'_, preview::PreviewHandle>,
    cc: State<'_, CcRuntime>,
    req: preview::PreviewRequest,
) {
    cc.remember_preview(&req);
    handle.update(req);
}

/// The host's MIDI input ports for the Settings MIDI-IN picker (`[]` when none).
#[tauri::command]
fn midi_ports() -> Result<Vec<String>, String> {
    MidirSource::ports()
}

/// Arm (`id: Some`) or cancel (`id: None`) MIDI learn; the next control change on the
/// MIDI-IN input binds to `id` (validated with the document rules).
#[tauri::command]
fn midi_learn(cc: State<'_, CcRuntime>, id: Option<String>) -> Result<MidiLearnStatus, String> {
    cc.learn(id)
}

/// Poll the MIDI-IN / learn state; a completed learn outcome is returned once.
#[tauri::command]
fn midi_learn_status(cc: State<'_, CcRuntime>) -> MidiLearnStatus {
    cc.learn_status()
}

/// Read (`bindings: null`) or replace the runtime's CC bindings (the open document's
/// list — `osc_open`, `osc_save`, learn and unbind all share it).
#[tauri::command]
fn midi_bindings(
    cc: State<'_, CcRuntime>,
    bindings: Option<Vec<CcBinding>>,
) -> Result<Vec<CcBinding>, String> {
    match bindings {
        Some(list) => cc.set_bindings(list),
        None => Ok(cc.bindings().as_ref().clone()),
    }
}

#[tauri::command]
fn profile_note(line: String) {
    if let Ok(path) = std::env::var("OWB_GUI_PROFILE_LOG") {
        if !path.is_empty() {
            use std::io::Write;
            if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{line}");
            }
        }
    }
}

#[tauri::command]
fn load_project(path: String) -> Result<String, String> {
    fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))
}

/// `osc_open` reply: the parsed oscillation plus the two pieces the Rack applies —
/// its `mix` block (absent = off) and its graph.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OscOpen {
    pub oscillation: owb_project::osc::Oscillation,
    pub mix: Option<owb_project::osc::OscMix>,
    pub graph: Graph,
}

/// Open a `.osc` oscillation document: parse (format tag + field validation) and
/// return the oscillation, its mixer block and its graph for the Rack.
#[tauri::command]
fn osc_open(path: String) -> Result<OscOpen, String> {
    let src = fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))?;
    let oscillation = owb_project::osc::parse_osc(&src)?;
    Ok(OscOpen {
        mix: oscillation.mix.clone(),
        graph: oscillation.graph.clone(),
        oscillation,
    })
}

/// Write an oscillation to `path` as a `.osc` document (`to_osc_json`, validated first)
/// through the same atomic write the graph and project writers use.
#[tauri::command]
fn osc_save(path: String, oscillation: owb_project::osc::Oscillation) -> Result<(), String> {
    let json = owb_project::osc::to_osc_json(&oscillation)?;
    write_atomic(&path, format!("{json}\n").as_bytes())
}

#[tauri::command]
fn save_project(path: String, graph: String) -> Result<(), String> {
    // Validate before writing: a project that can't compile — or whose import nodes
    // cannot read their files — must not overwrite a good file.
    let parsed = Graph::from_json(&graph).map_err(|e| format!("Project JSON: {e}"))?;
    let registry = catalog_registry();
    let _ = parsed
        .compile(&registry)
        .map_err(|e| format!("Graph compile: {e}"))?;
    check_graph_imports(&parsed)?;
    let pretty = parsed
        .to_json_pretty()
        .map_err(|e| format!("serialize project: {e}"))?;
    write_atomic(&path, format!("{pretty}\n").as_bytes())
}

/// The dialog filter for a `pick_file` kind — `(label, extensions)` in filter order.
///
/// Split by what the caller can read: `graph` is the Rack's Open (oscillation `.osc`
/// documents and bare graph JSON — a `.owb` project document is not a graph and belongs
/// to the Show), `project` is the Show's open (`.owb` first), `source` is the import
/// source picker, `music` is the mixer's channel-B WAV bed. An unknown kind opens an
/// unfiltered dialog.
fn pick_file_filter(kind: &str) -> Option<(&'static str, &'static [&'static str])> {
    match kind {
        "graph" => Some(("Graph or oscillation", &["osc", "json", "owbproj"])),
        "osc" => Some(("Oscillation", &["osc"])),
        "project" => Some(("OWB project", &["owb", "owbproj"])),
        "source" => Some((
            "Scope source",
            &[
                "svg", "dxf", "gcode", "nc", "stl", "obj", "glb", "png", "jpg", "jpeg", "csv",
            ],
        )),
        "music" => Some(("Audio bed", &["wav"])),
        _ => None,
    }
}

#[tauri::command]
async fn pick_file(app: tauri::AppHandle, kind: String) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let mut dialog = app.dialog().file();
    if let Some((label, extensions)) = pick_file_filter(&kind) {
        dialog = dialog.add_filter(label, extensions);
    }
    let picked = tauri::async_runtime::spawn_blocking(move || dialog.blocking_pick_file())
        .await
        .map_err(|e| format!("dialog failed: {e}"))?;
    Ok(picked
        .and_then(|p| p.into_path().ok())
        .map(|p| p.display().to_string()))
}

/// Append `.{extension}` to a save path whose file name carries no extension: GTK's save
/// chooser returns the name as typed (`frame`), while the dialog only *suggests* the
/// filter's suffix, so the file would be written with no extension. A path that already
/// names an extension (Windows' common dialog appends it, or the user typed one) is
/// left alone, and an empty `extension` changes nothing.
fn ensure_extension(path: &str, extension: &str) -> String {
    let ext = extension.trim_start_matches('.');
    if path.is_empty() || ext.is_empty() {
        return path.to_string();
    }
    match Path::new(path).extension() {
        Some(found) if !found.is_empty() => path.to_string(),
        _ => format!("{path}.{ext}"),
    }
}

#[tauri::command]
async fn pick_save_path(
    app: tauri::AppHandle,
    default_name: String,
    extension: String,
) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let mut dialog = app.dialog().file();
    dialog = dialog.set_file_name(default_name);
    if !extension.is_empty() {
        dialog = dialog.add_filter(format!("{extension} file"), &[extension.as_str()]);
    }
    let picked = tauri::async_runtime::spawn_blocking(move || dialog.blocking_save_file())
        .await
        .map_err(|e| format!("dialog failed: {e}"))?;
    Ok(picked
        .and_then(|p| p.into_path().ok())
        .map(|p| ensure_extension(&p.display().to_string(), &extension)))
}

/// Toggle the main window's fullscreen state (Stage surface, `F`).
#[tauri::command]
fn set_fullscreen(app: tauri::AppHandle, fullscreen: bool) -> Result<bool, String> {
    use tauri::Manager;
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "main window not found".to_string())?;
    window
        .set_fullscreen(fullscreen)
        .map_err(|e| format!("fullscreen: {e}"))?;
    Ok(fullscreen)
}

/// Small helper so the UI can flag unused-looking modules? Kept for tests.
#[allow(dead_code)]
fn module_map() -> HashMap<String, ModuleInfo> {
    boot_info()
        .modules
        .into_iter()
        .map(|m| (m.kind.clone(), m))
        .collect()
}

pub fn run() {
    let cc = CcRuntime::new();
    let engine = EngineHandle::start_with_cc(Some(cc.clone()));
    let boot_tx = engine.sender().ok();
    let rack_play = rack_play::RackPlayHandle::with_cc(Some(cc.clone()));
    let live_frames = rack_play.live_frames();
    let live_handle = LiveHandle::with_cc(Some(cc.clone()));
    let show_frames = live_handle.frame_bus();
    let video_out = video_out::VideoOutHandle::new(false, owb_video_out::DEFAULT_NAME);
    let preview = preview::PreviewHandle::new(
        engine.sender().ok(),
        Some(live_frames),
        Some(show_frames),
        std::sync::Arc::new(video_out.clone()),
    );
    let boot_video_out = video_out.clone();
    let watch_preview = preview.clone();
    let watch_cc = cc.clone();
    let boot_cc = cc.clone();
    let _ = std::thread::Builder::new()
        .name("owb-cc-tick".into())
        .spawn(move || cc_watch_loop(watch_cc, watch_preview));
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(engine)
        .manage(preview)
        .manage(video_out)
        .manage(cc)
        .manage(rack_play)
        .manage(live_handle)
        .manage(render::RenderHandle::default())
        .setup(move |app| {
            // Open the MIDI-IN input when the saved settings ask for it, and carry the
            // saved fast-seek replay cap onto the render worker (issue #22).
            if let Ok(dir) = app.path().app_config_dir() {
                let saved = settings::load(&dir);
                boot_cc.apply_midi_settings(saved.midi_in_enabled, saved.midi_in_port.as_deref());
                boot_video_out.configure(saved.video_out, &saved.video_out_name);
                if let Some(tx) = boot_tx {
                    let (reply, _ignored) = mpsc::channel();
                    let _ = tx.send(Job::ReplayPolicy {
                        tail_frames: saved.replay_tail_frames,
                        reply,
                    });
                }
            }
            Ok::<(), Box<dyn std::error::Error>>(())
        })
        .invoke_handler(tauri::generate_handler![
            boot,
            render,
            render_raw,
            cc_preview_start,
            cc_preview_update,
            preview::preview_stop,
            preview::preview_ack,
            midi_ports,
            midi_learn,
            midi_learn_status,
            midi_bindings,
            rack_play::rack_play_start,
            rack_play::rack_play_update,
            rack_play::rack_play_mute,
            rack_play::rack_play_stop,
            rack_play::rack_play_status,
            save_rendered_png,
            load_project,
            save_project,
            osc_open,
            osc_save,
            project_open,
            project_new,
            graph_read_params,
            graph_patch_params,
            motion_preset_tracks,
            project_save,
            project_transport,
            project_render,
            project_thumbnail,
            project_trigger,
            live_start,
            live_stop,
            live_status,
            live_arm,
            live_record,
            live_fire,
            live_take,
            live_ports,
            live_devices,
            audio_inputs,
            pick_file,
            pick_save_path,
            set_fullscreen,
            profile_note,
            param_registry,
            get_params,
            set_param,
            reset_params,
            rack_graph,
            get_settings,
            save_settings,
            video_out::video_out_status,
            render::render_capabilities,
            render::render_start,
            render::render_status,
            render::render_cancel
        ])
        .run(tauri::generate_context!())
        .expect("error while running Oscilloscope Workbench");
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_graph::Node;
    use owb_project::{CueRef, ParamAction, TriggerOn};

    fn test_graph(source_kind: &str, source_text: &str) -> String {
        test_graph_n(source_kind, source_text, 400.0)
    }

    /// [`test_graph`] with an explicit scanner sample count (the GUI runs 1600 samples per
    /// frame, i.e. 60 fps at 96 kHz).
    fn test_graph_n(source_kind: &str, source_text: &str, samples: f64) -> String {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("source", source_kind).with_text(source_text));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let xf =
            g.add_node(Node::new("xform", "transform").with_params(vec![0.0, 0.0, 0.0, 1.0, 1.0]));
        let scan =
            g.add_node(Node::new("scan", "scan").with_params(vec![samples, 0.0, 0.0, 0.0, 2.0]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (xf, 0));
        g.connect((xf, 0), (scan, 0));
        g.to_json().unwrap()
    }

    fn req(graph: String) -> RenderRequest {
        RenderRequest {
            graph,
            frame: 0,
            profile: "ideal-dc".into(),
            resolution: 128,
            look: "scope".into(),
            stream_fs: 96_000.0,
            samples: 400,
            exposure: None,
            bloom: None,
            halo: None,
            persistence: None,
            music: None,
            mix_shape: None,
            mix_music: None,
            mix_frame: None,
            animate: "off".into(),
            loop_frames: 120,
            motion_preset: None,
            motion_amp: None,
            motion_period_beats: None,
            motion_phase: None,
            motion_tracks: None,
            bpm: None,
            reset: false,
            debug: true,
            preview: false,
            preview_resolution: None,
            fast_seek: false,
            seed_params: true,
            cc_apply: false,
            cc_values: None,
            cc_source: None,
            cc_mix: None,
        }
    }

    /// Edit policy: the built request carries `fast_seek` only for a moving signal-class edit;
    /// every look/tube edit and every idle/stop/export replay stays exact.
    #[test]
    fn edit_policy_sets_fast_seek_only_for_moving_signal_edits() {
        let base = req(test_graph("text", "HI"));
        let drag = base.clone().with_edit_policy("fit.margin", params::EditInteraction::Dragging);
        assert!(drag.fast_seek, "signal drag must use fast seek");
        let cc = base.clone().with_edit_policy("scan.samples", params::EditInteraction::Cc);
        assert!(cc.fast_seek, "signal CC edit must use fast seek");
        for (label, interaction) in [
            ("idle", params::EditInteraction::Idle),
            ("stop", params::EditInteraction::Stop),
            ("export", params::EditInteraction::Export),
        ] {
            let exact = base.clone().with_edit_policy("fit.margin", interaction);
            assert!(!exact.fast_seek, "signal {label} replay must be exact");
        }
        for id in ["look.exposure", "look.halo", "render.preview_fps", "profile.kind", "scan.blanking"] {
            for interaction in [
                params::EditInteraction::Dragging,
                params::EditInteraction::Cc,
                params::EditInteraction::Idle,
                params::EditInteraction::Stop,
                params::EditInteraction::Export,
            ] {
                let look = base.clone().with_edit_policy(id, interaction);
                assert!(!look.fast_seek, "look-class {id} {interaction:?} must be exact");
            }
        }
        for interaction in [
            params::EditInteraction::Dragging,
            params::EditInteraction::Cc,
            params::EditInteraction::Idle,
            params::EditInteraction::Stop,
            params::EditInteraction::Export,
        ] {
            let tube = base.clone().with_edit_policy("render.raster", interaction);
            assert!(!tube.fast_seek, "tube/raster edit must be exact");
        }
        let unknown = base.with_edit_policy("no.such_id", params::EditInteraction::Dragging);
        assert!(!unknown.fast_seek, "unclassified id must stay exact");
    }

    #[test]
    fn renders_scope_png_and_debug_trace() {
        let mut e = Engine::new();
        let r = e.render(&req(test_graph("text", "HI"))).unwrap();
        assert_eq!(r.width, 128);
        assert_eq!(r.height, 128);
        assert!(r.rgb);
        assert_eq!(r.frame_n, 400);
        assert_eq!(r.order[0], "source");
        assert_eq!(r.sink, "scan");
        assert!(r.debug.is_some());
        let dbg = r.debug.as_ref().unwrap();
        assert_eq!(dbg.xy.len(), 800);
        assert!(dbg.seam_jump.is_finite());
        let png = base64::engine::general_purpose::STANDARD
            .decode(&r.png_base64)
            .unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert!(r.energy_sum > 0.0);
        assert_eq!(r.scope_fps, 240.0);
    }

    #[test]
    fn oracle_look_is_gray_and_same_geometry() {
        let mut e = Engine::new();
        let mut q = req(test_graph("text", "HI"));
        q.look = "oracle".into();
        let r = e.render(&q).unwrap();
        assert!(!r.rgb);
        assert_eq!(r.look, "oracle");
        assert_eq!(r.frame_n, 400);
    }

    #[test]
    fn missing_import_surfaces_error() {
        let mut e = Engine::new();
        let graph = test_graph("import-svg", "/nonexistent/nope.svg");
        let err = e.render(&req(graph)).unwrap_err();
        assert!(err.contains("Import node"), "unexpected error: {err}");
        assert!(err.contains("nope.svg"), "unexpected error: {err}");
    }

    #[test]
    fn sway_animation_moves_transform_and_off_restores_it() {
        let mut e = Engine::new();
        let graph = test_graph("text", "HI");
        e.ensure_plan(&graph, true).unwrap();
        let mut q = req(graph.clone());
        q.animate = "sway".into();
        q.frame = 30; // quarter of a 120-frame loop -> sin(pi/2) = 1
        let r1 = e.render(&q).unwrap();
        assert!((r1.xform_params[2] - 9.0).abs() < 1e-6);
        q.frame = 0;
        q.animate = "off".into();
        let r0 = e.render(&q).unwrap();
        assert_eq!(
            r0.xform_params,
            vec![0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]
        );
    }

    #[test]
    fn skipped_frames_match_sequential_render() {
        let graph = test_graph("text", "HI");
        let mut seq = Engine::new();
        let mut last = None;
        for k in 0..4u64 {
            let mut q = req(graph.clone());
            q.frame = k;
            last = Some(seq.render(&q).unwrap());
        }
        let sequential = last.unwrap();

        let mut seek = Engine::new();
        let mut q = req(graph);
        q.frame = 3;
        let direct = seek.render(&q).unwrap();
        assert_eq!(direct.png_base64, sequential.png_base64);
        assert_eq!(direct.debug.unwrap().xy, sequential.debug.unwrap().xy);
    }

    #[test]
    fn reflect_module_flips_y_only() {
        let mut b = owb_core::geo::GeoBuilder::new();
        b.stroke(vec![[0.25, 0.5, 0.75]], 1.0, 3);
        let geo = b.build();
        let mut m = ReflectModule;
        let out = m.eval(&FrameCtx::new(0, 16, 96000.0), &[Value::Geo(geo)], &[]);
        let got = out[0].as_geo().unwrap();
        assert_eq!(got.strokes[0].pts, vec![[0.25, -0.5, 0.75]]);
        assert_eq!(got.strokes[0].group, 3);
    }

    #[test]
    fn preview_then_paused_matches_direct_full_render() {
        let graph = test_graph("text", "HI");
        let mut preview = Engine::new();
        let mut q = req(graph.clone());
        q.resolution = 192;
        q.preview = true;
        q.preview_resolution = Some(96);
        q.frame = 0;
        let _ = preview.render(&q).unwrap();
        q.frame = 1;
        let _ = preview.render(&q).unwrap();
        // pause on frame 1 at full raster; must not need re-advancing
        q.preview = false;
        q.preview_resolution = None;
        let paused = preview.render(&q).unwrap();
        assert_eq!(paused.width, 192);
        assert_eq!(paused.mime, "image/png");
        assert!(
            paused.advance_ms < 1.0,
            "pause replayed frames: {} ms",
            paused.advance_ms
        );
        let mut direct = Engine::new();
        for k in 0..=1u64 {
            q.frame = k;
            q.preview = k == 0;
            q.preview_resolution = if k == 0 { Some(96) } else { None };
            let _ = direct.render(&q).unwrap();
        }
        let fresh = direct.render(&q).unwrap();
        assert_eq!(fresh.png_base64, paused.png_base64);
    }

    /// #28: a steady look/raster builds the preview tables once, not once per frame.
    #[test]
    fn issue_28_preview_tables_built_once() {
        let mut e = Engine::new();
        let mut q = req(test_graph("text", "HI"));
        q.resolution = 256;
        q.preview = true;
        q.preview_resolution = Some(128);
        for k in 0..6u64 {
            q.frame = k;
            let r = e.render(&q).unwrap();
            assert_eq!(r.width, 128);
            assert_eq!(
                e.tables_builds(),
                1,
                "preview frame {k} rebuilt the tables (first frame builds them once)"
            );
        }
        assert_eq!(e.tables_builds(), 1);
    }

    /// #28: pausing after preview frames builds the full-raster tables once (the
    /// 128² preview tables cannot serve a 512² pause) and the pause re-render reuses
    /// them.
    #[test]
    fn issue_28_pause_after_preview_builds_once() {
        let mut e = Engine::new();
        let mut q = req(test_graph("text", "HI"));
        q.resolution = 512;
        q.preview = true;
        q.preview_resolution = Some(128);
        for k in 0..3u64 {
            q.frame = k;
            let _ = e.render(&q).unwrap();
        }
        assert_eq!(
            e.tables_builds(),
            1,
            "preview frames share one preview build"
        );
        // Pause on the last previewed frame: one full-res composite, one new build.
        q.preview = false;
        q.preview_resolution = None;
        let paused = e.render(&q).unwrap();
        assert_eq!(paused.width, 512);
        assert_eq!(paused.mime, "image/png");
        assert!(
            paused.advance_ms < 1.0,
            "pause replayed frames: {} ms",
            paused.advance_ms
        );
        assert_eq!(e.tables_builds(), 2, "the 512² pause needs its own tables");
        // A second pause render of the same frame (UI tweak) reuses them.
        let again = e.render(&q).unwrap();
        assert_eq!(again.png_base64, paused.png_base64);
        assert_eq!(
            e.tables_builds(),
            2,
            "the pause re-render rebuilt the tables"
        );
    }

    /// #28: tables are keyed on the look geometry. A key `CrtTables::matches`
    /// rejects — curvature here, the preview raster through the request — rebuilds
    /// once, and the next frame at the same key reuses that build.
    #[test]
    fn issue_28_look_change_rebuilds_tables() {
        let mut e = Engine::new();
        let flat = CrtLook {
            res: 64,
            ..CrtLook::default()
        };
        let a = e.tables_for(&flat, 64);
        let b = e.tables_for(&flat, 64);
        assert_eq!(e.tables_builds(), 1, "the same look must reuse the slot");
        assert!(Arc::ptr_eq(&a, &b), "the second request must reuse the Arc");
        // Curvature drives the barrel-warp gather: new geometry, new tables.
        let bulged = CrtLook {
            curvature: 0.15,
            ..flat.clone()
        };
        let c = e.tables_for(&bulged, 64);
        assert_eq!(e.tables_builds(), 2, "curvature change must rebuild");
        assert!(!Arc::ptr_eq(&b, &c));

        // …and through the request path: the preview raster is part of the key.
        let mut q = req(test_graph("text", "HI"));
        q.resolution = 256;
        q.preview = true;
        q.preview_resolution = Some(128);
        let _ = e.render(&q).unwrap();
        assert_eq!(e.tables_builds(), 3, "128² preview raster builds once");
        let _ = e.render(&q).unwrap();
        assert_eq!(e.tables_builds(), 3, "same preview raster must reuse");
        q.preview_resolution = Some(192);
        let _ = e.render(&q).unwrap();
        assert_eq!(e.tables_builds(), 4, "preview raster change must rebuild");
        let _ = e.render(&q).unwrap();
        assert_eq!(e.tables_builds(), 4, "the new 192² tables are reused");
    }

    /// #45: `exposure`/`bloom`/`halo` are CRT composite parameters, not simulator state.
    /// Dragging them on a paused frame must not rewind or replay (the Windows baseline spent
    /// 72.7 ms in `advance` on the exposure step), yet the new values must reach the
    /// composite; the same values must reproduce the same bytes, and the beam history must
    /// survive a look round-trip untouched.
    #[test]
    fn issue_45_look_only_change_does_not_advance() {
        let mut e = Engine::new();
        let mut q = req(test_graph("text", "HI"));
        for k in 0..4u64 {
            q.frame = k;
            let _ = e.render(&q).unwrap();
        }
        // Pause on frame 3 with the default look: the reference composite.
        let base = e.render(&q).unwrap();
        assert!(
            base.advance_ms < 1.0,
            "pause replayed frames: {} ms",
            base.advance_ms
        );
        let builds = e.tables_builds();

        let mut hot_req = q.clone();
        hot_req.exposure = Some(6.0);
        hot_req.bloom = Some(0.5);
        hot_req.halo = Some(0.12);
        let hot = e.render(&hot_req).unwrap();
        assert!(
            hot.advance_ms < 1.0,
            "look-only change replayed frames: {} ms",
            hot.advance_ms
        );
        assert_ne!(
            hot.png_base64, base.png_base64,
            "exposure/bloom/halo must reach the composite"
        );
        assert_eq!(
            e.tables_builds(),
            builds,
            "a look-only change must reuse the cached CRT tables"
        );

        // Same values again: byte-identical, and it still did not advance.
        let hot_again = e.render(&hot_req).unwrap();
        assert!(
            hot_again.advance_ms < 1.0,
            "replayed frames: {} ms",
            hot_again.advance_ms
        );
        assert_eq!(hot_again.png_base64, hot.png_base64);

        // Each field alone is look-only too.
        for tweak in [
            (
                "exposure",
                RenderRequest {
                    exposure: Some(1.2),
                    ..q.clone()
                },
            ),
            (
                "bloom",
                RenderRequest {
                    bloom: Some(0.0),
                    ..q.clone()
                },
            ),
            (
                "halo",
                RenderRequest {
                    halo: Some(0.0),
                    ..q.clone()
                },
            ),
        ] {
            let (name, r) = tweak;
            let out = e.render(&r).unwrap();
            assert!(out.advance_ms < 1.0, "{name} change replayed frames");
            assert_ne!(out.png_base64, base.png_base64, "{name} must be applied");
        }

        // Back to the default look: the beam state was never touched, so the reference
        // bytes come back (no double deposit, no lost phosphor history).
        let back = e.render(&q).unwrap();
        assert!(
            back.advance_ms < 1.0,
            "look round-trip replayed frames: {} ms",
            back.advance_ms
        );
        assert_eq!(
            back.png_base64, base.png_base64,
            "a look round-trip must not perturb the beam"
        );
    }

    /// #45: `persistence` (`slow_frac`) is physics — it feeds `Beam::set_slow_decay` — so
    /// changing it must still rebuild the simulator and replay frames 0..frame, and the
    /// result must match a fresh engine rendering that frame with the same persistence.
    #[test]
    fn issue_45_persistence_change_still_rewinds() {
        let graph = test_graph("text", "HI");
        let mut e = Engine::new();
        let mut q = req(graph);
        for k in 0..4u64 {
            q.frame = k;
            let _ = e.render(&q).unwrap();
        }
        let base = e.render(&q).unwrap();

        let mut slow = q.clone();
        slow.persistence = Some(0.3);
        let rewound = e.render(&slow).unwrap();
        assert!(
            rewound.advance_ms > 0.0,
            "a persistence change must replay frames 0..{}, advance was 0 ms",
            slow.frame
        );
        assert_ne!(
            rewound.png_base64, base.png_base64,
            "persistence drives the phosphor tail, so the frame must change"
        );

        // Replay parity: a fresh engine at that persistence renders the same bytes.
        let mut fresh = Engine::new();
        let fresh_png = fresh.render(&slow).unwrap();
        assert_eq!(rewound.png_base64, fresh_png.png_base64);

        // The rewind is one-off: pausing again at the same persistence does not replay.
        let paused = e.render(&slow).unwrap();
        assert!(
            paused.advance_ms < 1.0,
            "the second pause at the same persistence replayed frames: {} ms",
            paused.advance_ms
        );
        assert_eq!(paused.png_base64, rewound.png_base64);
    }

    /// #46: a graph edit while paused rewinds the simulator, and the replay must still be
    /// byte-identical to a fresh engine rendering the edited graph at the same frame — the
    /// tube is now reset in place instead of being re-allocated, so this is the anchor that
    /// the reuse (and `ScopeSim::reset_for`) changed no byte.
    #[test]
    fn issue_46_graph_edit_replay_stays_byte_identical() {
        let before = test_graph("text", "HI");
        let after = test_graph("text", "HI!"); // a real edit: different geometry
        let mut e = Engine::new();
        let mut q = req(before);
        q.resolution = 192;
        q.preview = true;
        q.preview_resolution = Some(96);
        for k in 0..4u64 {
            q.frame = k;
            let _ = e.render(&q).unwrap();
        }
        // Pause on frame 3 with the first graph: the reference.
        q.preview = false;
        q.preview_resolution = None;
        let base = e.render(&q).unwrap();
        assert!(
            base.advance_ms < 1.0,
            "the pause replayed frames: {} ms",
            base.advance_ms
        );
        let resets = e.sim_resets();
        let tabs = e.tables_builds();

        // The edit: a new plan, so the tube is reset in place and frames 0..3 replay.
        q.graph = after.clone();
        q.fast_seek = false;
        let edited = e.render(&q).unwrap();
        assert!(
            edited.advance_ms.is_finite() && edited.advance_ms > 0.0,
            "the edit must replay the skipped frames, advance {} ms",
            edited.advance_ms
        );
        assert_eq!(
            e.seek_frames(),
            3,
            "the default path replays every skipped frame (0..3)"
        );
        assert_eq!(
            e.sim_resets(),
            resets + 1,
            "the edit must reset the existing simulator, not build a new one"
        );
        assert_ne!(
            edited.png_base64, base.png_base64,
            "the edit has to reach the frame"
        );
        // …and the composite tables are unchanged: the look geometry did not move.
        assert_eq!(
            e.tables_builds(),
            tabs,
            "a text edit rebuilt the CRT tables"
        );

        // Parity: a fresh engine rendering the edited graph at frame 3, byte for byte.
        let mut fresh = Engine::new();
        let mut fq = q.clone();
        fq.frame = 3;
        let fresh_out = fresh.render(&fq).unwrap();
        assert_eq!(
            edited.png_base64, fresh_out.png_base64,
            "the replayed edit drifted from a fresh sequential render"
        );
        assert_eq!(edited.debug.unwrap().xy, fresh_out.debug.unwrap().xy);

        // The replay is one-off: pausing again at the same graph does not advance.
        let again = e.render(&q).unwrap();
        assert!(
            again.advance_ms < 1.0,
            "the second pause replayed frames: {} ms",
            again.advance_ms
        );
        assert_eq!(again.png_base64, edited.png_base64);
    }

    /// #46, opt-in: `fast_seek` shortens the replay to the phosphor's visible tail, and the
    /// documented bound is that the resulting frame is a *faint residual* away from the full
    /// replay — not that it is byte-identical. Two scenes, each comparing the opt-in frame
    /// against a fresh engine's full replay of the same graph:
    ///
    /// - the app's cheap scene (128², static figure, frame 20, 60 fps): ≤ 2 LSB, and the
    /// replay is 12 frames instead of 20;
    /// - the GUI's paused scene (512², sway, frame 39, 60 fps): ≤ 6 LSB (measured 4).
    ///
    /// The default path is asserted twice over: `fast_seek: false` on the same edit replays
    /// every frame and is byte-identical to the fresh reference.
    #[test]
    fn issue_46_fast_seek_bound() {
        let old_graph = test_graph_n("text", "HI", 1600.0);
        let new_graph = test_graph_n("text", "HI!", 1600.0);

        // A request for the scene: raw RGB8 at the full raster (preview without a smaller
        // preview raster), so the frames can be compared channel by channel.
        let scene = |res: u32, animate: &str, frame: u64| {
            let mut q = req(old_graph.clone());
            q.resolution = res;
            q.samples = 1600; // 60 fps at 96 kHz, the GUI's frame budget
            q.frame = frame;
            q.animate = animate.into();
            q.exposure = Some(3.6);
            q.preview = true;
            q.preview_resolution = None;
            q
        };
        let profile = ScopeProfile::by_name("ideal-dc").unwrap();

        // ---- 128², static, frame 20 ----
        let q = scene(128, "off", 20);
        // The reference: a fresh engine replaying 0..19 of the edited graph.
        let mut editing = q.clone();
        editing.graph = new_graph.clone();
        let reference = Engine::new().render(&editing).unwrap();
        assert_eq!(Engine::seek_tail(&q, &profile, "scope", 128), 12);

        // An engine that played the old graph up to frame 19, then re-renders frame 20 with
        // the opt-in on: only the last 12 frames replay.
        let mut fast = Engine::new();
        let mut qp = q.clone();
        for k in 0..20u64 {
            qp.frame = k;
            let _ = fast.render(&qp).unwrap();
        }
        let seeked = fast.render(&editing_with(&editing, true)).unwrap();
        assert_eq!(
            fast.seek_frames(),
            12,
            "the opt-in window is the last 12 frames of 20"
        );
        assert!(seeked.advance_ms.is_finite() && seeked.advance_ms > 0.0);
        let delta = max_channel_delta(&reference, &seeked);
        println!("fast_seek 128² static frame 20: max |Δ| = {delta} LSB");
        assert!(
            delta <= 2,
            "the opt-in frame drifted {delta} LSB from the full replay (bound 2)"
        );

        // The default path: the same edit replays every frame and is byte-identical.
        let mut slow = Engine::new();
        for k in 0..20u64 {
            qp.frame = k;
            let _ = slow.render(&qp).unwrap();
        }
        let default_edit = slow.render(&editing).unwrap();
        assert_eq!(
            slow.seek_frames(),
            20,
            "the default path replays every skipped frame"
        );
        assert_eq!(
            default_edit.png_base64, reference.png_base64,
            "the default replay drifted from the fresh reference"
        );

        // ---- 512², sway, frame 39: the GUI's paused scene ----
        let q5 = scene(512, "sway", 39);
        let mut editing5 = q5.clone();
        editing5.graph = new_graph.clone();
        let reference5 = Engine::new().render(&editing5).unwrap();
        let mut fast5 = Engine::new();
        let mut qp5 = q5.clone();
        for k in 0..39u64 {
            qp5.frame = k;
            let _ = fast5.render(&qp5).unwrap();
        }
        let seeked5 = fast5.render(&editing_with(&editing5, true)).unwrap();
        assert_eq!(fast5.seek_frames(), 12, "the opt-in window at frame 39");
        let delta5 = max_channel_delta(&reference5, &seeked5);
        println!("fast_seek 512² sway frame 39: max |Δ| = {delta5} LSB");
        assert!(
            delta5 <= 6,
            "the opt-in frame drifted {delta5} LSB from the full replay (bound 6, \
             measured 4)"
        );
    }

    /// `req` with the opt-in switch set (the frontend's live-edit flag).
    fn editing_with(req: &RenderRequest, fast_seek: bool) -> RenderRequest {
        RenderRequest {
            fast_seek,
            ..req.clone()
        }
    }

    /// Max per-channel difference between two raw-RGB frames (base64 of RGB8, not PNG).
    fn max_channel_delta(a: &RenderResponse, b: &RenderResponse) -> u8 {
        let pa = base64::engine::general_purpose::STANDARD
            .decode(&a.png_base64)
            .unwrap();
        let pb = base64::engine::general_purpose::STANDARD
            .decode(&b.png_base64)
            .unwrap();
        assert_eq!(pa.len(), pb.len(), "the two frames are not the same raster");
        assert_eq!(a.mime, "image/x-rgb", "the scene must render raw RGB8");
        pa.iter()
            .zip(&pb)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0)
    }

    /// #66: with `scan params[0] == 0` (the convention in every showcase graph) the request's
    /// sample budget *is* the frame's `n`, so it is simulator state: changing only `samples`
    /// on the same frame must rebuild the tube and replay, and the reply's pixels, `frameN`
    /// and debug trace must all belong to the new budget.
    ///
    /// Before the fix the budget was not in `SimKey`, so this took the `already_current`
    /// branch: the composite came from the old `samples = 1600` phosphor while `frameN` and
    /// the debug trace described the new 400-sample frame.
    #[test]
    fn issue_66_samples_change_rerenders_same_frame() {
        let graph = test_graph_n("text", "HI", 0.0); // scan n from the frame context
        let mut e = Engine::new();
        let mut q = req(graph);
        q.frame = 5;
        q.samples = 1600;
        let wide = e.render(&q).unwrap();
        assert_eq!(wide.frame_n, 1600);
        assert_eq!(wide.debug.as_ref().unwrap().xy.len(), 3200);
        assert_eq!(e.seek_frames(), 5);

        // Same frame, budget cut 4x: a replayed history at 400 samples, not a 1600-sample
        // standing image with a 400-sample frame deposited on top.
        q.samples = 400;
        let narrow = e.render(&q).unwrap();
        assert_eq!(
            e.seek_frames(),
            5,
            "the budget change has to replay frames 0..5 at the new budget"
        );
        assert_eq!(narrow.frame_n, 400);
        assert_eq!(narrow.debug.as_ref().unwrap().xy.len(), 800);
        assert_ne!(
            narrow.png_base64, wide.png_base64,
            "the budget drives the scan, so the pixels must change"
        );

        // Parity: a fresh engine that never saw the 1600 budget renders the same frame.
        let fresh = Engine::new().render(&q).unwrap();
        assert_eq!(
            narrow.png_base64, fresh.png_base64,
            "the replayed budget change drifted from a fresh sequential render"
        );
        assert_eq!(
            narrow.debug.unwrap().xy,
            fresh.debug.unwrap().xy,
            "frameN/debug and the pixels must agree"
        );
    }

    /// #67: the fast-seek window is sized from the sample count the replayed frames really
    /// carry (`f.n`), not from `req.samples`. A graph pinning `scan n = 400` under a
    /// `samples = 1600` request replays at `96000/400 = 240 fps`, four times the rate the
    /// budget implies, so a budget-sized window replays a quarter of the frames the residual
    /// bound needs.
    #[test]
    fn issue_67_fast_seek_window_follows_scan_n() {
        let old_graph = test_graph_n("text", "HI", 400.0);
        let new_graph = test_graph_n("text", "HI!", 400.0);
        let profile = ScopeProfile::by_name("ideal-dc").unwrap();

        let mut q = req(old_graph);
        q.samples = 1600; // the request's budget, which the graph overrides
        q.frame = 60;
        q.preview = true; // raw RGB8 at the full raster, so frames compare channel by channel
        q.preview_resolution = None;

        let budget_tail = Engine::seek_tail(&q, &profile, "scope", 128);
        let frame_tail = Engine::seek_tail_n(&q, &profile, "scope", 128, 400.0, DEFAULT_SEEK_TAIL);
        println!("fast_seek window: from budget {budget_tail}, from the frame's n {frame_tail}");
        assert_eq!(budget_tail, 12, "the budget-sized window (the bug)");
        assert!(
            frame_tail >= 3 * budget_tail,
            "the window must follow the frame's n: {frame_tail} vs {budget_tail}"
        );
        assert!(
            frame_tail < DEFAULT_SEEK_TAIL,
            "the mixed-n window must stay inside the {DEFAULT_SEEK_TAIL}-frame default cap"
        );

        // The reference: a fresh engine's full replay of the edited graph at frame 60.
        let mut editing = q.clone();
        editing.graph = new_graph;
        let reference = Engine::new().render(&editing).unwrap();

        // An engine that played the old graph up to frame 59, then re-renders frame 60 with
        // the opt-in on.
        let mut fast = Engine::new();
        let mut played = q.clone();
        for k in 0..60u64 {
            played.frame = k;
            let _ = fast.render(&played).unwrap();
        }
        let seeked = fast.render(&editing_with(&editing, true)).unwrap();
        assert_eq!(
            fast.seek_frames(),
            frame_tail,
            "the opt-in window must be sized from the replayed frames' n"
        );
        let delta = max_channel_delta(&reference, &seeked);
        println!("fast_seek mixed n (n=400, samples=1600) frame 60: max |Δ| = {delta} LSB");
        assert!(
            delta <= 6,
            "the mixed-n opt-in frame drifted {delta} LSB from the full replay (bound 6)"
        );
    }

    /// #68: `frame` is the one request input with no natural small range — reaching it costs
    /// `0..frame` evaluations on the single render worker. A huge index must be a user-visible
    /// error, and the engine must stay usable afterwards.
    #[test]
    fn issue_68_frame_ceiling_rejected() {
        let graph = test_graph("text", "HI");
        let mut e = Engine::new();
        let mut q = req(graph);
        q.frame = 2;
        let _ = e.render(&q).unwrap();

        for frame in [MAX_FRAME + 1, 1_000_000, u64::MAX] {
            let mut bad = q.clone();
            bad.frame = frame;
            let err = e.render(&bad).unwrap_err();
            assert!(
                err.contains("ceiling") && err.contains(&MAX_FRAME.to_string()),
                "frame {frame} must be rejected against the documented ceiling: {err}"
            );
        }

        // Rejection does not disturb the tube: the next legal frame renders as if nothing
        // had been asked. Frame 3 is one past the last rendered frame, so exactly one frame
        // is still owed — not the rejected index.
        q.frame = 4;
        let ok = e.render(&q).unwrap();
        assert_eq!(ok.frame_index, 4);
        assert_eq!(e.seek_frames(), 1, "only frame 3 was still owed");
    }

    /// #69: `reset: true` zeroes the tube, so the replay it owes is frames 0..frame — a
    /// fast-seek tail of a zeroed tube is a different (nearly empty) picture. `reset` wins
    /// over `fast_seek`.
    ///
    /// The scene runs 1 600 samples at 96 kHz (60 fps), the GUI's frame budget, so the #46
    /// window is 12 frames — shorter than the 20-frame replay the reset owes.
    #[test]
    fn issue_69_reset_with_fast_seek_replays_from_zero() {
        let graph = test_graph_n("text", "HI", 1600.0);
        let mut e = Engine::new();
        let mut q = req(graph);
        q.samples = 1600;
        for k in 0..20u64 {
            q.frame = k;
            let _ = e.render(&q).unwrap();
        }

        let mut reset = q.clone();
        reset.frame = 20;
        reset.reset = true;
        reset.fast_seek = true;
        let fixed = e.render(&reset).unwrap();
        assert_eq!(
            e.seek_frames(),
            20,
            "reset + fastSeek must replay frames 0..20, not the fast-seek tail"
        );

        // A fresh engine doing the same reset renders the same frame.
        let fresh = Engine::new().render(&reset).unwrap();
        assert_eq!(
            fixed.png_base64, fresh.png_base64,
            "the reset replay drifted from a fresh engine"
        );

        // What the bug produced: the same frame on a zeroed tube replayed only over the
        // fast-seek window (12 of the 20 frames), i.e. the tail of an empty tube.
        let mut tail_only = Engine::new();
        let mut tq = q.clone();
        tq.frame = 20;
        tq.fast_seek = true;
        let broken = tail_only.render(&tq).unwrap();
        assert_eq!(
            tail_only.seek_frames(),
            12,
            "the #46 tail window, which is what reset must not settle for"
        );
        assert!(
            fixed.energy_sum > broken.energy_sum,
            "the full replay must carry the phosphor the 12-frame tail of a zeroed tube \
             dropped ({} vs {})",
            broken.energy_sum,
            fixed.energy_sum
        );
    }

    /// #70: the beam clamps `persistence` to `0.0..=0.5`, so two out-of-range values that
    /// build the same tube must share a `SimKey` — otherwise every slider step past the end
    /// stops replays frames 0..frame for a byte-identical image.
    #[test]
    fn issue_70_out_of_range_persistence_shares_key() {
        let graph = test_graph("text", "HI");
        let mut e = Engine::new();
        let mut q = req(graph);
        q.frame = 4;
        q.persistence = Some(0.6);
        let top = e.render(&q).unwrap();
        assert_eq!(e.seek_frames(), 4, "the first persistence render replays");

        q.persistence = Some(0.7); // clamps to the same 0.5 tail as 0.6
        let top_again = e.render(&q).unwrap();
        assert_eq!(
            e.seek_frames(),
            0,
            "0.6 and 0.7 are the same tube: no replay"
        );
        assert_eq!(top_again.png_base64, top.png_base64);

        q.persistence = Some(0.0);
        let none_tail = e.render(&q).unwrap();
        assert_eq!(e.seek_frames(), 4, "0.0 is a real physics change");
        q.persistence = Some(-1.0); // clamps to the same 0.0 as the line above
        let below = e.render(&q).unwrap();
        assert_eq!(
            e.seek_frames(),
            0,
            "-1.0 and 0.0 are the same tube: no replay"
        );
        assert_eq!(below.png_base64, none_tail.png_base64);

        // In-range changes are still physics: they rewind and replay.
        q.persistence = Some(0.4);
        let _ = e.render(&q).unwrap();
        assert_eq!(e.seek_frames(), 4, "an in-range change must still rewind");
        q.persistence = Some(0.3);
        let _ = e.render(&q).unwrap();
        assert_eq!(
            e.seek_frames(),
            4,
            "two different in-range tails must not share a key"
        );
    }

    #[test]
    fn save_last_png_writes_valid_file() {
        let mut e = Engine::new();
        let _ = e.render(&req(test_graph("text", "HI"))).unwrap();
        let path = std::env::temp_dir().join(format!("owb-gui-test-{}.png", std::process::id()));
        e.save_last_png(path.to_str().unwrap()).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"\x89PNG");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn preview_uses_raw_rgb_and_still_exports_png() {
        let mut e = Engine::new();
        let mut q = req(test_graph("text", "HI"));
        q.resolution = 192;
        q.preview = true;
        q.preview_resolution = Some(96);
        let r = e.render(&q).unwrap();
        assert!(r.preview);
        assert_eq!(r.mime, "image/x-rgb");
        assert_eq!(r.width, 96);
        assert_eq!(r.height, 96);
        assert_eq!(r.resolution, 96);
        assert_eq!(r.sim_resolution, 192);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&r.png_base64)
            .unwrap();
        assert_eq!(bytes.len(), (96 * 96 * 3) as usize);
        assert_eq!(r.image_bytes, bytes.len());
        let path =
            std::env::temp_dir().join(format!("owb-gui-test-preview-{}.png", std::process::id()));
        e.save_last_png(path.to_str().unwrap()).unwrap();
        let png = fs::read(&path).unwrap();
        assert_eq!(&png[..4], b"\x89PNG");
        // PNG IHDR width at bytes 16..20 is the full simulator raster.
        assert_eq!(
            u32::from_be_bytes([png[16], png[17], png[18], png[19]]),
            192
        );
        let _ = fs::remove_file(path);
    }

    /// Split a `render_raw` payload into `(meta, frame bytes)` the way the
    /// frontend does: 4-byte LE length, that many bytes of UTF-8 JSON, then pixels.
    fn split_raw(payload: &[u8]) -> (serde_json::Value, Vec<u8>) {
        assert!(payload.len() >= 4, "payload shorter than its header");
        let meta_len =
            u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
        assert!(
            4 + meta_len <= payload.len(),
            "meta length {meta_len} runs past the {} byte payload",
            payload.len()
        );
        let meta: serde_json::Value = serde_json::from_slice(&payload[4..4 + meta_len])
            .expect("meta header must be valid JSON");
        (meta, payload[4 + meta_len..].to_vec())
    }

    /// #29: the binary preview payload is `[u32 LE meta_len][meta JSON][RGB8]`, and
    /// its RGB bytes are byte-identical to what the JSON `render` command carries in
    /// `png_base64` for the same preview request (the parity anchor).
    #[test]
    fn issue_29_render_raw_payload_header_and_bytes() {
        let graph = test_graph("text", "HI");
        let mut q = req(graph);
        q.resolution = 192;
        q.preview = true;
        q.preview_resolution = Some(96);

        let mut raw_engine = Engine::new();
        let payload = raw_engine.render_raw_preview(&q).unwrap();
        assert!(payload.len() > 4, "payload has no header");
        let meta_len =
            u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
        assert!(meta_len > 0, "meta header is empty");
        assert_eq!(
            4 + meta_len,
            payload.len() - (96 * 96 * 3) as usize,
            "4-byte header + meta + RGB8 must account for the whole payload"
        );
        let meta: serde_json::Value =
            serde_json::from_slice(&payload[4..4 + meta_len]).expect("meta must be JSON");
        assert_eq!(meta["mime"], "image/x-rgb");
        assert_eq!(meta["rgb"], true);
        assert_eq!(meta["preview"], true);
        assert_eq!(meta["width"], 96);
        assert_eq!(meta["height"], 96);
        assert_eq!(meta["resolution"], 96);
        assert_eq!(meta["simResolution"], 192);
        assert_eq!(meta["frameIndex"], 0);
        assert_eq!(meta["frameN"], 400);
        assert_eq!(meta["imageBytes"], (96 * 96 * 3) as u64);
        // The meta header is small: no pixels, no base64 in it.
        assert!(
            meta.get("pngBase64").is_none(),
            "meta must not carry base64"
        );
        assert!(
            meta_len < 2048,
            "meta header is {meta_len} bytes — it must stay a header, not a payload"
        );
        let raw_pixels = &payload[4 + meta_len..];
        assert_eq!(raw_pixels.len(), (96 * 96 * 3) as usize);

        // Parity: the JSON path's preview frame, base64-decoded, is the same RGB8.
        let mut json_engine = Engine::new();
        let json = json_engine.render(&q).unwrap();
        assert_eq!(json.mime, "image/x-rgb");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&json.png_base64)
            .unwrap();
        assert_eq!(
            raw_pixels,
            &decoded[..],
            "raw preview bytes drifted from render()"
        );
        assert!(
            meta["totalMs"].as_f64().is_some(),
            "meta must carry totalMs"
        );
    }

    /// #29: a preview request skips the energy statistics and the debug payload in
    /// the binary meta (they are computed on pause); a non-preview request through
    /// the same path still carries both, and the JSON command is unchanged.
    #[test]
    fn issue_29_preview_skips_stats_and_debug() {
        let graph = test_graph("text", "HI");
        let mut q = req(graph);
        q.resolution = 192;
        q.preview = true;
        q.preview_resolution = Some(96);

        let mut e = Engine::new();
        let payload = e.render_raw_preview(&q).unwrap();
        let (meta, _pixels) = split_raw(&payload);
        let null = Some(&serde_json::Value::Null);
        assert_eq!(
            meta.get("energyPeak"),
            null,
            "preview meta must carry energyPeak = null (skipped, not measured)"
        );
        assert_eq!(
            meta.get("energySum"),
            null,
            "preview meta must carry energySum = null"
        );
        assert_eq!(
            meta.get("litFraction"),
            null,
            "preview meta must carry litFraction = null"
        );
        assert_eq!(
            meta.get("debug"),
            null,
            "preview meta must carry debug = null (no 12.8 KB trace)"
        );

        // Paused (non-preview) through the same binary path: stats and debug are back.
        let mut paused_req = q.clone();
        paused_req.preview = false;
        paused_req.preview_resolution = None;
        paused_req.frame = 1;
        let paused = e.render_raw_preview(&paused_req).unwrap();
        let (pmeta, pbytes) = split_raw(&paused);
        assert_eq!(pmeta["mime"], "image/png");
        assert_eq!(pmeta["preview"], false);
        assert!(
            pmeta["energyPeak"].as_f64().unwrap_or(0.0) > 0.0,
            "a paused raw render must still measure energy"
        );
        assert!(pmeta["litFraction"].as_f64().is_some());
        assert_eq!(
            pmeta["debug"]["xy"].as_array().map(|a| a.len()),
            Some(800),
            "a paused raw render must still carry the debug trace"
        );
        assert_eq!(&pbytes[..4], b"\x89PNG");

        // The JSON command keeps its old shape: stats + debug even for a preview
        // request (the pause/export/oracle path is untouched by #29).
        let mut j = Engine::new();
        let r = j.render(&q).unwrap();
        assert!(r.energy_peak > 0.0);
        assert!(r.debug.is_some());
        assert!(r.png_base64.len() > 4);
    }

    // ---------------------------------------------------------------- issue #30

    /// The showcase project, resolved from the crate (not the workspace root), so the
    /// CI `windows` job and a local check agree.
    fn showcase_path() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/data/showcase/showcase.owb")
    }

    /// Copy the showcase into its own scratch directory together with every asset its
    /// import nodes name (imports resolve against the document's directory), so the
    /// project opens and renders its frames from anywhere.
    fn scratch_showcase(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("owb-gui-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let assets = dir.join("tests/data/showcase/assets");
        fs::create_dir_all(&assets).expect("create the asset tree");
        let src_assets = showcase_path()
            .parent()
            .expect("showcase dir")
            .join("assets");
        for entry in fs::read_dir(&src_assets).expect("read the showcase assets") {
            let entry = entry.expect("asset entry");
            fs::copy(entry.path(), assets.join(entry.file_name())).expect("copy the asset");
        }
        let path = dir.join("showcase.owb");
        fs::copy(showcase_path(), &path).expect("copy the showcase");
        path
    }

    fn project_req(beat: f64) -> ProjectRenderRequest {
        ProjectRenderRequest {
            beat,
            resolution: 128,
            preview_resolution: None,
            profile: None,
            reset: true,
            exposure: None,
            bloom: None,
            halo: None,
            persistence: None,
            music: None,
            mix_shape: None,
            mix_music: None,
            mix_frame: None,
        }
    }

    /// The reference frame for one beat: what `owb project render --out` builds
    /// (`cmd/pipeline.rs`: `build_sim(profile, cue_look, fs, res, Scope)` +
    /// `render_frame` → `sim.render_rgb(frame)`), independently of the GUI's path.
    ///
    /// `ProjectEngine::frame_at` is the oracle for the frame; the profile is the first
    /// cue's oscillation profile (one profile per project render) and the look is the
    /// beat's incoming cue.
    fn project_reference(project: &Project, beat: f64, res: u32) -> Vec<u8> {
        let mut engine = ProjectEngine::new(project).expect("the project compiles");
        let frame = engine.frame_at(beat).expect("the beat renders");
        let pos = project.locate(beat);
        let cue = &project.cues[pos.cue_index];
        let osc = project
            .oscillation(&cue.oscillation)
            .expect("every cue names an embedded oscillation");
        let profile_name = project
            .cues
            .first()
            .and_then(|first| project.oscillation(&first.oscillation))
            .expect("a first cue names the project's profile")
            .profile
            .clone();
        let mut profile = ScopeProfile::by_name(&profile_name).expect("the profile exists");
        profile.res = res;
        let mut look: CrtLook = osc.look.to_crt_look();
        look.res = res;
        let mut sim = ScopeSim::with_look(&profile, look);
        sim.render_rgb(&frame)
    }

    /// #30: the showcase opens through the new backend path and all nine cues list with
    /// their start beats, lengths, transitions and eases (quoted from the document).
    #[test]
    fn issue_30_showcase_lists_nine_cues() {
        let path = showcase_path();
        assert!(path.is_file(), "missing {}", path.display());
        let text = fs::read_to_string(&path).expect("the showcase is readable");
        let mut e = Engine::new();
        let doc = e
            .project_open(path.to_str().unwrap())
            .expect("the showcase opens");

        assert_eq!(doc.name, "cold-start-showcase");
        assert_eq!(doc.bpm, 120.0);
        assert_eq!(doc.meter, [4, 4]);
        assert_eq!(doc.clock, "internal");
        assert!(doc.looping);
        assert_eq!(doc.resolution, 1600);
        assert_eq!(doc.preview_resolution, 256);
        // Every showcase scan node inherits `settings.resolution`.
        assert_eq!(doc.samples_per_frame, 1600);
        assert_eq!(doc.total_beats, 68.0);
        assert_eq!(doc.cues.len(), 9);
        assert_eq!(doc.oscillations.len(), 9);

        // (oscillation, start beat, length, transition kind, transition beats, ease) —
        // the cue table of tests/data/showcase/showcase.owb.
        let want = [
            ("boot-title", 0.0, 4.0, "cut", 0.0, "linear"),
            ("badge", 4.0, 8.0, "blend", 2.0, "in_out"),
            ("blueprint", 12.0, 8.0, "morph", 4.0, "linear"),
            ("machining", 20.0, 8.0, "blend", 2.0, "in"),
            ("crystal", 28.0, 8.0, "morph", 2.0, "out"),
            ("raster-scan", 36.0, 8.0, "cut", 0.0, "linear"),
            ("waypoints", 44.0, 8.0, "blend", 4.0, "out"),
            ("morph-lab", 52.0, 8.0, "morph", 4.0, "in_out"),
            ("hatch-plate", 60.0, 8.0, "blend", 2.0, "linear"),
        ];
        for (i, (name, start, length, kind, beats, ease)) in want.iter().enumerate() {
            let cue = &doc.cues[i];
            assert_eq!(cue.index, i);
            assert_eq!(&cue.oscillation, name, "cue {i} oscillation");
            assert_eq!(cue.start_beat, *start, "cue {i} start beat");
            assert_eq!(cue.length_beats, *length, "cue {i} length");
            assert_eq!(cue.end_beat, start + length, "cue {i} end beat");
            assert_eq!(&cue.transition_kind, kind, "cue {i} transition kind");
            assert_eq!(
                cue.transition_beats, *beats,
                "cue {i} transition window (a cut spans zero)"
            );
            assert_eq!(&cue.transition_ease, ease, "cue {i} ease");
            assert_eq!(cue.profile, doc.oscillations[i].profile, "cue {i} profile");
        }
        // The cue starts are the document's own getters.
        let parsed = parse_project(&text).expect("the document parses");
        for (i, cue) in doc.cues.iter().enumerate() {
            assert_eq!(cue.start_beat, parsed.cue_start_beats(i), "cue {i}");
        }

        // The trigger map, as the file writes it.
        assert_eq!(doc.triggers.len(), 6);
        assert_eq!(doc.triggers[0].on, TriggerOn::Note(60));
        assert_eq!(doc.triggers[0].action, TriggerAction::Next);
        assert_eq!(doc.triggers[1].on, TriggerOn::Note(59));
        assert_eq!(doc.triggers[1].action, TriggerAction::Prev);
        assert_eq!(
            doc.triggers[2].action,
            TriggerAction::Goto(CueRef::Index(0)),
            "cc 21 -> goto cue 0"
        );
        assert_eq!(
            doc.triggers[3].action,
            TriggerAction::Goto(CueRef::Name("crystal".into())),
            "cc 22 -> goto the crystal cue by name"
        );
        assert_eq!(doc.triggers[4].action, TriggerAction::Hold);
        assert_eq!(doc.triggers[5].action, TriggerAction::Resume);

        // The oscillation summaries the inspector reads.
        let boot = &doc.oscillations[0];
        assert_eq!(boot.name, "boot-title");
        assert_eq!(boot.profile, "ideal-dc");
        assert_eq!(boot.motion, "sway");
        assert_eq!(boot.motion_period_beats, 4.0);
        assert!(
            boot.graph_json.contains("\"scan\""),
            "graph JSON for the inspector"
        );
        assert!(boot.nodes >= 3);
    }

    /// #30: a beat rendered through the GUI's preview path is the frame
    /// `ProjectEngine::frame_at` gives, composited by the shared CRT path — for a cut, a
    /// blend window and a morph window.
    #[test]
    fn issue_30_project_frame_matches_project_engine() {
        let path = showcase_path();
        let text = fs::read_to_string(&path).expect("the showcase is readable");
        let mut project = parse_project(&text).expect("the document parses");
        // #90: `project_open` (and `owb project render`) resolves import paths against the
        // document before compiling; the reference engine must compile the same resolved
        // project, or the badge cue renders empty here while the GUI renders the badge.
        resolve_import_paths(&mut project, path.parent().unwrap_or_else(|| Path::new("")));
        let mut e = Engine::new();
        e.project_open(path.to_str().unwrap())
            .expect("the showcase opens");

        let res = 128u32;
        // beat 0.5: cue 0 (boot-title), a cut — no transition window.
        // beat 5.0: cue 1 (badge) inside its 2-beat blend from beat 4 (amount 0.5).
        // beat 14.0: cue 2 (blueprint) inside its 4-beat morph from beat 12 (amount 0.5).
        let beats = [(0.5, 0usize, "cut"), (5.0, 1, "blend"), (14.0, 2, "morph")];
        let mut seen: Vec<Vec<u8>> = Vec::new();
        for (beat, cue_index, kind) in beats {
            let payload = e
                .project_frame_raw(&project_req(beat))
                .expect("the beat renders");
            let (meta, pixels) = split_raw(&payload);
            assert_eq!(meta["mime"], "image/x-rgb");
            assert_eq!(meta["rgb"], true);
            assert_eq!(meta["preview"], false, "no downsample at 128²");
            assert_eq!(meta["width"], res);
            assert_eq!(meta["height"], res);
            assert_eq!(meta["resolution"], res);
            assert_eq!(meta["simResolution"], res);
            assert_eq!(meta["imageBytes"], (res * res * 3) as u64);
            assert_eq!(meta["frameN"], 1600, "the project's one frame budget");
            assert_eq!(meta["beat"].as_f64().unwrap(), beat);
            assert_eq!(meta["cueIndex"], cue_index as u64, "beat {beat} cue");
            assert_eq!(meta["transitionKind"], kind, "beat {beat} transition kind");
            assert_eq!(pixels.len(), (res * res * 3) as usize);

            // The parity anchor: the same frame through `ProjectEngine::frame_at` and a
            // fresh tube (what `owb project render --out` writes), byte for byte.
            let reference = project_reference(&project, beat, res);
            assert_eq!(
                pixels, reference,
                "beat {beat}: the GUI's frame drifted from ProjectEngine::frame_at"
            );

            // Deterministic: the same beat, rendered again from a fresh tube, is identical
            // (a project frame is a pure function of the beat).
            let again = e
                .project_frame_raw(&project_req(beat))
                .expect("the beat re-renders");
            let (_, again_pixels) = split_raw(&again);
            assert_eq!(again_pixels, pixels, "beat {beat} rendered twice");
            seen.push(pixels);
        }
        assert_ne!(
            seen[0], seen[1],
            "a cut and a blend must not draw the same picture"
        );
        assert_ne!(
            seen[1], seen[2],
            "a blend and a morph must not draw the same picture"
        );

        // The transition window reports its progress: beat 14 is half of the 4-beat morph.
        let payload = e.project_frame_raw(&project_req(14.0)).unwrap();
        let (meta, _) = split_raw(&payload);
        assert_eq!(meta["outgoingCue"], 1, "the morph fades cue 1 out");
        assert!((meta["transitionProgress"].as_f64().unwrap() - 0.5).abs() < 1e-12);
        assert!((meta["transitionAmount"].as_f64().unwrap() - 0.5).abs() < 1e-12);
        assert_eq!(meta["cueOscillation"], "blueprint");
        assert_eq!(
            meta["profile"], "ideal-dc",
            "one profile per render, the first cue's"
        );
    }

    /// Decode an 8-bit RGB PNG to `(width, height, rgb)` (issue #22 tests).
    fn decode_png_rgb(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info().expect("PNG header");
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).expect("PNG frame");
        assert_eq!(info.color_type, png::ColorType::Rgb, "RGB PNG");
        assert_eq!(info.bit_depth, png::BitDepth::Eight, "8-bit PNG");
        buf.truncate(info.buffer_size());
        (info.width, info.height, buf)
    }

    /// Issue #22: every cue's deck-rail thumbnail is the frame `owb project render --out
    /// --beat <first settled beat>` writes — the nine showcase cues (cuts, blends and
    /// morphs), compared pixel for pixel against the CLI pipeline's own `--out` PNG at
    /// the same raster.
    #[test]
    fn issue_22_every_cue_thumbnail_equals_the_cli_out_frame() {
        let dir = std::env::temp_dir().join(format!("owb-gui-thumbs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        let path = scratch_showcase("thumbs-cli");
        let text = fs::read_to_string(&path).expect("the showcase is readable");
        let project = parse_project(&text).expect("the showcase parses");
        let res = 128u32;
        let mut e = Engine::new();
        e.project_open(path.to_str().unwrap())
            .expect("the showcase opens");

        let mut seen: Vec<Vec<u8>> = Vec::new();
        for i in 0..project.cues.len() {
            let thumb = e
                .project_thumbnail(&ProjectThumbnailRequest {
                    cue_index: i,
                    resolution: res,
                })
                .expect("the thumbnail renders");
            assert_eq!(thumb.cue_index, i);
            assert_eq!((thumb.width, thumb.height), (res, res));
            let png = base64::engine::general_purpose::STANDARD
                .decode(&thumb.png_base64)
                .expect("thumbnail base64");
            let (w, h, got) = decode_png_rgb(&png);
            assert_eq!((w, h), (res, res));

            let cue = &project.cues[i];
            let settled = project.cue_start_beats(i) + cue.transition.span_beats();
            let out = dir.join(format!("cli-cue-{i}.png"));
            let opts = owb_cli::api::RenderOptions {
                png: Some(out.clone()),
                beat: settled,
                res,
                ..Default::default()
            };
            owb_cli::api::render_project_file(path.to_str().unwrap(), &opts, &mut |_| true)
                .expect("the CLI --out render");
            let cli_png = fs::read(&out).expect("read the CLI PNG");
            let (cw, ch, want) = decode_png_rgb(&cli_png);
            assert_eq!((cw, ch), (res, res));
            assert!(
                got == want,
                "cue {i} ({:?}) thumbnail differs from `owb project render --out --beat {settled}`",
                cue.oscillation
            );

            // The rendered beat is the settled frame: inside this cue, past its transition
            // window (a blend/morph cue's literal first frame is the outgoing cue).
            let bpf = 1600.0 / 96_000.0 * (project.bpm / 60.0);
            assert!(
                (thumb.beat - settled).abs() <= bpf,
                "cue {i}: rendered beat {} vs settled {settled}",
                thumb.beat
            );
            let pos = project.locate(thumb.beat);
            assert_eq!(
                pos.cue_index, i,
                "cue {i}: thumbnail beat {} lands in cue {}",
                thumb.beat, pos.cue_index
            );
            assert!(
                pos.outgoing.is_none(),
                "cue {i}: thumbnail beat {} is still inside the transition window",
                thumb.beat
            );
            seen.push(got);
        }
        // Nine cues, nine distinct pictures: neighbour duplication would mean the settled
        // beat rule regressed to the literal first frame.
        for i in 0..seen.len() {
            for j in (i + 1)..seen.len() {
                assert!(
                    seen[i] != seen[j],
                    "cues {i} and {j} render identical thumbnails"
                );
            }
        }
        // An out-of-range cue is an error, not a panic.
        assert!(e
            .project_thumbnail(&ProjectThumbnailRequest {
                cue_index: project.cues.len(),
                resolution: res,
            })
            .is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Issue #22: a thumbnail renders on a throwaway tube — the preview's tube and the
    /// export slot `save_rendered_png` reads are left exactly as they were, and a
    /// `project_transport` preview override neither leaks into the thumbnail nor is
    /// discarded by it.
    #[test]
    fn issue_22_thumbnail_leaves_the_preview_and_export_state_alone() {
        let path = scratch_showcase("thumbs-state");
        let res = 128u32;
        let mut e = Engine::new();
        e.project_open(path.to_str().unwrap())
            .expect("the showcase opens");
        let mut ref_e = Engine::new();
        ref_e
            .project_open(path.to_str().unwrap())
            .expect("the reference opens");

        // A preview sequence: paused beat 5 (single exposure), then two playback frames
        // that carry the tube (`reset: false`).
        let q = |beat: f64, reset: bool| ProjectRenderRequest {
            beat,
            resolution: res,
            reset,
            ..Default::default()
        };
        e.project_frame_image(&q(5.0, true)).expect("pause");
        e.project_frame_image(&q(5.4, false)).expect("play 1");
        let (shown, shown_meta) = e.project_frame_image(&q(5.8, false)).expect("play 2");
        ref_e.project_frame_image(&q(5.0, true)).expect("pause");
        ref_e.project_frame_image(&q(5.4, false)).expect("play 1");
        let (ref_shown, _) = ref_e.project_frame_image(&q(5.8, false)).expect("play 2");
        assert!(shown == ref_shown);

        // The thumbnail renders (cue 1 is a blend cue, the expensive one).
        let thumb = e
            .project_thumbnail(&ProjectThumbnailRequest {
                cue_index: 1,
                resolution: res,
            })
            .expect("thumbnail");
        assert!(thumb.png_base64.len() > 16);

        // 1. The export slot still holds the frame on screen, at its scanner index.
        let export =
            std::env::temp_dir().join(format!("owb-gui-thumb-export-{}.png", std::process::id()));
        e.save_last_png_for(export.to_str().unwrap(), Some(shown_meta.frame_index))
            .expect("the export slot survived the thumbnail render");
        let (ew, eh, exported) = decode_png_rgb(&fs::read(&export).expect("read export"));
        assert_eq!((ew, eh), (res, res));
        assert!(exported == shown, "the export slot holds another frame");
        let _ = fs::remove_file(&export);

        // 2. The tube continues from where playback was: the next frame is byte-identical
        // to the reference engine that never rendered a thumbnail.
        let (next, _) = e.project_frame_image(&q(6.2, false)).expect("play 3");
        let (ref_next, _) = ref_e.project_frame_image(&q(6.2, false)).expect("play 3");
        assert!(
            next == ref_next,
            "the thumbnail disturbed the preview's phosphor history"
        );

        // 3. A preview-only transport override (the deck's unsaved bpm) never changes a
        // thumbnail and is still in place after it: at 90 bpm cue 1's settled beat 6 would
        // be scanner frame 80 instead of 242.
        e.project_frame_image(&q(5.0, true)).expect("pause");
        e.project_transport(90.0, true).expect("transport override");
        let thumb90 = e
            .project_thumbnail(&ProjectThumbnailRequest {
                cue_index: 1,
                resolution: res,
            })
            .expect("thumbnail under a transport override");
        let plain = ref_e
            .project_thumbnail(&ProjectThumbnailRequest {
                cue_index: 1,
                resolution: res,
            })
            .expect("thumbnail at the document tempo");
        assert_eq!(
            thumb90.png_base64, plain.png_base64,
            "a preview transport override leaked into a thumbnail"
        );
        assert_eq!(thumb90.beat, plain.beat);
        let (_, meta) = e
            .project_frame_image(&q(5.0, true))
            .expect("pause after thumb");
        assert_eq!(
            meta.frame_index, 40,
            "the thumbnail dropped the 90 bpm transport override (beat 5 = local 1.0 @ 90 bpm)"
        );
    }

    /// Issue #22: the Settings **Replay tail** cap bounds the fast-seek window (the look's
    /// own window is 12 frames at the 128² paused scene, `issue_46_fast_seek_bound`).
    #[test]
    fn issue_22_replay_tail_cap_bounds_the_fast_seek_window() {
        let old_graph = test_graph_n("text", "HI", 1600.0);
        let new_graph = test_graph_n("text", "HI!", 1600.0);
        let mut q = req(old_graph);
        q.resolution = 128;
        q.samples = 1600;
        q.frame = 20;
        q.exposure = Some(3.6);
        q.preview = true;
        q.preview_resolution = None;
        let mut editing = editing_with(&q, true);
        editing.graph = new_graph;

        let run = |tail: Option<u32>| -> u64 {
            let mut e = Engine::new();
            if let Some(frames) = tail {
                e.set_seek_tail(frames);
            }
            let mut qp = q.clone();
            for k in 0..20u64 {
                qp.frame = k;
                let _ = e.render(&qp).unwrap();
            }
            let _ = e.render(&editing).unwrap();
            e.seek_frames()
        };
        assert_eq!(run(None), 12, "the default cap keeps the #46 window");
        assert_eq!(run(Some(4)), 4, "a 4-frame cap replays at most 4 frames");
        assert_eq!(
            run(Some(48)),
            12,
            "a higher cap never lengthens a short window"
        );
        assert_eq!(run(Some(0)), 1, "0 is clamped to the one-frame minimum");
    }

    /// #30: bpm + trigger-map (and cue-length) edits survive a save → file → reload round
    /// trip, and an invalid edit never overwrites the file.
    #[test]
    fn issue_30_save_reload_round_trips() {
        let mut e = Engine::new();
        e.project_open(showcase_path().to_str().unwrap())
            .expect("the showcase opens");

        let triggers = vec![
            Trigger::new(TriggerOn::Note(36), TriggerAction::Next),
            Trigger::new(TriggerOn::Cc(40), TriggerAction::Goto(CueRef::Index(2))),
            Trigger::new(
                TriggerOn::Note(37),
                TriggerAction::Goto(CueRef::Name("crystal".into())),
            ),
            Trigger::new(TriggerOn::Cc(41), TriggerAction::Hold),
            Trigger::new(TriggerOn::Note(38), TriggerAction::Resume),
        ];
        let edits = ProjectEdits {
            bpm: Some(96.5),
            looping: Some(false),
            cue_length_beats: Some(vec![4.0, 8.0, 8.0, 8.0, 8.0, 6.0, 8.0, 8.0, 8.0]),
            triggers: Some(triggers.clone()),
            ops: Vec::new(),
        };
        let path =
            std::env::temp_dir().join(format!("owb-gui-test-project-{}.owb", std::process::id()));
        let saved = e
            .project_save(path.to_str().unwrap(), &edits)
            .expect("the edits save");
        assert_eq!(saved.bpm, 96.5);
        assert!(!saved.looping);
        assert_eq!(saved.cues[5].length_beats, 6.0, "cue 5 re-timed");
        assert_eq!(saved.total_beats, 66.0, "68 minus the two beats cue 5 lost");
        assert_eq!(
            saved.triggers, triggers,
            "the trigger map is what was saved"
        );
        assert_eq!(saved.path, path.to_str().unwrap());

        // The file is a `.owb` document that round-trips through the public API, and
        // re-serialising it is stable (no drift on the next save).
        let text = fs::read_to_string(&path).expect("the saved file is readable");
        assert!(
            text.contains("\"format\": \"owb.project/1\""),
            "the saved file keeps its format tag"
        );
        let parsed = parse_project(&text).expect("the saved file parses");
        assert_eq!(parsed.bpm, 96.5);
        assert_eq!(parsed.triggers, triggers);
        assert_eq!(parsed.cues[5].length_beats, 6.0);
        assert_eq!(
            to_project_json(&parsed).expect("it serialises again"),
            text,
            "a save is idempotent"
        );

        // A fresh engine reloads the document from disk, field for field.
        let mut fresh = Engine::new();
        let reloaded = fresh
            .project_open(path.to_str().unwrap())
            .expect("the saved file opens");
        assert_eq!(reloaded.bpm, saved.bpm);
        assert_eq!(reloaded.looping, saved.looping);
        assert_eq!(reloaded.total_beats, saved.total_beats);
        assert_eq!(reloaded.samples_per_frame, saved.samples_per_frame);
        assert_eq!(reloaded.triggers, saved.triggers);
        for (a, b) in reloaded.cues.iter().zip(&saved.cues) {
            assert_eq!(a.oscillation, b.oscillation);
            assert_eq!(a.start_beat, b.start_beat);
            assert_eq!(a.length_beats, b.length_beats);
            assert_eq!(a.transition_kind, b.transition_kind);
            assert_eq!(a.transition_beats, b.transition_beats);
            assert_eq!(a.transition_ease, b.transition_ease);
        }

        // An edit the document's own validation rejects is refused, and the file keeps
        // the last good contents (`to_project_json` validates before anything is written).
        let before = fs::read_to_string(&path).expect("still readable");
        let bad = ProjectEdits {
            bpm: Some(400.0),
            ..Default::default()
        };
        let err = fresh
            .project_save(path.to_str().unwrap(), &bad)
            .expect_err("bpm 400 is outside 20..=300");
        assert!(err.contains("bpm"), "unexpected error: {err}");
        assert_eq!(
            fs::read_to_string(&path).expect("still readable"),
            before,
            "a refused edit must not touch the file"
        );
        let _ = fs::remove_file(&path);
    }

    /// The cue-field ops: every `ProjectEdits::ops` variant round-trips a temp `.owb`
    /// through one atomic write + re-open, and `ProjectDoc` carries the new fields.
    #[test]
    fn project_save_cue_and_scene_ops_round_trip() {
        let path = scratch_showcase("test-ops");
        let mut e = Engine::new();
        let doc = e.project_open(path.to_str().unwrap()).expect("the showcase opens");
        assert_eq!(doc.cues.len(), 9);
        assert!(doc.scenes.is_empty());
        assert_eq!(doc.cues[0].scene, None);
        assert_eq!(doc.cues[0].resolved_oscillation, doc.cues[0].oscillation);
        assert_eq!(doc.cues[0].transition_stored_beats, doc.cues[0].transition_beats);

        // CueAdd: a crystal cue after cue 1 (start 12), 6 beats, morph 2 in_out; the flat
        // fields in the same save still apply.
        let saved = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    bpm: Some(100.0),
                    looping: Some(false),
                    ops: vec![ProjectEdit::CueAdd {
                        after: Some(1),
                        oscillation: "crystal".into(),
                        scene: None,
                        length_beats: 6.0,
                        transition: Some(TransitionEdit {
                            kind: Some("morph".into()),
                            beats: Some(2.0),
                            ease: Some("in_out".into()),
                        }),
                    }],
                    ..Default::default()
                },
            )
            .expect("CueAdd saves");
        assert_eq!(saved.bpm, 100.0, "old field in the same save");
        assert!(!saved.looping, "old field in the same save");
        assert_eq!(saved.cues.len(), 10);
        assert_eq!(saved.total_beats, 74.0);
        let added = &saved.cues[2];
        assert_eq!(added.oscillation, "crystal");
        assert_eq!(added.scene, None);
        assert_eq!(added.resolved_oscillation, "crystal");
        assert_eq!(added.start_beat, 12.0);
        assert_eq!(added.length_beats, 6.0);
        assert_eq!(added.end_beat, 18.0);
        assert_eq!(added.transition_kind, "morph");
        assert_eq!(added.transition_beats, 2.0);
        assert_eq!(added.transition_stored_beats, 2.0);
        assert_eq!(added.transition_ease, "in_out");
        assert_eq!(saved.cues[3].start_beat, 18.0, "later cues re-flow");

        // CueLength.
        let saved = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![ProjectEdit::CueLength { index: 2, beats: 7.5 }],
                    ..Default::default()
                },
            )
            .expect("CueLength saves");
        assert_eq!(saved.cues[2].length_beats, 7.5);
        assert_eq!(saved.cues[2].end_beat, 19.5);
        assert_eq!(saved.cues[3].start_beat, 19.5);
        assert_eq!(saved.total_beats, 75.5);

        // CueTransition: a cut spans 0 beats while keeping its stored beats.
        let saved = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![ProjectEdit::CueTransition {
                        index: 2,
                        kind: "cut".into(),
                        beats: 1.0,
                        ease: "linear".into(),
                    }],
                    ..Default::default()
                },
            )
            .expect("CueTransition saves");
        assert_eq!(saved.cues[2].transition_kind, "cut");
        assert_eq!(saved.cues[2].transition_beats, 0.0);
        assert_eq!(saved.cues[2].transition_stored_beats, 1.0);
        assert_eq!(saved.cues[2].transition_ease, "linear");

        // SceneEnsure + SceneParam + SceneLook + SceneMotion + CueScene + CueOscillation(""):
        // a scene-only cue resolves its oscillation, look and motion through the scene.
        let saved = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![
                        ProjectEdit::SceneEnsure {
                            name: "solo-crystal".into(),
                            oscillation: Some("crystal".into()),
                        },
                        ProjectEdit::SceneParam {
                            name: "solo-crystal".into(),
                            id: "fit.margin".into(),
                            value: 0.25,
                        },
                        ProjectEdit::SceneLook {
                            name: "solo-crystal".into(),
                            look: Some(LookEdit {
                                exposure: Some(4.5),
                                bloom: Some(0.4),
                                ..Default::default()
                            }),
                        },
                        ProjectEdit::SceneMotion {
                            name: "solo-crystal".into(),
                            motion: Some(MotionEdit {
                                mode: Some("spin".into()),
                                period_beats: Some(6.0),
                                ..Default::default()
                            }),
                        },
                        ProjectEdit::CueScene {
                            index: 2,
                            scene: Some("solo-crystal".into()),
                        },
                        ProjectEdit::CueOscillation {
                            index: 2,
                            oscillation: String::new(),
                        },
                    ],
                    ..Default::default()
                },
            )
            .expect("scene ops save");
        assert_eq!(saved.scenes.len(), 1);
        let scene = &saved.scenes[0];
        assert_eq!(scene.name, "solo-crystal");
        assert_eq!(scene.oscillation.as_deref(), Some("crystal"));
        assert_eq!(scene.params.get("fit.margin"), Some(&0.25));
        let crystal = saved
            .oscillations
            .iter()
            .find(|osc| osc.name == "crystal")
            .expect("crystal is embedded");
        let look = scene.look.expect("scene look is carried");
        assert_eq!(look.exposure, 4.5);
        assert_eq!(look.bloom, 0.4);
        assert_eq!(look.halo, crystal.halo, "unpatched field seeded from the oscillation");
        assert_eq!(look.slow_frac, crystal.slow_frac);
        assert_eq!(look.slow_tau_ms, crystal.slow_tau_ms);
        let motion = scene.motion.clone().expect("scene motion is carried");
        assert_eq!(motion.preset, "spin_z", "legacy `spin` maps to the spin_z bundle");
        assert_eq!(motion.mode, "spin", "the legacy four-mode spelling is kept");
        assert_eq!(motion.period_beats, 6.0);
        assert_eq!(motion.amp, crystal.motion_amp, "unpatched field seeded from the oscillation");
        assert_eq!(motion.phase, crystal.motion_phase);
        assert_eq!(saved.cues[2].oscillation, "");
        assert_eq!(saved.cues[2].scene.as_deref(), Some("solo-crystal"));
        assert_eq!(saved.cues[2].resolved_oscillation, "crystal");
        assert_eq!(saved.cues[2].profile, crystal.profile);
        // A scene-only cue renders through the scene's oscillation (not "" unknown).
        e.project_frame_raw(&project_req(12.0))
            .expect("the scene cue renders");

        // Partial patches keep the other fields.
        let saved = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![
                        ProjectEdit::SceneLook {
                            name: "solo-crystal".into(),
                            look: Some(LookEdit {
                                halo: Some(0.12),
                                ..Default::default()
                            }),
                        },
                        ProjectEdit::SceneMotion {
                            name: "solo-crystal".into(),
                            motion: Some(MotionEdit {
                                amp: Some(0.25),
                                ..Default::default()
                            }),
                        },
                    ],
                    ..Default::default()
                },
            )
            .expect("partial patches save");
        let look = saved.scenes[0].look.expect("look");
        assert_eq!(look.exposure, 4.5, "unpatched exposure kept");
        assert_eq!(look.bloom, 0.4);
        assert_eq!(look.halo, 0.12);
        let motion = saved.scenes[0].motion.clone().expect("motion");
        assert_eq!(motion.preset, "spin_z", "unpatched preset kept");
        assert_eq!(motion.mode, "spin", "unpatched mode kept");
        assert_eq!(motion.period_beats, 6.0);
        assert_eq!(motion.amp, 0.25);

        // SceneRemove is refused while the cue references the scene, and writes nothing.
        let before = fs::read(&path).expect("the file is readable");
        let err = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![ProjectEdit::SceneRemove {
                        name: "solo-crystal".into(),
                    }],
                    ..Default::default()
                },
            )
            .expect_err("a referenced scene cannot be removed");
        assert!(err.contains("uses it"), "unexpected error: {err}");
        assert_eq!(fs::read(&path).expect("still readable"), before);

        // A cue left with neither an oscillation nor a scene is refused too.
        let err = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![ProjectEdit::CueScene {
                        index: 2,
                        scene: None,
                    }],
                    ..Default::default()
                },
            )
            .expect_err("a cue with no oscillation and no scene is invalid");
        assert!(err.contains("no oscillation"), "unexpected error: {err}");
        assert_eq!(fs::read(&path).expect("still readable"), before);

        // Give the cue its own oscillation back, clear the scene, remove it, reorder and
        // drop the added cue.
        let saved = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![
                        ProjectEdit::CueOscillation {
                            index: 2,
                            oscillation: "blueprint".into(),
                        },
                        ProjectEdit::CueScene {
                            index: 2,
                            scene: None,
                        },
                        ProjectEdit::SceneRemove {
                            name: "solo-crystal".into(),
                        },
                    ],
                    ..Default::default()
                },
            )
            .expect("clear and remove the scene");
        assert!(saved.scenes.is_empty());
        assert_eq!(saved.cues[2].oscillation, "blueprint");
        assert_eq!(saved.cues[2].scene, None);

        let saved = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![ProjectEdit::CueMove { from: 2, to: 0 }],
                    ..Default::default()
                },
            )
            .expect("CueMove saves");
        assert_eq!(saved.cues[0].oscillation, "blueprint");
        assert_eq!(saved.cues[0].start_beat, 0.0);
        assert_eq!(saved.cues[1].oscillation, "boot-title");
        assert_eq!(saved.cues[1].start_beat, 7.5);

        let saved = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![ProjectEdit::CueRemove { index: 0 }],
                    ..Default::default()
                },
            )
            .expect("CueRemove saves");
        assert_eq!(saved.cues.len(), 9);
        assert_eq!(saved.cues[0].oscillation, "boot-title");
        assert_eq!(saved.cues[0].start_beat, 0.0);
        assert_eq!(saved.total_beats, 68.0);
        assert_eq!(saved.bpm, 100.0);
        assert!(!saved.looping);

        // A fresh engine opens exactly what the reply reported.
        let reopened = Engine::new()
            .project_open(path.to_str().unwrap())
            .expect("the saved file re-opens");
        assert_eq!(reopened.cues.len(), 9);
        assert_eq!(reopened.total_beats, 68.0);
        assert_eq!(reopened.cues[0].oscillation, "boot-title");
        assert!(reopened.scenes.is_empty());
        let _ = fs::remove_file(&path);
    }

    /// A rejected op (or a later op of a batch) leaves the file byte-identical and the
    /// previously open document in memory.
    #[test]
    fn project_save_invalid_ops_write_nothing() {
        let path = scratch_showcase("test-badops");
        let mut e = Engine::new();
        let doc = e.project_open(path.to_str().unwrap()).expect("the showcase opens");
        let opened = fs::read_to_string(&path).expect("readable");
        let _ = doc;

        // One valid op then one invalid: the batch is atomic and no byte is written.
        let err = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![
                        ProjectEdit::CueLength { index: 0, beats: 5.0 },
                        ProjectEdit::CueLength { index: 0, beats: -1.0 },
                    ],
                    ..Default::default()
                },
            )
            .expect_err("a non-positive cue length is invalid");
        assert!(err.contains("length_beats"), "unexpected error: {err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), opened, "no byte written");
        let after = e.project_open(path.to_str().unwrap()).expect("re-open");
        assert_eq!(after.cues[0].length_beats, 4.0, "the old document is intact");
        assert_eq!(after.total_beats, 68.0);

        // Unknown transition kind.
        let err = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![ProjectEdit::CueTransition {
                        index: 0,
                        kind: "wipe".into(),
                        beats: 1.0,
                        ease: "linear".into(),
                    }],
                    ..Default::default()
                },
            )
            .expect_err("an unknown transition kind is invalid");
        assert!(err.contains("unknown transition kind"), "unexpected error: {err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), opened);

        // Transition beats beyond the cue's length.
        let err = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![ProjectEdit::CueTransition {
                        index: 0,
                        kind: "blend".into(),
                        beats: 99.0,
                        ease: "in".into(),
                    }],
                    ..Default::default()
                },
            )
            .expect_err("beats beyond length_beats are invalid");
        assert!(err.contains("exceed length_beats"), "unexpected error: {err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), opened);

        // A batch that creates a scene and then names an unknown registry id writes nothing.
        let err = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![
                        ProjectEdit::SceneEnsure {
                            name: "bad-scene".into(),
                            oscillation: Some("boot-title".into()),
                        },
                        ProjectEdit::SceneParam {
                            name: "bad-scene".into(),
                            id: "fit.no_such_param".into(),
                            value: 0.2,
                        },
                    ],
                    ..Default::default()
                },
            )
            .expect_err("an unknown registry id is invalid");
        assert!(err.contains("fit.no_such_param"), "unexpected error: {err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), opened, "no byte written");
        let after = e.project_open(path.to_str().unwrap()).expect("re-open");
        assert!(after.scenes.is_empty(), "the scene was not created");

        // The in-memory project still renders the untouched showcase.
        assert!(e.project_frame_raw(&project_req(0.5)).is_ok());
        let _ = fs::remove_file(&path);
    }

    /// `ProjectDoc` carries the cue/scene fields and the embedded mixer block; the scene
    /// look patches its oscillation's look, and the frame renders through the scene.
    #[test]
    fn project_doc_carries_scene_cue_and_mix_fields() {
        let path = scratch_showcase("test-doc");
        let text = fs::read_to_string(showcase_path()).expect("the showcase is readable");
        let mut project = parse_project(&text).expect("the showcase parses");
        project.oscillations[0].mix = Some(OscMix {
            source: owb_project::MixSource::File,
            path: Some("bed.wav".into()),
            device: None,
            law: owb_project::MixLaw::Smooth,
            gain_a: 0.0,
            gain_b: -1.9,
            xfade: 0.25,
            mute: true,
        });
        fs::write(&path, to_project_json(&project).unwrap()).expect("write the fixture");
        let mut e = Engine::new();
        let doc = e.project_open(path.to_str().unwrap()).expect("the fixture opens");
        let mix = doc.oscillations[0].mix.as_ref().expect("the mix block is carried");
        assert_eq!(mix.source, "file");
        assert_eq!(mix.path.as_deref(), Some("bed.wav"));
        assert_eq!(mix.device, None);
        assert_eq!(mix.law, "smooth");
        assert_eq!(mix.gain_a, 0.0);
        assert_eq!(mix.gain_b, -1.9);
        assert_eq!(mix.xfade, 0.25);
        assert!(mix.mute);
        assert_eq!(doc.oscillations[0].name, "boot-title");

        let saved = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![
                        ProjectEdit::SceneEnsure {
                            name: "intro-scene".into(),
                            oscillation: Some("boot-title".into()),
                        },
                        ProjectEdit::SceneParam {
                            name: "intro-scene".into(),
                            id: "fit.margin".into(),
                            value: 0.2,
                        },
                        ProjectEdit::SceneLook {
                            name: "intro-scene".into(),
                            look: Some(LookEdit {
                                exposure: Some(4.2),
                                halo: Some(0.1),
                                slow_frac: Some(0.06),
                                ..Default::default()
                            }),
                        },
                        ProjectEdit::SceneMotion {
                            name: "intro-scene".into(),
                            motion: Some(MotionEdit {
                                mode: Some("sway".into()),
                                period_beats: Some(3.0),
                                amp: Some(0.3),
                                phase: Some(0.25),
                                ..Default::default()
                            }),
                        },
                        ProjectEdit::CueScene {
                            index: 0,
                            scene: Some("intro-scene".into()),
                        },
                        ProjectEdit::CueOscillation {
                            index: 0,
                            oscillation: String::new(),
                        },
                    ],
                    ..Default::default()
                },
            )
            .expect("scene edits save");
        let cue = &saved.cues[0];
        assert_eq!(cue.oscillation, "");
        assert_eq!(cue.scene.as_deref(), Some("intro-scene"));
        assert_eq!(cue.resolved_oscillation, "boot-title");
        assert_eq!(cue.profile, doc.oscillations[0].profile);
        let scene = &saved.scenes[0];
        assert_eq!(scene.name, "intro-scene");
        assert_eq!(scene.oscillation.as_deref(), Some("boot-title"));
        assert_eq!(scene.params.get("fit.margin"), Some(&0.2));
        let look = scene.look.expect("look");
        assert_eq!(look.exposure, 4.2);
        assert_eq!(look.halo, 0.1);
        assert_eq!(look.slow_frac, 0.06);
        assert_eq!(look.slow_tau_ms, doc.oscillations[0].slow_tau_ms);
        assert_eq!(look.bloom, doc.oscillations[0].bloom);
        let motion = scene.motion.clone().expect("motion");
        assert_eq!(motion.preset, "sway");
        assert_eq!(motion.mode, "sway");
        assert_eq!(motion.period_beats, 3.0);
        assert_eq!(motion.amp, 0.3);
        assert_eq!(motion.phase, 0.25);
        e.project_frame_raw(&project_req(0.5))
            .expect("the scene-only cue renders its frame");
        let _ = fs::remove_file(&path);
    }

    /// The `project_save` wire shape: camelCase op names, `lengthBeats`, camelCase look
    /// and motion patch fields, and explicit nulls clearing look/motion.
    #[test]
    fn project_edits_parse_camel_case_ops() {
        let edits: ProjectEdits = serde_json::from_str(
            r#"{
                "bpm": 110.0,
                "ops": [
                    {"op":"cueAdd","after":1,"oscillation":"crystal","lengthBeats":4.0,
                     "transition":{"kind":"blend","beats":2.0,"ease":"in"}},
                    {"op":"cueLength","index":2,"beats":6.0},
                    {"op":"cueTransition","index":2,"kind":"morph","beats":3.0,"ease":"in_out"},
                    {"op":"cueMove","from":2,"to":0},
                    {"op":"cueRemove","index":0},
                    {"op":"cueOscillation","index":0,"oscillation":"badge"},
                    {"op":"cueScene","index":0,"scene":"s"},
                    {"op":"sceneEnsure","name":"s","oscillation":"badge"},
                    {"op":"sceneParam","name":"s","id":"fit.margin","value":0.2},
                    {"op":"sceneLook","name":"s","look":{"exposure":4.0,"slowFrac":0.05,"slowTauMs":40.0}},
                    {"op":"sceneMotion","name":"s","motion":{"mode":"sway","periodBeats":4.0}},
                    {"op":"sceneLook","name":"s","look":null},
                    {"op":"sceneMotion","name":"s","motion":null},
                    {"op":"sceneRemove","name":"s"}
                ]
            }"#,
        )
        .expect("camelCase edits parse");
        assert_eq!(edits.bpm, Some(110.0));
        assert_eq!(edits.ops.len(), 14);
        match &edits.ops[0] {
            ProjectEdit::CueAdd {
                after: Some(1),
                oscillation,
                length_beats,
                transition: Some(transition),
                ..
            } => {
                assert_eq!(oscillation, "crystal");
                assert_eq!(*length_beats, 4.0);
                assert_eq!(transition.kind.as_deref(), Some("blend"));
                assert_eq!(transition.beats, Some(2.0));
                assert_eq!(transition.ease.as_deref(), Some("in"));
            }
            other => panic!("unexpected first op: {other:?}"),
        }
        match &edits.ops[9] {
            ProjectEdit::SceneLook {
                name,
                look: Some(look),
            } => {
                assert_eq!(name, "s");
                assert_eq!(look.exposure, Some(4.0));
                assert_eq!(look.slow_frac, Some(0.05));
                assert_eq!(look.slow_tau_ms, Some(40.0));
            }
            other => panic!("unexpected sceneLook op: {other:?}"),
        }
        match &edits.ops[10] {
            ProjectEdit::SceneMotion {
                motion: Some(motion),
                ..
            } => {
                assert_eq!(motion.mode.as_deref(), Some("sway"));
                assert_eq!(motion.period_beats, Some(4.0));
            }
            other => panic!("unexpected sceneMotion op: {other:?}"),
        }
        assert!(matches!(
            &edits.ops[11],
            ProjectEdit::SceneLook { look: None, .. }
        ));
        assert!(matches!(
            &edits.ops[12],
            ProjectEdit::SceneMotion { motion: None, .. }
        ));
        assert!(matches!(&edits.ops[13], ProjectEdit::SceneRemove { .. }));
    }

    /// The SEQ `+ OSC` / `IMPORT .osc` op: `oscAdd` puts a new oscillation into the
    /// document and a cue in the same save can already name it. The wire shape is the
    /// `.osc` body `osc_open` returns; a duplicate name or a graph that does not compile
    /// is refused and the file is left as it was.
    #[test]
    fn project_save_osc_add_op_adds_an_oscillation_and_a_cue_plays_it() {
        let path = scratch_showcase("test-oscadd");
        let mut e = Engine::new();
        let doc = e
            .project_open(path.to_str().unwrap())
            .expect("the showcase opens");
        let before_count = doc.oscillations.len();
        // The Rack's `buildOscillation` sends a `.osc` body: clone the first embedded
        // oscillation (a graph known to compile) under a free name.
        let mut fresh = e
            .project()
            .expect("open project")
            .oscillations[0]
            .clone();
        fresh.name = "fresh-osc".into();
        let last = doc.cues.len() - 1;
        let saved = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![
                        ProjectEdit::OscAdd {
                            oscillation: fresh.clone(),
                        },
                        ProjectEdit::CueAdd {
                            after: Some(last),
                            oscillation: "fresh-osc".into(),
                            scene: None,
                            length_beats: 4.0,
                            transition: None,
                        },
                    ],
                    ..Default::default()
                },
            )
            .expect("oscAdd + cueAdd saves");
        assert_eq!(saved.oscillations.len(), before_count + 1);
        let added = saved.oscillations.last().expect("the new oscillation");
        assert_eq!(added.name, "fresh-osc");
        assert_eq!(added.profile, doc.oscillations[0].profile);
        assert_eq!(saved.cues.len(), doc.cues.len() + 1);
        let cue = saved.cues.last().expect("the new cue");
        assert_eq!(cue.oscillation, "fresh-osc");
        assert_eq!(cue.resolved_oscillation, "fresh-osc");
        // The new cue draws through the same path as any other beat.
        let beat = saved.total_beats - 1.0;
        e.project_frame_raw(&project_req(beat))
            .expect("the cue playing the added oscillation renders");

        // A duplicate name is refused naming the oscillation; the file is untouched.
        let before = fs::read_to_string(&path).expect("read the saved document");
        let err = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![ProjectEdit::OscAdd { oscillation: fresh }],
                    ..Default::default()
                },
            )
            .expect_err("a duplicate oscillation name is refused");
        assert!(
            err.contains("fresh-osc") && err.contains("already has"),
            "unexpected error: {err}"
        );
        assert_eq!(
            fs::read_to_string(&path).expect("still readable"),
            before,
            "a refused oscAdd must not touch the file"
        );

        // A graph that does not compile (no scan sink) is refused before the write.
        let mut bad = e
            .project()
            .expect("open project")
            .oscillations[0]
            .clone();
        bad.name = "bad-osc".into();
        bad.graph = Graph::new();
        let err = e
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![ProjectEdit::OscAdd { oscillation: bad }],
                    ..Default::default()
                },
            )
            .expect_err("an uncompilable graph is refused");
        assert!(err.contains("bad-osc"), "unexpected error: {err}");
        assert_eq!(
            fs::read_to_string(&path).expect("still readable"),
            before,
            "a refused oscAdd must not touch the file"
        );

        // The wire shape: camelCase op tag, the `.osc` body as the `oscillation` field.
        let edits: ProjectEdits = serde_json::from_str(
            r#"{"ops":[{"op":"oscAdd","oscillation":{"name":"n","profile":"ideal-dc","graph":{"nodes":[],"edges":[]}}}]}"#,
        )
        .expect("oscAdd parses");
        assert!(
            matches!(&edits.ops[0], ProjectEdit::OscAdd { oscillation } if oscillation.name == "n"),
            "unexpected op: {:?}",
            edits.ops[0]
        );
        let _ = fs::remove_file(&path);
    }

    /// The SEQ default document (`project_new`): an untitled empty project — no cues, no
    /// oscillations, `path` empty — so the cue field is live before any `.owb` exists.
    /// Its first edit (`oscAdd` + `cueAdd`, the `+ OSC` / `IMPORT .osc` batch) lands in
    /// memory on the empty path, the cue plays, and SAVE to a picked path writes the
    /// first `.owb`. An empty project still cannot be written.
    #[test]
    fn project_new_is_an_empty_draft_that_takes_its_first_cue_and_saves() {
        use owb_project::osc::Oscillation;

        let mut e = Engine::new();
        let doc = e.project_new().expect("the default untitled document");
        assert_eq!(doc.path, "");
        assert_eq!(doc.name, "untitled");
        assert!(doc.cues.is_empty(), "a new draft has no cue");
        assert!(doc.oscillations.is_empty(), "a new draft has no oscillation");
        assert_eq!(doc.total_beats, 0.0);
        assert_eq!(doc.bpm, 120.0);
        // An edit that leaves no cue lands in memory (there is no file to write), so
        // the deck's bpm/loop rows work on the empty document too.
        let draft = e
            .project_save(
                "",
                &ProjectEdits {
                    bpm: Some(130.0),
                    ..Default::default()
                },
            )
            .expect("an unsaved draft saves in memory");
        assert_eq!(draft.path, "");
        assert_eq!(draft.bpm, 130.0);
        assert!(draft.cues.is_empty());
        // An empty project is never written: SAVE requires at least one cue.
        let dir = std::env::temp_dir().join(format!("owb-gui-draft-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let target = dir.join("untitled.owb");
        let err = e
            .project_save(target.to_str().unwrap(), &ProjectEdits::default())
            .expect_err("an empty project cannot be saved to a file");
        assert!(err.contains("no cues"), "unexpected error: {err}");
        assert!(!target.exists(), "a refused save writes no file");

        // `+ OSC`: the oscillation and the cue that plays it in one batch, on the empty
        // path (what `IMPORT .osc` sends too). `after: null` appends to the empty list.
        let osc = Oscillation::new(
            "osc",
            Graph::from_json(&test_graph("text", "HI")).expect("the graph parses"),
        );
        let filled = e
            .project_save(
                "",
                &ProjectEdits {
                    ops: vec![
                        ProjectEdit::OscAdd {
                            oscillation: osc.clone(),
                        },
                        ProjectEdit::CueAdd {
                            after: None,
                            oscillation: "osc".into(),
                            scene: None,
                            length_beats: 4.0,
                            transition: None,
                        },
                    ],
                    ..Default::default()
                },
            )
            .expect("oscAdd + cueAdd on the draft");
        assert_eq!(filled.path, "", "still unsaved");
        assert_eq!(filled.oscillations.len(), 1);
        assert_eq!(filled.cues.len(), 1);
        assert_eq!(filled.total_beats, 4.0);
        assert_eq!(filled.cues[0].resolved_oscillation, "osc");
        // The draft's cue renders through the editor's frame path.
        e.project_frame_raw(&project_req(1.0))
            .expect("the draft's first cue renders");

        // SAVE: the picked path writes the first `.owb` and the session adopts it.
        let saved = e
            .project_save(
                target.to_str().unwrap(),
                &ProjectEdits {
                    bpm: Some(130.0),
                    cue_length_beats: Some(vec![4.0]),
                    ..Default::default()
                },
            )
            .expect("SAVE writes the first .owb");
        assert_eq!(saved.path, target.to_str().unwrap());
        assert_eq!(saved.bpm, 130.0);
        assert_eq!(saved.cues.len(), 1);
        let reopened = e
            .project_open(target.to_str().unwrap())
            .expect("the written .owb re-opens");
        assert_eq!(reopened.oscillations.len(), 1);
        assert_eq!(reopened.cues.len(), 1);
        // `project_open` replaces a draft: the open document is now the file.
        let doc2 = e.project_open(target.to_str().unwrap()).expect("re-open");
        assert_eq!(doc2.path, target.to_str().unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    /// SEQ → Rack → SEQ: a Rack-built graph reads back into the registry values it was
    /// built from (`graph_read_params` — the inverse of `rack_graph`), and the `oscSet`
    /// op replaces the project's oscillation in place so the cue renders the edit.
    #[test]
    fn graph_read_params_inverts_rack_graph_and_osc_set_replaces_in_place() {
        let e = Engine::new();
        let mut values: std::collections::BTreeMap<String, f64> =
            params::default_values().into_iter().collect();
        values.insert("warp.amount".into(), 0.42);
        values.insert("fit.margin".into(), 0.17);
        values.insert("hatch.angle_deg".into(), 33.0); // the Rack chain has no hatch node
        let req = owb_project::rack::RackRequest {
            source: owb_project::rack::RackSource::Text {
                text: "OWB".into(),
                height: 1.0,
            },
            values: values.clone(),
            frame: 0,
            samples: 1600,
            fs: 96000.0,
            bpm: 120.0,
            mix: None,
            tap_modulators: Vec::new(),
            motion_tracks: None,
        };
        let graph = owb_project::rack::rack_graph(&req).expect("the Rack graph builds");
        let json = graph.to_json_pretty().expect("the graph prints");
        let seed = e.graph_read_params(&json).expect("the graph reads back");
        assert_eq!(seed.source.mode, "text");
        assert_eq!(seed.source.text, "OWB");
        assert!((seed.values["warp.amount"] - 0.42).abs() < 1e-9);
        assert!((seed.values["fit.margin"] - 0.17).abs() < 1e-9);
        assert!((seed.values["scan.samples"] - values["scan.samples"]).abs() < 1e-9);
        assert!(
            !seed.values.contains_key("hatch.angle_deg"),
            "an id with no node in the graph is left out"
        );
        assert_eq!(
            seed.values["warp.kind"], 0.0,
            "the warp node's kind reads back as warp.kind"
        );

        // The write-back (`graph_patch_params`) patches the bound graph in place: the same
        // Rack edit lands in `xform.ty` and the graph is otherwise the document it was.
        let source = owb_project::rack::RackSource::Text {
            text: "OWB".into(),
            height: 1.0,
        };
        let mut patch_values = values.clone();
        patch_values.insert("xform.ty".into(), 0.4);
        let patched = graph_patch_params(json.clone(), source, patch_values)
            .expect("the bound graph patches in place");
        let mut want = graph.clone();
        owb_project::targets::write(&mut want, "xform.ty", 0.4).expect("xform.ty writes");
        assert_eq!(
            Graph::from_json(&patched).expect("the patched graph parses"),
            want,
            "one Rack edit changes one slot and nothing else"
        );

        // `oscSet` on a real document: the oscillation is replaced in place, the cue
        // keeps pointing at it, and the edited graph renders.
        let path = scratch_showcase("osc-set");
        let text = fs::read_to_string(showcase_path()).expect("the showcase is readable");
        let project = parse_project(&text).expect("the showcase parses");
        let mut e2 = Engine::new();
        let before = e2
            .project_open(path.to_str().unwrap())
            .expect("the showcase opens");
        let mut edited = project.oscillations[0].clone();
        let name = edited.name.clone();
        edited.look.exposure = 5.5;
        edited.graph = graph.clone();
        let after = e2
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![ProjectEdit::OscSet {
                        oscillation: edited.clone(),
                    }],
                    ..Default::default()
                },
            )
            .expect("oscSet replaces the oscillation in place");
        assert_eq!(after.oscillations.len(), before.oscillations.len());
        let got = after
            .oscillations
            .iter()
            .find(|o| o.name == name)
            .expect("the oscillation keeps its name");
        assert!((got.exposure - 5.5).abs() < 1e-9);
        assert_eq!(after.cues.len(), before.cues.len());
        assert_eq!(after.cues[0].resolved_oscillation, before.cues[0].resolved_oscillation);
        e2.project_frame_raw(&project_req(1.0))
            .expect("the edited oscillation renders");

        // An unknown name is refused and the file stays as it was.
        let mut ghost = edited.clone();
        ghost.name = "ghost".into();
        let err = e2
            .project_save(
                path.to_str().unwrap(),
                &ProjectEdits {
                    ops: vec![ProjectEdit::OscSet { oscillation: ghost }],
                    ..Default::default()
                },
            )
            .expect_err("oscSet refuses a name the project does not hold");
        assert!(err.contains("ghost"), "{err}");
        let reread = e2.project_open(path.to_str().unwrap()).expect("re-open");
        assert_eq!(reread.oscillations.len(), before.oscillations.len());
        let _ = fs::remove_file(&path);
    }

    /// #71: the preview composite (256²) and the pause composite (512²) shared one
    /// `CrtScratch`, and `CrtScratch::prepare` only returns early for the *same* raster — so every
    /// play/pause flip re-sized `lum` + the bloom pair + the /8 trio (~2.3 MB at 512²). One slot
    /// per raster sizes each once and then leaves both counters alone.
    #[test]
    fn issue_71_preview_pause_flip_does_not_resize_the_scratch() {
        let mut e = Engine::new();
        let mut q = req(test_graph("text", "HI"));
        q.resolution = 512;
        q.preview = true;
        q.preview_resolution = Some(128);
        for k in 0..3u64 {
            q.frame = k;
            assert_eq!(e.render(&q).unwrap().width, 128);
        }
        assert_eq!(
            e.crt_scratch_grows(),
            (1, 0),
            "the preview slot must size its planes exactly once"
        );

        // Pause on the frame the previews left the simulator on: the full-raster composite.
        q.preview = false;
        q.preview_resolution = None;
        q.frame = 2;
        let paused = e.render(&q).unwrap();
        assert_eq!(paused.width, 512);
        assert!(
            paused.advance_ms < 1.0,
            "pause replayed frames: {} ms",
            paused.advance_ms
        );
        assert_eq!(
            e.crt_scratch_grows(),
            (1, 1),
            "the pause slot must size its planes exactly once"
        );

        // Three play/pause flips: each raster's slot already holds its planes.
        for i in 0..3u64 {
            q.frame = 3 + i;
            q.preview = true;
            q.preview_resolution = Some(128);
            assert_eq!(e.render(&q).unwrap().width, 128);
            q.preview = false;
            q.preview_resolution = None;
            assert_eq!(e.render(&q).unwrap().width, 512);
        }
        assert_eq!(
            e.crt_scratch_grows(),
            (1, 1),
            "a play/pause flip re-sized the composite planes"
        );
    }

    // ---- the export carries the frame it exports (issue #72) -------------------------------

    /// #72: `Job::SavePng` ran at the head of the worker queue and exported whatever `last_image`
    /// / simulator state existed *then*, so a render already queued ahead of it (playback, a
    /// coalesced edit) exported a later frame than the one on screen. The export now carries the
    /// frame index the client saw and refuses a mismatch instead of writing it.
    #[test]
    fn issue_72_export_refuses_a_later_frame() {
        let mut e = Engine::new();
        let mut q = req(test_graph("text", "HI"));
        q.frame = 3;
        let r = e.render(&q).unwrap();
        assert_eq!(r.frame_index, 3);
        let path =
            std::env::temp_dir().join(format!("owb-gui-test-issue72-{}.png", std::process::id()));
        let _ = fs::remove_file(&path);

        // The legacy call (no expectation) still exports whatever is rendered.
        e.save_last_png(path.to_str().unwrap()).unwrap();
        assert!(path.exists(), "the unpinned export must write");
        let _ = fs::remove_file(&path);

        // Pinned to the frame on screen: the same frame exports.
        e.save_last_png_for(path.to_str().unwrap(), Some(3))
            .unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"\x89PNG");
        let _ = fs::remove_file(&path);

        // A render queued ahead of the export moved the worker to frame 4. The stale export is
        // refused, and — the point of the fix — nothing is written.
        q.frame = 4;
        assert_eq!(e.render(&q).unwrap().frame_index, 4);
        let err = e
            .save_last_png_for(path.to_str().unwrap(), Some(3))
            .expect_err("frame 3 was replaced by frame 4 before the export ran");
        assert!(
            err.contains("frame 3") && err.contains("frame 4"),
            "the refusal must name both frames: {err}"
        );
        assert!(
            !path.exists(),
            "the refused export wrote a file anyway ({})",
            path.display()
        );

        // The frame that *is* on screen exports, so the refusal is a stale-request guard, not a
        // broken export.
        e.save_last_png_for(path.to_str().unwrap(), Some(4))
            .unwrap();
        assert!(path.exists(), "the current frame must still export");
        let _ = fs::remove_file(&path);
    }

    // ---- the render worker survives a panicking job and bounds its waits (issue #73) ------

    /// #73: the worker was `while let Ok(job) = rx.recv()` around a bare `match`, so any panic in
    /// a job body unwound the thread — the in-flight reply closed ("render worker dropped reply"),
    /// every later send failed ("render worker stopped") and rendering stayed dead for the rest of
    /// the process. `on_worker` also waited on `recv()` with no timeout, so a hung job left the
    /// webview's promise pending forever. Both are exercised here through the test-only `Probe`
    /// job (the app's real unit tests run in CI's Windows job; this file cannot build on the GTK
    /// host).
    #[test]
    fn issue_73_worker_survives_a_panicking_job() {
        let handle = EngineHandle::start();
        let graph = test_graph("text", "HI");

        // 0. Open the showcase and set a parameter first, so the recovery can be shown to
        // keep them (issue R5): only the render caches may be dropped.
        let opened = roundtrip(handle.sender().unwrap(), Duration::from_secs(60), |reply| {
            Job::ProjectOpen(live_path(), reply)
        })
        .expect("the worker must answer project_open")
        .expect("the showcase opens on the worker");
        assert_eq!(opened.cues.len(), 9);
        let clamped = roundtrip(handle.sender().unwrap(), Duration::from_secs(30), |reply| {
            Job::SetParam {
                id: "fit.margin".into(),
                value: 0.3,
                reply,
            }
        })
        .expect("the worker must answer set_param")
        .expect("fit.margin accepts 0.3");
        assert_eq!(clamped, 0.3);

        // 1. A panic inside the job body comes back as an error reply.
        let err = roundtrip(handle.sender().unwrap(), Duration::from_secs(30), |reply| {
            Job::Probe {
                panic: true,
                sleep_ms: 0,
                reply,
            }
        })
        .expect("the worker must answer the panicking job")
        .expect_err("a panicking job must be reported as an error");
        assert!(
            err.contains("panicked") && err.contains("recovered"),
            "unexpected panic error: {err}"
        );

        // 1b. The open project and the parameter store are still there (issue R5): the
        // recovery rebuilt the render caches, not the engine.
        let params = roundtrip(handle.sender().unwrap(), Duration::from_secs(30), |reply| {
            Job::GetParams(reply)
        })
        .expect("the worker must answer get_params after a panic")
        .expect("get_params succeeds after a recovery");
        assert_eq!(
            params.get("fit.margin"),
            Some(&0.3),
            "a set_param value must survive a recovered panic"
        );
        let payload = roundtrip(handle.sender().unwrap(), Duration::from_secs(60), |reply| {
            Job::ProjectRender(project_req(0.5), reply)
        })
        .expect("the worker must answer project_render after a panic")
        .expect("the open project must still render after a recovered panic");
        let (meta, pixels) = split_raw(&payload);
        assert_eq!(meta["cueIndex"], 0u64);
        assert_eq!(pixels.len(), (128 * 128 * 3) as usize);

        // 2. …and the worker still renders afterwards. Before the fix this send failed with
        // "render worker stopped": the thread had unwound with the first panic.
        let out = roundtrip(handle.sender().unwrap(), Duration::from_secs(60), |reply| {
            Job::Render(req(graph.clone()), reply)
        })
        .expect("the worker must still be alive after a panic")
        .expect("the render after a recovered panic must succeed");
        assert_eq!(out.width, 128);
        assert_eq!(out.frame_index, 0);

        // 3. A job that never answers is reported as a timeout, in bounded time.
        let started = Instant::now();
        let err = roundtrip(
            handle.sender().unwrap(),
            Duration::from_millis(50),
            |reply| Job::Probe {
                panic: false,
                sleep_ms: 400,
                reply,
            },
        )
        .expect_err("a job that overruns the timeout must not answer");
        let waited = started.elapsed();
        assert!(
            err.contains("did not answer"),
            "unexpected timeout error: {err}"
        );
        assert!(
            waited < Duration::from_millis(300),
            "the wait was not bounded: {waited:?}"
        );

        // 4. The timed-out job finishes on the worker and the queue drains: the next request
        // still answers (it queues behind the slow job, as documented).
        let out = roundtrip(handle.sender().unwrap(), Duration::from_secs(60), |reply| {
            Job::Render(req(graph), reply)
        })
        .expect("the queue must drain after a timed-out job")
        .expect("the render after a timed-out job must succeed");
        assert_eq!(out.width, 128);
    }

    // ---- the raw path is RGB8-only, and `resolution` is the composite raster (issue #76) ---

    /// #76: `render_raw` answered `RenderRequest { preview: true, look: "oracle" }` with a PNG in
    /// the frame slot and `preview: false` — the payload type changed under a client that asked
    /// for raw. The contract is now enforced by the backend (preview is RGB8-only) instead of by
    /// the frontend remembering to route the oracle look through the JSON command; the oracle PNG
    /// stays available on the non-preview raw path and on `render`, and `resolution` is documented
    /// as the composite raster.
    #[test]
    fn issue_76_render_raw_rejects_preview_oracle() {
        let mut e = Engine::new();
        let mut q = req(test_graph("text", "HI"));
        q.look = "oracle".into();
        q.preview = true;
        q.preview_resolution = Some(96);
        let err = e.render_raw_preview(&q).unwrap_err();
        assert!(
            err.contains("oracle") && err.contains("preview"),
            "the rejection must name the two conflicting fields: {err}"
        );

        // The JSON command still answers the same request — with a PNG, and `preview: false`.
        let r = e.render(&q).unwrap();
        assert_eq!(r.mime, "image/png");
        assert!(!r.preview);
        assert!(!r.rgb);
        assert_eq!(r.width, r.resolution);

        // A non-preview oracle request through the raw path is the documented PNG, declared in
        // the meta header the client parses before touching the frame bytes.
        q.preview = false;
        q.preview_resolution = None;
        let payload = e.render_raw_preview(&q).unwrap();
        let (meta, bytes) = split_raw(&payload);
        assert_eq!(meta["mime"], "image/png");
        assert_eq!(meta["preview"], false);
        assert_eq!(meta["rgb"], false);
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");

        // `resolution` is the composite raster: the preview raster when `preview` is on.
        let mut scope = req(test_graph("text", "HI"));
        scope.resolution = 512;
        scope.preview = true;
        scope.preview_resolution = Some(128);
        let r = e.render(&scope).unwrap();
        assert_eq!(
            (r.resolution, r.sim_resolution, r.width),
            (128, 512, 128),
            "`resolution` must be the composite raster, `simResolution` the beam raster"
        );
    }

    // ---- a project's import paths belong to the document (issue #90) -----------------------

    /// A one-cue project whose source is `import-svg` on `path`, shaped like the showcase's
    /// `badge` cue (the document that showed a blob instead of a badge).
    const IMPORT_PROJECT: &str = r#"{
        "format": "owb.project/1",
        "name": "badge-only",
        "oscillations": [
            { "name": "badge", "graph": {
                "nodes": [
                    {"id": "logo", "kind": "import-svg", "params": [], "text": "IMPORT_PATH"},
                    {"id": "fit", "kind": "fit", "params": [0.08]},
                    {"id": "scan", "kind": "scan", "params": [400]}
                ],
                "edges": [{"from": [0, 0], "to": [1, 0]}, {"from": [1, 0], "to": [2, 0]}] } }
        ],
        "cues": [ { "oscillation": "badge", "length_beats": 4.0, "transition": { "kind": "cut" } } ]
    }"#;

    /// A real SVG: a stroked rect and a path, so the import has geometry to draw.
    const IMPORT_LOGO: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
  <rect x="10" y="10" width="80" height="80" fill="none" stroke="black" stroke-width="2"/>
  <path d="M10 90 L90 10" fill="none" stroke="black"/>
</svg>
"#;

    /// `name` under the system temp dir, created; the caller removes it.
    fn issue_90_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("owb-gui-issue90-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("assets")).expect("create the scratch directory");
        dir
    }

    /// #90: the workbench opened `assets/logo.svg` against whatever directory the app was
    /// launched from, so a project read from anywhere else compiled to empty geometry and
    /// cue 2 drew a blob with no error. The document's own directory is what its paths
    /// mean, and a document whose asset is missing must refuse the frame, naming the node
    /// and the path, instead of presenting a blank beat.
    #[test]
    fn issue_90_project_open_resolves_imports_against_the_document() {
        let dir = issue_90_dir("relative");
        fs::write(dir.join("assets/logo.svg"), IMPORT_LOGO).expect("write the asset");
        // The showcase's convention: a path authored against the project root, here the
        // document sitting in the tree that path names.
        let doc_text = IMPORT_PROJECT.replace("IMPORT_PATH", "tests/data/showcase/assets/logo.svg");
        let doc = dir.join("showcase.owb");
        fs::write(&doc, &doc_text).expect("write the project");
        fs::create_dir_all(dir.join("tests/data/showcase/assets")).expect("create the tree");
        fs::write(dir.join("tests/data/showcase/assets/logo.svg"), IMPORT_LOGO)
            .expect("write the in-tree asset");

        let mut e = Engine::new();
        let doc_info = e
            .project_open(doc.to_str().unwrap())
            .expect("the project opens from its own directory");
        assert_eq!(doc_info.cues.len(), 1);
        let payload = e
            .project_frame_raw(&project_req(1.0))
            .expect("the badge cue renders");
        let (meta, pixels) = split_raw(&payload);
        assert_eq!(meta["cueOscillation"], "badge");
        assert!(
            pixels.iter().any(|&p| p != 0),
            "the imported geometry must reach the frame"
        );

        // Doc-relative (`assets/logo.svg`) is the portable rule and works from anywhere.
        fs::write(
            &doc,
            IMPORT_PROJECT.replace("IMPORT_PATH", "assets/logo.svg"),
        )
        .expect("rewrite the project");
        let mut e = Engine::new();
        e.project_open(doc.to_str().unwrap())
            .expect("the doc-relative project opens");
        assert!(e.project_frame_raw(&project_req(1.0)).is_ok());

        // No asset at all: the document still opens (it is inspectable, and `project_save`
        // writes the paths the author typed), but every frame is refused with the node and
        // the path — which is what lands in the workbench's message bar.
        let broken = issue_90_dir("missing");
        let broken_doc = broken.join("showcase.owb");
        fs::write(
            &broken_doc,
            IMPORT_PROJECT.replace("IMPORT_PATH", "assets/logo.svg"),
        )
        .expect("write the project");
        let mut e = Engine::new();
        e.project_open(broken_doc.to_str().unwrap())
            .expect("a document with a missing asset still opens");
        let err = e
            .project_frame_raw(&project_req(1.0))
            .expect_err("a missing asset must not render a blank beat");
        assert!(err.contains("import node \"logo\""), "{err}");
        assert!(err.contains("assets/logo.svg"), "{err}");
        assert!(err.contains("cannot read"), "{err}");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&broken);
    }

    // ------------------------------------------------- sample ceiling / #74

    /// #74: a graph's scan node could pin `n` up to the spec's 65 536 while the GUI
    /// documents 8192 samples per frame (`docs/gui.md`), so one frame — and every frame of
    /// the replay loop — scanned eight times the budget. The compiled plan is now clamped
    /// at `MAX_SAMPLES`, and a graph already at the ceiling draws the identical frame, so
    /// nothing inside the bound changes by a byte.
    ///
    /// CI-gated: this crate links GTK/WebKit, which the headless Linux wave cannot build;
    /// it runs on the Windows/lab runner (`cd app/src-tauri && cargo test`).
    #[test]
    fn issue_74_scan_n_is_bounded_by_the_documented_ceiling() {
        let mut e = Engine::new();
        let pinned = e
            .render(&req(test_graph_n("text", "HI", 65_536.0)))
            .expect("a graph pinning n = 65536 still renders");
        assert_eq!(pinned.frame_n, 8192, "one frame is bounded by the ceiling");
        assert_eq!(
            pinned.frame_n, MAX_SAMPLES,
            "the ceiling is the shared constant"
        );
        assert_eq!(
            pinned.debug.as_ref().expect("debug samples").xy.len(),
            2 * 8192,
            "one XY pair per sample, no more"
        );

        // Clamping is not a rejection: the graph authored at the ceiling draws that frame.
        let mut at_ceiling = Engine::new();
        let bounded = at_ceiling
            .render(&req(test_graph_n("text", "HI", f64::from(MAX_SAMPLES))))
            .expect("a graph at the ceiling renders");
        assert_eq!(bounded.frame_n, pinned.frame_n);
        assert_eq!(
            bounded.png_base64, pinned.png_base64,
            "the clamped graph draws the frame it would at 8192"
        );

        // A graph inside the ceiling keeps its own n (every showcase cue is n = 0).
        let mut inside = Engine::new();
        let kept = inside
            .render(&req(test_graph_n("text", "HI", 1600.0)))
            .expect("a 1600-sample graph renders");
        assert_eq!(kept.frame_n, 1600, "an in-range n is untouched");
    }

    /// A one-cue project whose frame length is `n` samples: `n = 0` makes the scan node
    /// inherit `settings.resolution` (the budget case), anything else pins the scan node.
    fn issue_74_project(n: f64, resolution: u32) -> String {
        format!(
            r#"{{
                "format": "owb.project/1",
                "name": "ceiling",
                "settings": {{ "resolution": {resolution}, "preview_resolution": 256 }},
                "oscillations": [
                    {{ "name": "a", "graph": {{
                        "nodes": [{{"id": "t", "kind": "text", "params": [], "text": "HI"}},
                                  {{"id": "s", "kind": "scan", "params": [{n}]}}],
                        "edges": [{{"from": [0, 0], "to": [1, 0]}}] }} }}
                ],
                "cues": [ {{ "oscillation": "a", "length_beats": 4.0 }} ]
            }}"#
        )
    }

    /// #74: the project screen's frame length is the document's, not the request's — a
    /// project may pin a cue's scan `n` and its `settings.resolution` far above the GUI's
    /// ceiling, and both used to reach one frame unbounded. `bound_project_samples` clamps
    /// the **compiled** copy only, so `project_save` still writes back what the author
    /// typed while the workbench scans at most `MAX_SAMPLES` per frame.
    ///
    /// CI-gated like the test above.
    #[test]
    fn issue_74_project_frame_budget_is_bounded_by_the_ceiling() {
        let registry = catalog_registry();

        // The scan node's own n, above the ceiling.
        let doc = parse_project(&issue_74_project(65_536.0, 512)).expect("the project parses");
        let mut compiled = doc.clone();
        bound_project_samples(&mut compiled, MAX_SAMPLES);
        assert_eq!(
            compiled.samples_per_frame(&registry).expect("one cue"),
            8192,
            "the pinned scan n is clamped to the ceiling"
        );
        assert_eq!(
            doc.samples_per_frame(&registry).expect("one cue"),
            65_536,
            "the parsed document is left as authored"
        );

        // The budget case: scan n = 0 inherits settings.resolution, which is bounded too.
        let doc = parse_project(&issue_74_project(0.0, 65_536)).expect("the project parses");
        let mut compiled = doc.clone();
        assert_eq!(
            doc.samples_per_frame(&registry).expect("one cue"),
            65_536,
            "the authored budget is what the file says"
        );
        bound_project_samples(&mut compiled, MAX_SAMPLES);
        assert_eq!(compiled.settings.resolution, MAX_SAMPLES);
        assert_eq!(
            compiled.samples_per_frame(&registry).expect("one cue"),
            8192,
            "the inherited budget is clamped to the ceiling"
        );

        // A showcase-shaped project (1600 samples, budget from the context) is untouched.
        let doc = parse_project(&issue_74_project(0.0, 1600)).expect("the project parses");
        let mut compiled = doc.clone();
        bound_project_samples(&mut compiled, MAX_SAMPLES);
        assert_eq!(
            compiled.samples_per_frame(&registry).expect("one cue"),
            1600
        );
        assert_eq!(compiled, doc, "an in-range project is not rewritten");
    }

    // ---------------------------------------------------------------- issue #31

    /// The showcase as the string `live_start` takes.
    fn live_path() -> String {
        showcase_path()
            .to_str()
            .expect("the showcase path is UTF-8")
            .to_string()
    }

    /// Device-free start options for the given clock.
    fn live_dry(clock: &str) -> LiveOptions {
        LiveOptions {
            clock: Some(clock.to_string()),
            dry: true,
            ..LiveOptions::default()
        }
    }

    /// Frame a datagram the way an OSC controller would.
    fn osc_send(client: &UdpSocket, port: u16, address: &str, args: Vec<osc::OscArg>) {
        let msg = OscMessage {
            address: address.to_string(),
            args,
        };
        let sent = client
            .send_to(&osc::encode(&msg), ("127.0.0.1", port))
            .expect("the OSC datagram sends on loopback");
        assert_eq!(sent, osc::encode(&msg).len());
    }

    /// #31: the dry transport really steps the clock — frame k renders at beat
    /// `k . dt . bpm / 60` (120 bpm: 1/30 beat per 1600-sample frame), the counters
    /// advance, and the reported cue follows `Project::locate` including the CLI's
    /// one-frame cut offset (beat 4 - 4e-16 is still cue 0).
    #[test]
    fn issue_31_dry_transport_advances_frames_beat_and_cue() {
        let path = live_path();
        let mut runner =
            LiveRunner::open(&path, &live_dry("internal")).expect("the showcase starts dry");
        assert_eq!(runner.clock, ClockKind::Internal);
        assert!(runner.dry);
        assert_eq!(runner.n, 1600, "the showcase scans 1600 samples per frame");
        assert!((runner.dt - 1600.0 / 96_000.0).abs() < 1e-12);
        assert_eq!(
            runner.snapshot(0.0, true, None).bpm,
            120.0,
            "the internal clock starts at the project's tempo"
        );
        runner.start_transport();

        let dt = runner.dt;
        for k in 0..120u64 {
            let now = k as f64 * dt;
            let frame = runner
                .turn(now)
                .expect("the frame renders")
                .expect("a started internal transport always has a beat");
            assert_eq!(frame.n, 1600);
            assert_eq!(runner.frames, k + 1);
            // The scanner's own index for beat k / 30 is frame k, up to the ULP the
            // transport's f64 sum can land under (the CLI's documented offset).
            assert!(
                frame.index <= k && frame.index + 1 >= k,
                "frame {k}: scanner index {} at 60 fps",
                frame.index
            );
            runner.advance(dt);
        }
        let status = runner.snapshot(120.0 * dt, true, None);
        assert_eq!(status.frames, 120);
        assert_eq!(status.silent_frames, 0);
        assert_eq!(status.state, "playing");
        assert!(status.playing);
        assert_eq!(status.cue_index, 0, "beat 4 - 4e-16 is still cue 0");
        assert!(
            (status.beat - 4.0).abs() < 1e-9 && status.beat < 4.0,
            "frame 119's beat is one ULP under the cue start, got {}",
            status.beat
        );

        // Frame 120 is produced at that same beat; the transport clock then reaches
        // frame 121's beat (4.0333), the first frame in cue 1 (`badge`).
        runner.turn(120.0 * dt).expect("frame 120 renders");
        runner.advance(dt);
        runner.turn(121.0 * dt).expect("frame 121 renders");
        runner.advance(dt);
        let status = runner.snapshot(122.0 * dt, true, None);
        assert_eq!(status.frames, 122);
        assert_eq!(
            status.cue_index, 1,
            "the cut shows on the first frame past beat 4"
        );
        assert_eq!(status.cue_name, "badge");
        assert!((status.beat - 122.0 * dt * 2.0).abs() < 1e-9);
        assert!((status.beat_in_cue - (status.beat - 4.0)).abs() < 1e-9);
        assert_eq!(status.total_beats, 68.0);
    }

    /// #31: OSC datagrams on the session path move the playhead, through the same
    /// `Session::on_osc` the CLI's controller surface uses — the listener binds an
    /// ephemeral loopback port, so this needs no hardware and no fixed port.
    #[test]
    fn issue_31_osc_session_verbs_drive_the_transport() {
        let path = live_path();
        let options = LiveOptions {
            dry: true,
            quantise: Some("now".to_string()),
            ..LiveOptions::default()
        };
        let mut runner = LiveRunner::open(&path, &options).expect("the showcase starts dry");
        let port = runner.listen(0).expect("the OSC listener binds loopback");
        assert_ne!(port, 0, "port 0 asks the OS for an ephemeral port");
        let client = UdpSocket::bind("127.0.0.1:0").expect("a loopback OSC client");
        runner.start_transport();

        let dt = runner.dt;
        let mut now = 0.0;
        for k in 0..3u64 {
            now = k as f64 * dt;
            runner.turn(now).expect("frame");
            runner.advance(dt);
        }
        assert_eq!(runner.snapshot(now, true, None).cue_index, 0);

        // next -> cue 1 (`badge`, starts at beat 4).
        osc_send(&client, port, "/owb/session/next", Vec::new());
        runner.turn(now).expect("frame");
        let status = runner.snapshot(now, true, None);
        assert_eq!(status.cue_index, 1);
        assert_eq!(status.cue_name, "badge");
        assert!((status.beat - 4.0).abs() < 1e-9, "beat {}", status.beat);
        assert_eq!(status.osc_messages, 1);
        assert_eq!(status.last_message.as_deref(), Some("/owb/session/next"));

        // goto 5 -> cue 5 (`raster-scan`, starts at beat 36).
        osc_send(
            &client,
            port,
            "/owb/session/goto",
            vec![osc::OscArg::I32(5)],
        );
        runner.advance(dt);
        now += dt;
        runner.turn(now).expect("frame");
        let status = runner.snapshot(now, true, None);
        assert_eq!(status.cue_index, 5);
        assert_eq!(status.cue_name, "raster-scan");
        assert!((status.beat - 36.0).abs() < 1e-9, "beat {}", status.beat);
        assert_eq!(status.osc_messages, 2);

        // prev from a cue start -> the previous cue (cue 4, `crystal`).
        osc_send(&client, port, "/owb/session/prev", Vec::new());
        runner.advance(dt);
        now += dt;
        runner.turn(now).expect("frame");
        let status = runner.snapshot(now, true, None);
        assert_eq!(status.cue_index, 4);
        assert_eq!(status.cue_name, "crystal");
        assert_eq!(status.osc_messages, 3);

        // Back to cue 5, then hold: the beat freezes while the clock keeps running.
        osc_send(
            &client,
            port,
            "/owb/session/goto",
            vec![osc::OscArg::I32(5)],
        );
        runner.advance(dt);
        now += dt;
        runner.turn(now).expect("frame");
        osc_send(&client, port, "/owb/session/hold", Vec::new());
        runner.advance(dt);
        now += dt;
        runner.turn(now).expect("frame");
        let held = runner.snapshot(now, true, None);
        assert!(held.held, "hold is in force");
        assert_eq!(held.state, "held");
        assert_eq!(held.osc_messages, 5);
        for _ in 0..4 {
            runner.advance(dt);
            now += dt;
            runner.turn(now).expect("frame");
        }
        let still = runner.snapshot(now, true, None);
        assert!(
            (still.beat - held.beat).abs() < 1e-12,
            "the held beat is frozen: {} -> {}",
            held.beat,
            still.beat
        );

        // resume: the playhead runs on (the clock never stopped, so it jumps forward).
        osc_send(&client, port, "/owb/session/resume", Vec::new());
        runner.advance(dt);
        now += dt;
        runner.turn(now).expect("frame");
        let resumed = runner.snapshot(now, true, None);
        assert!(!resumed.held);
        assert_eq!(resumed.state, "playing");
        assert!(
            (resumed.beat - still.beat).abs() < 1e-9,
            "resume continues from the frozen beat ({} -> {})",
            still.beat,
            resumed.beat
        );
        let before = resumed.beat;
        runner.advance(dt);
        now += dt;
        runner.turn(now).expect("frame");
        assert!(
            runner.snapshot(now, true, None).beat > before,
            "the released playhead runs on"
        );

        // tempo: the internal clock's tempo, 140 bpm.
        osc_send(
            &client,
            port,
            "/owb/session/tempo",
            vec![osc::OscArg::F32(140.0)],
        );
        runner.advance(dt);
        now += dt;
        runner.turn(now).expect("frame");
        let fast = runner.snapshot(now, true, None);
        assert!((fast.bpm - 140.0).abs() < 1e-9, "tempo {}", fast.bpm);

        // An address outside the surface is ignored, and not counted as a verb.
        osc_send(&client, port, "/owb/session/nope", Vec::new());
        runner.turn(now).expect("frame");
        assert_eq!(runner.snapshot(now, true, None).osc_messages, 7);

        // transport 0 = stop; the bare address is the play button (Start, back to 0).
        osc_send(
            &client,
            port,
            "/owb/session/transport",
            vec![osc::OscArg::I32(0)],
        );
        runner.advance(dt);
        now += dt;
        runner.turn(now).expect("frame");
        let stopped = runner.snapshot(now, true, None);
        assert!(!stopped.playing);
        assert_eq!(stopped.state, "stopped");
        assert_eq!(stopped.osc_messages, 8);

        osc_send(&client, port, "/owb/session/transport", Vec::new());
        runner.advance(dt);
        now += dt;
        runner.turn(now).expect("frame");
        let restarted = runner.snapshot(now, true, None);
        assert!(
            restarted.playing,
            "a bare transport address starts the transport"
        );
        assert!(
            restarted.beat < 1.0,
            "Start rewinds to beat 0, got {}",
            restarted.beat
        );
        assert_eq!(restarted.osc_messages, 9);
        assert_eq!(
            restarted.last_message.as_deref(),
            Some("/owb/session/transport")
        );
    }

    /// #33: a `/owb/param/<group>/<name>` write over UDP reaches a dry live run: the value
    /// clamps through the registry spec, the next frame at the same beat renders it, the
    /// write counts as a param write next to `osc_messages`/`last_message`, and the clamped
    /// value is mirrored into the app's controller runtime (the Rack preview / echo route).
    /// An out-of-range value clamps; an unknown id and a non-numeric argument are ignored
    /// and counted, never fatal.
    #[test]
    fn issue_33_osc_param_write_drives_the_dry_live_frame_and_echoes() {
        let path = live_path();
        let options = LiveOptions {
            dry: true,
            quantise: Some("now".to_string()),
            ..LiveOptions::default()
        };
        let cc = CcRuntime::new();
        let mut runner =
            LiveRunner::open_with_cc(&path, &options, Some(&cc)).expect("the showcase starts dry");
        let port = runner.listen(0).expect("the OSC listener binds loopback");
        assert_ne!(port, 0);
        let client = UdpSocket::bind("127.0.0.1:0").expect("a loopback OSC client");
        runner.start_transport();

        // One beat, turned twice: the playhead does not advance between the two turns, so
        // the only difference between the frames is the OSC write.
        let dt = runner.dt;
        runner.advance(dt);
        let before = runner
            .turn(dt)
            .expect("frame")
            .expect("a started internal transport has a beat");

        osc_send(
            &client,
            port,
            "/owb/param/xform/rz",
            vec![osc::OscArg::F32(0.25)],
        );
        let after = runner.turn(dt).expect("frame").expect("a beat");
        let status = runner.snapshot(dt, true, None);
        assert_eq!(status.osc_params, 1, "one param write applied");
        assert_eq!(status.osc_messages, 1, "counted next to the verbs");
        assert_eq!(status.last_message.as_deref(), Some("/owb/param/xform/rz"));
        assert_eq!(
            runner.show.param_value("xform.rz"),
            Some(0.25),
            "the write lands in the session's automation lane"
        );
        assert_ne!(
            before.xy, after.xy,
            "the parameter write renders into the next frame"
        );
        // The same clamped value is mirrored into the app's controller runtime: the
        // override map the Rack preview/play and the preview header echo read.
        assert_eq!(cc.overrides().get("xform.rz"), Some(&0.25));
        assert_eq!(
            cc.take_echo(),
            vec![preview::CcEcho {
                id: "xform.rz".to_string(),
                value: 0.25
            }],
            "the frame header echo carries the write so a knob arc follows"
        );

        // Out of range clamps through the spec (xform.rz is -3600..=3600 degrees).
        osc_send(
            &client,
            port,
            "/owb/param/xform/rz",
            vec![osc::OscArg::F32(99_999.0)],
        );
        runner.turn(dt).expect("frame");
        assert_eq!(runner.show.param_value("xform.rz"), Some(3600.0));

        // Unknown id and a non-numeric argument: ignored and counted, never fatal — the
        // run keeps playing and no parameter changes.
        osc_send(
            &client,
            port,
            "/owb/param/xform/nope",
            vec![osc::OscArg::F32(1.0)],
        );
        osc_send(
            &client,
            port,
            "/owb/param/xform/tx",
            vec![osc::OscArg::Str("loud".to_string())],
        );
        let frame = runner.turn(dt).expect("frame");
        assert!(
            frame.is_some(),
            "the transport still renders after ignored writes"
        );
        let status = runner.snapshot(dt, true, None);
        assert_eq!(status.osc_params, 2, "only the two applied writes count");
        assert_eq!(
            status.osc_ignored, 2,
            "the unknown id and the string argument"
        );
        assert!(status.error.is_none());
        assert_eq!(
            runner.show.param_value("xform.tx"),
            Some(0.0),
            "an ignored route writes nothing"
        );
    }

    /// #31: a start without a device is refused synchronously, naming the device and
    /// pointing at the dry alternative — before any stream is opened, so no hardware
    /// is needed to prove the message (the CLI's "--dry" hint, in GUI words).
    #[test]
    fn issue_31_live_start_without_a_device_names_it_and_offers_dry() {
        let handle = LiveHandle::new();
        let options = LiveOptions {
            device: Some("owb-no-such-output-device".to_string()),
            ..LiveOptions::default()
        };
        let err = handle
            .start(live_path(), options)
            .expect_err("an unknown device must refuse to start");
        assert!(
            err.contains("owb-no-such-output-device"),
            "the error must name the device: {err}"
        );
        assert!(
            err.to_lowercase().contains("dry"),
            "the error must offer the dry alternative: {err}"
        );
        assert!(!handle.status().running, "a refused start leaves no run");
    }

    /// #31: `live_start` / `live_status` / `live_stop` on the dry path — the thread
    /// publishes frames and the playhead, stop leaves a clean snapshot (`running`
    /// false, state stopped) and a second run starts from scratch.
    #[test]
    fn issue_31_dry_start_publishes_frames_and_stop_leaves_clean_state() {
        let handle = LiveHandle::new();
        let options = LiveOptions {
            bpm: Some(90.0),
            ..live_dry("internal")
        };
        let startup = handle
            .start(live_path(), options)
            .expect("the dry transport starts without hardware");
        assert!(startup.running);
        assert!(startup.dry);
        assert_eq!(startup.clock, "internal");
        assert_eq!(startup.bpm, 90.0, "the bpm option re-times the run");
        assert_eq!(startup.osc_port, 0, "OSC is off unless asked for");

        // 90 bpm at 1600 samples/frame is still 60 fps, so three frames arrive well
        // inside a second even on a loaded runner.
        let mut status = handle.status();
        for _ in 0..200 {
            if status.frames >= 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
            status = handle.status();
        }
        assert!(
            status.frames >= 3,
            "the dry thread produced {} frames in 1 s",
            status.frames
        );
        assert_eq!(status.silent_frames, 0);
        // The snapshot is published after frame k is rendered: its beat is k . dt . 1.5
        // at 90 bpm, and its frame counter is k + 1.
        let expected = (status.frames.saturating_sub(1)) as f64 * (1600.0 / 96_000.0) * 1.5;
        assert!(
            (status.beat - expected).abs() < 0.1,
            "beat {} is not the dry clock's {} for {} frames",
            status.beat,
            expected,
            status.frames
        );
        assert_eq!(status.state, "playing");

        let final_status = handle.stop();
        assert!(!final_status.running);
        assert_eq!(final_status.state, "stopped");
        assert!(!handle.status().running, "live_status agrees the run ended");

        let again = handle
            .start(live_path(), live_dry("internal"))
            .expect("a stopped transport can start again");
        assert!(again.running);
        assert_eq!(again.frames, 0, "a new run starts from frame 0");
        assert_eq!(again.bpm, 120.0);
        handle.stop();
    }

    /// #31: options that contradict each other are refused before anything is opened
    /// (the CLI's usage errors, as the GUI's `Err`): dry cannot follow a MIDI clock,
    /// the clock name is one of two, and the tempo is 20..=300.
    #[test]
    fn issue_31_live_refuses_contradictory_options() {
        let path = live_path();
        let err = match LiveRunner::open(
            &path,
            &LiveOptions {
                clock: Some("midi".to_string()),
                dry: true,
                ..LiveOptions::default()
            },
        ) {
            Ok(_) => panic!("dry + MIDI clock must be refused"),
            Err(err) => err,
        };
        assert!(err.contains("dry") && err.contains("internal"), "{err}");

        let err = match LiveRunner::open(
            &path,
            &LiveOptions {
                clock: Some("osc".to_string()),
                dry: true,
                ..LiveOptions::default()
            },
        ) {
            Ok(_) => panic!("an unknown clock must be refused"),
            Err(err) => err,
        };
        assert!(err.contains("internal") && err.contains("midi"), "{err}");

        let err = match LiveRunner::open(
            &path,
            &LiveOptions {
                bpm: Some(5.0),
                dry: true,
                ..LiveOptions::default()
            },
        ) {
            Ok(_) => panic!("a tempo outside 20..=300 must be refused"),
            Err(err) => err,
        };
        assert!(err.contains("20") && err.contains("300"), "{err}");
    }

    /// #31: a MIDI clock drives the session without hardware — `owb_control`'s
    /// `ByteSource` releases the stream one byte per turn (so the 24 ppqn spacing is
    /// the turn spacing, as a port delivers it). Start + 48 ticks at 120 bpm put the
    /// beat at 2.0 once the follower has locked (24 ticks), and the GUI reports the
    /// same estimate `owb project play` would.
    #[test]
    fn issue_31_midi_clock_scripted_120_bpm_is_followed() {
        let path = live_path();
        let mut stream = vec![0xFAu8]; // Start
        stream.extend(std::iter::repeat(0xF8).take(48)); // 48 clock ticks
        let mut runner =
            LiveRunner::scripted(&path, &stream, 1).expect("a scripted MIDI clock needs no port");

        assert_eq!(runner.clock, ClockKind::Midi);
        let period = 60.0 / (120.0 * 24.0); // 24 ppqn at 120 bpm
        for k in 0..=48u64 {
            let now = k as f64 * period;
            runner.turn(now).expect("frame");
        }
        let end = 48.0 * period;
        let status = runner.snapshot(end, true, None);
        assert!(status.playing, "the scripted clock is running");
        assert!(
            (status.beat - 2.0).abs() < 1e-3,
            "48 ticks = 2 beats at 24 ppqn, got {}",
            status.beat
        );
        assert!(
            (status.bpm - 120.0).abs() < 1.0,
            "the follower's tempo estimate is 120 bpm, got {}",
            status.bpm
        );
        assert_eq!(status.state, "playing");
        assert_eq!(status.midi_port.as_deref(), Some("script"));
        assert!(
            status.silent_frames > 0,
            "the frames before the lock were silence"
        );
    }

    // ------------------------------------------------------------- parameter IPC

    /// `param_registry` is the `owb-params` table, serialised in order: 62 entries,
    /// 47 signal / 9 screen / 6 verb, lowercase class strings, and a stepped entry
    /// carries its ordered value list while a continuous one carries `null`.
    #[test]
    fn param_registry_serialises_the_table_in_order() {
        let views = param_registry();
        assert_eq!(views.len(), 62);
        assert_eq!(views[0].id, "source.height");
        assert_eq!(views.last().unwrap().id, "show.resume");

        let mut signal = 0;
        let mut screen = 0;
        let mut verb = 0;
        for view in &views {
            match view.class {
                "signal" => signal += 1,
                "screen" => screen += 1,
                "verb" => verb += 1,
                other => panic!("class {other:?} is not lowercase signal|screen|verb"),
            }
        }
        assert_eq!((signal, screen, verb), (47, 9, 6));

        let motion = views.iter().find(|v| v.id == "motion.preset").unwrap();
        let presets = motion.discrete.as_ref().expect("motion.preset is stepped");
        assert_eq!(presets.len(), 14);
        assert_eq!(presets[0], "off");
        assert!(motion.automatable);

        let margin = views.iter().find(|v| v.id == "fit.margin").unwrap();
        assert!(margin.discrete.is_none(), "a continuous id has no list");
        assert_eq!(margin.class, "signal");

        let show = views.iter().find(|v| v.id == "show.next").unwrap();
        assert_eq!(show.class, "verb");
        assert!(!show.automatable);

        // The JSON the webview receives: every documented field, `discrete` null vs list.
        let json = serde_json::to_value(&views).expect("the registry serialises");
        let first = json[0].as_object().unwrap();
        for key in [
            "id",
            "label",
            "unit",
            "min",
            "max",
            "default",
            "step",
            "class",
            "automatable",
            "discrete",
        ] {
            assert!(first.contains_key(key), "missing field {key}");
        }
        assert_eq!(first["id"], "source.height");
        assert_eq!(first["class"], "signal");
        assert!(first["discrete"].is_null());
        let stepped = json
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == "motion.preset")
            .unwrap();
        assert_eq!(stepped["discrete"][0], "off");
        assert_eq!(stepped["discrete"].as_array().unwrap().len(), 14);
    }

    /// `get_params` is total before anything is written: every registry id, at its
    /// spec default.
    #[test]
    fn get_params_starts_from_the_registry_defaults() {
        let engine = Engine::new();
        let values = engine.params();
        let registry = owb_params::table::registry();
        assert_eq!(values.len(), registry.len());
        assert_eq!(values.len(), 62);
        for spec in registry.iter() {
            assert_eq!(values.get(spec.id), Some(&spec.default), "{}", spec.id);
        }
        assert_eq!(values.get("fit.margin"), Some(&0.08));
    }

    /// `set_param` clamps through the registry spec (a non-finite value is the default)
    /// and an unknown id is an error that stores nothing.
    #[test]
    fn set_param_clamps_and_rejects_unknown_ids() {
        let mut engine = Engine::new();
        assert_eq!(engine.set_param("fit.margin", 9.0).unwrap(), 0.5);
        assert_eq!(engine.set_param("fit.margin", -1.0).unwrap(), 0.0);
        assert_eq!(engine.set_param("fit.margin", f64::NAN).unwrap(), 0.08);
        assert_eq!(engine.params()["fit.margin"], 0.08);

        let err = engine
            .set_param("not.a_param", 1.0)
            .expect_err("an unknown id must be refused");
        assert!(err.contains("not.a_param"), "unexpected error: {err}");
        assert_eq!(engine.params().len(), 62);
    }

    /// A wired id reaches the live document: the compiled graph's `xform` seed
    /// shows up in `get_params`, and `set_param` writes both the animation base and the
    /// plan's node, so the next render carries the value.
    #[test]
    fn set_param_writes_the_live_transform() {
        let mut graph = Graph::new();
        let src = graph.add_node(Node::new("source", "text").with_text("HI"));
        let fit = graph.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let xf = graph
            .add_node(Node::new("xform", "transform").with_params(vec![3.0, 0.0, 0.0, 1.0, 1.0]));
        let scan =
            graph.add_node(Node::new("scan", "scan").with_params(vec![400.0, 0.0, 0.0, 0.0, 2.0]));
        graph.connect((src, 0), (fit, 0));
        graph.connect((fit, 0), (xf, 0));
        graph.connect((xf, 0), (scan, 0));
        let graph = graph.to_json().unwrap();

        let mut engine = Engine::new();
        engine.ensure_plan(&graph, true).unwrap();
        // The document seeds the store: the graph's tx is 3.
        assert_eq!(engine.params()["xform.tx"], 3.0);

        assert_eq!(engine.set_param("xform.tx", -2.5).unwrap(), -2.5);
        assert_eq!(engine.base_xform[0], -2.5);
        assert_eq!(
            engine.plan.as_ref().unwrap().params("xform").unwrap()[0],
            -2.5
        );
        assert_eq!(engine.params()["xform.tx"], -2.5);

        // An id with no graph slot is stored only (and clamped).
        assert_eq!(engine.set_param("look.bloom", 99.0).unwrap(), 0.8);
        assert_eq!(engine.params()["look.bloom"], 0.8);

        let rendered = engine.render(&req(graph)).unwrap();
        assert_eq!(rendered.xform_params[0], -2.5);
    }

    /// The Rack graph is rebuilt from the parameter store on every frame, so a request
    /// with `seed_params: false` whose graph carries a different `xform` must leave the
    /// store at its defaults (`get_params` untouched) while `base_xform` still comes from
    /// the compiled graph.
    #[test]
    fn seed_params_false_leaves_the_store_untouched() {
        let mut graph = Graph::new();
        let src = graph.add_node(Node::new("source", "text").with_text("HI"));
        let fit = graph.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let xf = graph
            .add_node(Node::new("xform", "transform").with_params(vec![3.0, 0.4, 0.0, 1.0, 1.0]));
        let scan =
            graph.add_node(Node::new("scan", "scan").with_params(vec![400.0, 0.0, 0.0, 0.0, 2.0]));
        graph.connect((src, 0), (fit, 0));
        graph.connect((fit, 0), (xf, 0));
        graph.connect((xf, 0), (scan, 0));
        let graph = graph.to_json().unwrap();

        let mut engine = Engine::new();
        let before = engine.params();
        let mut q = req(graph);
        q.seed_params = false;
        let rendered = engine.render(&q).unwrap();
        // The document still supplies the animation base.
        assert_eq!(rendered.xform_params[0], 3.0);
        assert_eq!(rendered.xform_params[1], 0.4);
        // …but the store is untouched: the Rack's parameters are the defaults.
        assert_eq!(engine.params(), before);
        assert_eq!(engine.params()["xform.tx"], 0.0);
        assert_eq!(engine.params()["xform.ty"], 0.0);
    }

    /// `reset_params` restores every registry id to its default, resets the live transform
    /// to the 12-slot identity, returns the fresh snapshot, and drops plan overrides so the
    /// next render recompiles from the request graph.
    #[test]
    fn reset_params_restores_defaults_and_identity_transform() {
        let mut engine = Engine::new();
        assert_eq!(engine.set_param("fit.margin", 0.3).unwrap(), 0.3);
        assert_eq!(engine.set_param("xform.tx", 2.0).unwrap(), 2.0);
        let snapshot = engine.reset_params();
        assert_eq!(snapshot["fit.margin"], 0.08);
        assert_eq!(snapshot["xform.tx"], 0.0);
        assert_eq!(engine.params(), snapshot);
        assert_eq!(
            engine.base_xform,
            vec![0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]
        );

        let mut q = req(test_graph("text", "HI"));
        q.seed_params = false;
        let rendered = engine.render(&q).unwrap();
        assert_eq!(
            rendered.xform_params,
            vec![0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]
        );
    }

    // ---- pre-release audit: Rust-side fixes (audit R2..R17) --------------------------

    /// R2: a graph with no node named `xform` renders. The built-in animation write used to
    /// be unguarded, so every frame of such a graph failed with
    /// `set transform: no node with id "xform"`.
    #[test]
    fn render_succeeds_without_an_xform_node() {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("source", "text").with_text("HI"));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let scan =
            g.add_node(Node::new("scan", "scan").with_params(vec![400.0, 0.0, 0.0, 0.0, 2.0]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));
        let graph = g.to_json().unwrap();

        let mut e = Engine::new();
        let first = e
            .render(&req(graph.clone()))
            .expect("a text -> fit -> scan graph renders");
        assert_eq!(first.width, 128);
        assert_eq!(first.order.len(), 3);
        assert_eq!(first.order[0], "source");

        // A `set_param("xform.*")` on such a graph stores the value (clamped) without
        // breaking the next render.
        assert_eq!(e.set_param("xform.tx", 0.25).unwrap(), 0.25);
        assert_eq!(e.params()["xform.tx"], 0.25);
        let mut q = req(graph);
        q.frame = 1;
        let again = e
            .render(&q)
            .expect("the render after set_param still succeeds");
        assert_eq!(again.frame_index, 1);

        // Animation on a graph with no transform node is equally harmless.
        q.animate = "sway".into();
        q.frame = 2;
        assert!(e.render(&q).is_ok());
    }

    /// R3: the dialog filter table is split by what the caller can read — the Rack's Open
    /// (`graph`) offers oscillation documents and graph JSON, the Show's open (`project`)
    /// offers `.owb` and `.owbproj` (no `.json`), the source picker keeps its import
    /// extensions, the mixer's channel-B picker offers WAV beds.
    #[test]
    fn pick_file_filters_split_graph_and_project_kinds() {
        let (graph_label, graph_exts) = pick_file_filter("graph").expect("graph has a filter");
        assert_eq!(graph_label, "Graph or oscillation");
        assert_eq!(graph_exts, &["osc", "json", "owbproj"][..]);
        assert!(
            !graph_exts.contains(&"owb"),
            "a .owb document is not a graph JSON"
        );

        let (project_label, project_exts) =
            pick_file_filter("project").expect("project has a filter");
        assert_eq!(project_label, "OWB project");
        assert_eq!(project_exts, &["owb", "owbproj"][..]);
        assert!(
            !project_exts.contains(&"json"),
            "the Show opens project documents"
        );

        let (source_label, source_exts) = pick_file_filter("source").expect("source has a filter");
        assert_eq!(source_label, "Scope source");
        assert_eq!(source_exts.len(), 11);
        assert!(source_exts.contains(&"svg") && source_exts.contains(&"csv"));

        let (music_label, music_exts) = pick_file_filter("music").expect("music has a filter");
        assert_eq!(music_label, "Audio bed");
        assert_eq!(music_exts, &["wav"][..]);

        let (osc_label, osc_exts) = pick_file_filter("osc").expect("osc has a filter");
        assert_eq!(osc_label, "Oscillation");
        assert_eq!(osc_exts, &["osc"][..]);

        assert!(
            pick_file_filter("nope").is_none(),
            "an unknown kind opens an unfiltered dialog"
        );
    }

    /// R4: `write_atomic` writes through a sibling temp file that is renamed away, so a
    /// successful write leaves no `.tmp` sibling behind.
    #[test]
    fn write_atomic_success_leaves_no_temp_sibling() {
        let dir = std::env::temp_dir().join(format!("owb-gui-atomic-{}-ok", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("doc.owb");
        write_atomic(path.to_str().unwrap(), b"first").expect("write");
        assert_eq!(fs::read(&path).unwrap(), b"first");
        assert!(
            !dir.join("doc.owb.tmp").exists(),
            "the temp sibling must be renamed onto the target"
        );

        write_atomic(path.to_str().unwrap(), b"second").expect("replace");
        assert_eq!(fs::read(&path).unwrap(), b"second");
        let temps: Vec<String> = fs::read_dir(&dir)
            .expect("read the scratch dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(temps.is_empty(), "temp files survived: {temps:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// R4: a failed replace leaves the existing bytes intact and cleans up the temp file.
    #[test]
    fn write_atomic_failure_keeps_the_original_bytes() {
        let dir = std::env::temp_dir().join(format!("owb-gui-atomic-{}-fail", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        // The target is a non-empty directory, so the rename cannot replace it; the bytes
        // that were there stay as they were.
        let target = dir.join("doc.owb");
        fs::create_dir_all(target.join("inner")).expect("create the target directory");
        fs::write(target.join("inner/keep"), b"original").expect("write the original bytes");

        let err = write_atomic(target.to_str().unwrap(), b"new")
            .expect_err("renaming over a non-empty directory must fail");
        assert!(err.contains("replace"), "unexpected error: {err}");
        assert_eq!(
            fs::read(target.join("inner/keep")).expect("the original bytes are still readable"),
            b"original"
        );
        assert!(
            !dir.join("doc.owb.tmp").exists(),
            "the temp file must be removed on an error"
        );

        // A parent that is a file fails before anything is written and leaves it alone.
        let blocker = dir.join("blocker");
        fs::write(&blocker, b"not a directory").expect("write the blocker");
        let nested = blocker.join("nested/doc.owb");
        let err = write_atomic(nested.to_str().unwrap(), b"x")
            .expect_err("a parent that is a file must fail");
        assert!(err.contains("create"), "unexpected error: {err}");
        assert_eq!(fs::read(&blocker).unwrap(), b"not a directory");
        let _ = fs::remove_dir_all(&dir);
    }

    /// R6: with a custom graph loaded, a Rack Reset followed by `set_param("xform.*")` must
    /// not be discarded on the next compile — the manual override rides on the graph's
    /// transform and reaches the rendered frame.
    #[test]
    fn reset_params_then_set_param_survives_a_recompile() {
        let graph = test_graph("text", "HI");
        let baseline = Engine::new().render(&req(graph.clone())).unwrap();
        let mut e = Engine::new();
        e.ensure_plan(&graph, true).unwrap();

        let snapshot = e.reset_params();
        assert_eq!(snapshot["xform.tx"], 0.0);
        assert_eq!(e.set_param("xform.tx", 0.25).unwrap(), 0.25);

        let mut q = req(graph);
        q.seed_params = true;
        let rendered = e.render(&q).unwrap();
        assert_eq!(
            rendered.xform_params[0], 0.25,
            "the manual override must reach the transform"
        );
        assert_eq!(
            e.params()["xform.tx"],
            0.25,
            "the document re-seed must not overwrite the override"
        );
        assert_ne!(
            rendered.png_base64, baseline.png_base64,
            "the transform actually moved"
        );
    }

    /// R8: a run whose ready handshake fails publishes a stopped snapshot before exiting,
    /// so `live_status` never reports a dead run as running.
    #[test]
    fn live_ready_failure_publishes_a_stopped_status() {
        let shared = Arc::new(LiveShared::new(FrameBus::new()));
        let (ready_tx, ready_rx) = mpsc::channel();
        drop(ready_rx); // the command that asked for the run is gone
        let thread_shared = Arc::clone(&shared);
        let path = live_path();
        let thread = std::thread::spawn(move || {
            live_thread(path, live_dry("internal"), thread_shared, ready_tx, None)
        });
        thread
            .join()
            .expect("the live thread exits after the ready handshake fails");
        let status = shared
            .status
            .lock()
            .expect("the status slot is not poisoned")
            .clone();
        assert!(!status.running, "a dead run must not report running");
        assert_eq!(status.state, "stopped");
        assert_eq!(status.error.as_deref(), Some("live: start canceled"));
    }

    /// R8: `LiveHandle::stop` forces `running: false` after the join even when the shared
    /// slot still claimed a live run.
    #[test]
    fn live_stop_forces_a_stopped_status() {
        let handle = LiveHandle::new();
        let shared = Arc::new(LiveShared::new(FrameBus::new()));
        publish_live_status(
            &shared,
            LiveStatus {
                running: true,
                playing: true,
                state: "playing".to_string(),
                ..LiveStatus::default()
            },
        );
        {
            let mut slot = handle.slot.lock().expect("the slot is not poisoned");
            slot.shared = Some(Arc::clone(&shared));
        }
        assert!(handle.status().running);
        let stopped = handle.stop();
        assert!(
            !stopped.running,
            "stop must force the snapshot to report a stopped run"
        );
        assert!(!handle.status().running);
    }

    /// R10: a dead transport thread is reported as the thread exiting, not as the 15 s
    /// start timeout; a dropped ready sender is a disconnected channel.
    #[test]
    fn live_start_distinguishes_a_dead_thread_from_a_timeout() {
        let timeout = live_start_failure(&mpsc::RecvTimeoutError::Timeout, LIVE_START_TIMEOUT);
        assert!(timeout.contains("did not start within 15"), "{timeout}");

        let dead = live_start_failure(&mpsc::RecvTimeoutError::Disconnected, LIVE_START_TIMEOUT);
        assert!(dead.contains("thread exited"), "{dead}");
        assert!(!dead.contains("within 15"), "{dead}");

        let (tx, rx) = mpsc::channel::<Result<LiveStatus, String>>();
        drop(tx);
        let kind = rx
            .recv_timeout(Duration::from_millis(50))
            .expect_err("a dropped sender is not a message");
        assert!(matches!(&kind, mpsc::RecvTimeoutError::Disconnected));
        assert!(live_start_failure(&kind, LIVE_START_TIMEOUT).contains("thread exited"));
    }

    /// R9: an error during the replay/evaluation is transactional — the simulator key and
    /// the frame bookkeeping are dropped, so the next successful render is a clean replay
    /// and not a partial history with double-exposed frames.
    #[test]
    fn render_error_during_replay_resets_the_simulator_state() {
        let good = test_graph("text", "HI");
        // A graph that compiles but whose sink is not a Frame (a Geo sink): evaluation
        // fails on every frame.
        let mut g = Graph::new();
        let src = g.add_node(Node::new("source", "text").with_text("HI"));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        g.connect((src, 0), (fit, 0));
        let no_frame = g.to_json().unwrap();

        let mut e = Engine::new();
        // Play the good graph to frame 2 first: the tube holds a real history.
        for k in 0..3u64 {
            let mut q = req(good.clone());
            q.frame = k;
            let _ = e.render(&q).unwrap();
        }
        assert!(e.sim_key.is_some(), "the good render left a simulator key");
        assert_eq!(e.last_frame, Some(2));

        // A request that fails *after* the tube was (re)built and the replay started: the
        // Frame-less sink errors on the first replayed frame.
        let mut bad = req(no_frame);
        bad.frame = 2;
        let err = e
            .render(&bad)
            .expect_err("a Frame-less sink must fail to evaluate");
        assert!(err.contains("frame 0"), "unexpected error: {err}");

        // Nothing from the failed request is kept: the next render resets the tube and
        // replays from frame 0.
        assert!(
            e.sim_key.is_none(),
            "the simulator key must be dropped on an error"
        );
        assert!(
            e.last_frame.is_none(),
            "the frame bookkeeping must be cleared"
        );
        assert!(
            e.last_anim.is_none(),
            "the animation bookkeeping must be cleared"
        );

        // The next successful render of the good graph is byte-identical to a clean engine's.
        let mut q = req(good);
        q.frame = 2;
        let recovered = e.render(&q).unwrap();
        let clean = Engine::new().render(&q).unwrap();
        assert_eq!(
            recovered.png_base64, clean.png_base64,
            "the render after a failed replay drifted from a clean render"
        );
    }

    /// R11: an errored `set_param` leaves the store, `base_xform` and the plan unchanged
    /// (the write is all-or-nothing).
    #[test]
    fn set_param_error_leaves_the_state_unchanged() {
        let graph = test_graph("text", "HI");
        let mut e = Engine::new();
        e.ensure_plan(&graph, true).unwrap();
        assert_eq!(e.set_param("fit.margin", 0.3).unwrap(), 0.3);
        assert_eq!(e.set_param("xform.tx", 1.5).unwrap(), 1.5);

        let params_before = e.params();
        let base_before = e.base_xform.clone();
        let plan_before = e
            .plan
            .as_ref()
            .expect("the plan is compiled")
            .params("xform")
            .expect("the graph has an xform node")
            .to_vec();

        let err = e
            .set_param("xform.nope", 2.0)
            .expect_err("an unknown id must be refused");
        assert!(err.contains("xform.nope"), "{err}");
        assert_eq!(e.params(), params_before, "the store must be unchanged");
        assert_eq!(e.base_xform, base_before, "base_xform must be unchanged");
        assert_eq!(
            e.plan
                .as_ref()
                .expect("the plan is compiled")
                .params("xform")
                .expect("the graph has an xform node"),
            plan_before.as_slice(),
            "the plan node must be unchanged"
        );
    }

    /// R13: `ProjectDoc.resolution` reports the engine's resolved (clamped) frame budget,
    /// not the authored value, while `project_save` still writes the authored number.
    #[test]
    fn project_doc_reports_the_clamped_resolution() {
        let dir = issue_90_dir("resolution");
        let path = dir.join("huge.owb");
        fs::write(&path, issue_74_project(0.0, 65_536)).expect("write the project");

        let mut e = Engine::new();
        let doc = e
            .project_open(path.to_str().unwrap())
            .expect("the project opens");
        assert_eq!(
            doc.resolution, MAX_SAMPLES,
            "resolution must be what the engine really renders"
        );
        assert_eq!(doc.samples_per_frame, MAX_SAMPLES);

        // The authored 65536 is what the file keeps on a save.
        let saved = e
            .project_save(path.to_str().unwrap(), &ProjectEdits::default())
            .expect("the document saves");
        assert_eq!(saved.resolution, MAX_SAMPLES);
        let text = fs::read_to_string(&path).expect("the saved file is readable");
        let parsed = parse_project(&text).expect("the saved file parses");
        assert_eq!(
            parsed.settings.resolution, 65_536,
            "the authored budget is preserved on disk"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// R14: `save_project` runs the import-node check `ensure_plan` does, so a graph with a
    /// missing import fails to save and no file is written; the happy and invalid paths of
    /// `load_project` / `save_project` are covered too.
    #[test]
    fn save_project_validates_imports_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("owb-gui-saveproj-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create the scratch dir");

        // A missing import is a refusal, not a saved document the app cannot render.
        let bad_path = dir.join("bad.json");
        let err = save_project(
            bad_path.to_str().unwrap().to_string(),
            test_graph("import-svg", "/nonexistent/nope.svg"),
        )
        .expect_err("a graph whose import node cannot read its file must not save");
        assert!(err.contains("Import node"), "unexpected error: {err}");
        assert!(
            !bad_path.exists(),
            "no file may be written for a refused graph"
        );

        // Happy path: a valid graph saves, reads back through `load_project`, and parses.
        let good_path = dir.join("good.json");
        save_project(
            good_path.to_str().unwrap().to_string(),
            test_graph("text", "HI"),
        )
        .expect("a valid graph saves");
        assert!(good_path.exists());
        let text = load_project(good_path.to_str().unwrap().to_string())
            .expect("load_project reads the saved file");
        assert!(text.ends_with('\n'), "the saved graph ends with a newline");
        let parsed = Graph::from_json(&text).expect("the saved file is graph JSON");
        assert_eq!(parsed.nodes.len(), 4, "source, fit, xform, scan");
        assert!(
            !dir.join("good.json.tmp").exists(),
            "the save must not leave a temp sibling"
        );

        // Invalid paths/inputs: a missing file, malformed JSON, a graph that cannot compile.
        let missing = dir.join("missing.json");
        let err = load_project(missing.to_str().unwrap().to_string())
            .expect_err("loading a missing file is an error");
        assert!(err.contains("read"), "{err}");

        let not_graph = dir.join("notgraph.json");
        let err = save_project(
            not_graph.to_str().unwrap().to_string(),
            "{ not json".to_string(),
        )
        .expect_err("malformed JSON must be refused");
        assert!(err.contains("Project JSON"), "{err}");
        assert!(!not_graph.exists());

        let mut uncompilable = Graph::new();
        uncompilable.add_node(Node::new("src", "no-such-module"));
        let err = save_project(
            not_graph.to_str().unwrap().to_string(),
            uncompilable.to_json().unwrap(),
        )
        .expect_err("a graph that does not compile must be refused");
        assert!(err.contains("Graph compile"), "{err}");
        assert!(!not_graph.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// The Rack request builder shape (`rack` job and preview): the mixer block travels
    /// on `RackRequest.mix` and the four `mix.*` ids travel in `values`; the gains and
    /// the preview mixer echo resolve them through the same registry rule the renderer
    /// uses (smooth at xfade 0.25 with B at −1.9 dB; mute zeroes all four gains).
    #[test]
    fn rack_request_carries_mix_block_and_the_four_mix_values() {
        use owb_dsp::mix::{fader, FaderLaw};
        use owb_project::osc::MixSource;

        let mut map: std::collections::BTreeMap<String, f64> =
            crate::params::default_values().into_iter().collect();
        map.insert("mix.gain_a".into(), 0.0);
        map.insert("mix.gain_b".into(), -1.9);
        map.insert("mix.xfade".into(), 0.25);
        map.insert("mix.law".into(), 2.0);
        let payload = serde_json::json!({
            "source": {"kind": "text", "text": "OWB", "height": 1.0},
            "values": map,
            "frame": 0,
            "samples": 1600,
            "fs": 96000.0,
            "bpm": 120.0,
            "mix": {"source": "file", "path": "/tmp/bed.wav", "mute": false}
        });
        let req: owb_project::rack::RackRequest =
            serde_json::from_value(payload).expect("the Rack request payload parses");
        let mix = req.mix.as_ref().expect("the mix block");
        assert_eq!(mix.source, MixSource::File);
        assert_eq!(mix.path.as_deref(), Some("/tmp/bed.wav"));
        assert!(!mix.mute);
        assert_eq!(req.values.get("mix.gain_a"), Some(&0.0));
        assert_eq!(req.values.get("mix.gain_b"), Some(&-1.9));
        assert_eq!(req.values.get("mix.xfade"), Some(&0.25));
        assert_eq!(req.values.get("mix.law"), Some(&2.0));

        let gains = owb_project::rack::mix_gains(&req.values, true);
        let (a, b) = fader(FaderLaw::Smooth, 0.25);
        let db_b = 10f32.powf(-1.9 / 20.0);
        assert!((gains.shape[0] - a).abs() < 1e-6, "{:?}", gains.shape);
        assert!((gains.shape[1] - a).abs() < 1e-6, "{:?}", gains.shape);
        assert!((gains.music[0] - db_b * b).abs() < 1e-6, "{:?}", gains.music);
        assert!((gains.music[1] - db_b * b).abs() < 1e-6, "{:?}", gains.music);

        // The preview snapshot carries `values` + `hasB` + `mute`; its echo is the same
        // four gains, channel B is silent without a source, and mute zeroes them.
        let echo = crate::preview::mix_echo(&req.values, true, false);
        assert!((echo[0] - f64::from(a)).abs() < 1e-6, "{echo:?}");
        assert!((echo[2] - f64::from(db_b * b)).abs() < 1e-6, "{echo:?}");
        let no_b = crate::preview::mix_echo(&req.values, false, false);
        assert_eq!(no_b[2], 0.0);
        assert_eq!(no_b[3], 0.0);
        assert_eq!(crate::preview::mix_echo(&req.values, true, true), [0.0; 4]);
    }

    /// The Rack preview's mix fields on `RenderRequest`: `mixShape` scales the graph
    /// frame before the tube (0.5 halves the trace), `[0, 0]` pairs give the muted flat
    /// trace, and a request with none of the fields is the unchanged identity.
    #[test]
    fn render_mix_fields_scale_the_frame_before_the_tube() {
        let mut e = Engine::new();
        let q = req(test_graph("text", "HI"));
        let base = e.render(&q).expect("the base frame renders");
        let base_xy = base.debug.as_ref().unwrap().xy.clone();
        assert!(
            base_xy.iter().any(|v| v.abs() > 1e-6),
            "the test trace must have deflection to scale"
        );

        let mut half = q.clone();
        half.mix_shape = Some([0.5, 0.5]);
        let half_x = e.render(&half).expect("the half-gain frame renders");
        let half_xy = half_x.debug.as_ref().unwrap().xy.clone();
        for (a, b) in base_xy.iter().zip(&half_xy) {
            assert!(
                (a * 0.5 - b).abs() < 1e-5,
                "mixShape 0.5 must halve the trace: {a} -> {b}"
            );
        }

        let mut muted = q.clone();
        muted.mix_shape = Some([0.0, 0.0]);
        muted.mix_music = Some([0.0, 0.0]);
        let flat = e.render(&muted).expect("the muted frame renders");
        assert!(
            flat.debug.unwrap().xy.iter().all(|v| v.abs() < 1e-9),
            "zero mix gains must silence the trace (the flat centre trace)"
        );
    }

    /// The Motion Tracks sheet's `Copy to custom`: the preset bundle it lists is the one
    /// the engine evaluates (`preset_tracks`), `custom` has none, and an unknown or legacy
    /// name is refused or resolved rather than silently guessed.
    #[test]
    fn motion_preset_tracks_command_returns_the_preset_bundle() {
        let sway = motion_preset_tracks("sway".into(), 0.1, 2.0, 0.0).unwrap();
        assert_eq!(sway.len(), 3, "sway = rz + ty + sy: {sway:?}");
        assert_eq!(sway[0].target, "xform.rz");
        assert!((sway[0].amount - 9.0).abs() < 1e-12, "90 deg x amp");
        assert_eq!(sway[0].period_beats, 2.0);
        // The bundle equals what the Rack graph evaluates for the same spec.
        let custom = motion_preset_tracks("custom".into(), 0.1, 2.0, 0.0).unwrap();
        assert!(custom.is_empty(), "custom has no bundle: the document owns the tracks");
        // Legacy `spin` resolves exactly like `spin_z`.
        let spin = motion_preset_tracks("spin".into(), 0.1, 2.0, 0.0).unwrap();
        let spin_z = motion_preset_tracks("spin_z".into(), 0.1, 2.0, 0.0).unwrap();
        assert!(!spin.is_empty());
        assert_eq!(spin, spin_z);
        assert!(motion_preset_tracks("sideways".into(), 0.1, 2.0, 0.0).is_err());
    }

    /// `osc_save` writes a validated `.osc` document and `osc_open` returns the same
    /// oscillation — graph, mixer fields and mute; an invalid mixer block never writes.
    #[test]
    fn osc_save_open_round_trips_the_mixer_and_graph() {
        use owb_project::osc::{MixLaw, MixSource, OscMix, Oscillation, OscMotion};
        use owb_project::{MotionMode, MotionSpec};

        let dir = std::env::temp_dir().join(format!("owb-gui-osc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("intro.osc");
        let path_str = path.to_str().unwrap().to_string();

        let graph = Graph::from_json(&test_graph("text", "HI")).expect("the graph parses");
        let mut osc = Oscillation::new("intro", graph.clone());
        osc.profile = "ideal-dc".into();
        osc.motion = MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 3.0,
            amp: 0.2,
            phase: 0.25,
        });
        osc.look = OscLook {
            exposure: 3.2,
            bloom: 0.3,
            halo: 0.05,
            slow_frac: 0.04,
            slow_tau_ms: 50.0,
        };
        osc.mix = Some(OscMix {
            source: MixSource::File,
            path: Some("bed.wav".into()),
            device: None,
            law: MixLaw::Smooth,
            gain_a: 0.0,
            gain_b: -1.9,
            xfade: 0.25,
            mute: true,
        });

        osc_save(path_str.clone(), osc.clone()).expect("osc_save writes");
        assert!(path.exists());
        let text = fs::read_to_string(&path).expect("the document is readable");
        let json: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(json["format"], "owb.osc/1");
        assert_eq!(json["mix"]["source"], "file");
        assert_eq!(json["mix"]["path"], "bed.wav");
        assert_eq!(json["mix"]["law"], "smooth");
        assert_eq!(json["mix"]["mute"], true);
        assert!((json["mix"]["gain_b"].as_f64().unwrap() + 1.9).abs() < 1e-9);
        assert!(
            !dir.join("intro.osc.tmp").exists(),
            "the atomic write must not leave a temp sibling"
        );

        let opened = osc_open(path_str.clone()).expect("osc_open reads the document");
        assert_eq!(opened.oscillation, osc);
        assert_eq!(opened.graph, graph);
        let mix = opened.mix.expect("the mix block");
        assert_eq!(mix.source, MixSource::File);
        assert_eq!(mix.path.as_deref(), Some("bed.wav"));
        assert_eq!(mix.law, MixLaw::Smooth);
        assert_eq!(mix.gain_a, 0.0);
        assert_eq!(mix.gain_b, -1.9);
        assert_eq!(mix.xfade, 0.25);
        assert!(mix.mute);

        // An out-of-range mixer block is refused before the file is touched.
        let bad_path = dir.join("bad.osc");
        let mut bad = osc.clone();
        bad.mix.as_mut().unwrap().gain_b = 99.0;
        let err = osc_save(bad_path.to_str().unwrap().to_string(), bad)
            .expect_err("an invalid gain must not save");
        assert!(err.contains("mix.gain_b"), "unexpected error: {err}");
        assert!(!bad_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// `osc_save` → `osc_open` carries the oscillation's `cc_bindings`; a reserved or
    /// non-signal binding is refused before the file is written.
    #[test]
    fn osc_save_open_round_trips_cc_bindings() {
        use owb_project::osc::Oscillation;

        let dir = std::env::temp_dir().join(format!("owb-gui-osc-cc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("cc.osc");
        let path_str = path.to_str().unwrap().to_string();

        let graph = Graph::from_json(&test_graph("text", "HI")).expect("the graph parses");
        let mut osc = Oscillation::new("cc", graph);
        osc.cc_bindings = vec![CcBinding::new(74, "xform.tx"), CcBinding::new(75, "mix.xfade")];

        osc_save(path_str.clone(), osc.clone()).expect("osc_save writes");
        let text = fs::read_to_string(&path).expect("the document is readable");
        let json: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(json["cc_bindings"][0]["cc"], 74);
        assert_eq!(json["cc_bindings"][0]["param_id"], "xform.tx");
        assert_eq!(json["cc_bindings"][1]["cc"], 75);
        assert_eq!(json["cc_bindings"][1]["param_id"], "mix.xfade");

        let opened = osc_open(path_str.clone()).expect("osc_open reads the document");
        assert_eq!(opened.oscillation.cc_bindings, osc.cc_bindings);

        // CC 20 is reserved for the mixer: refused before writing.
        let bad_path = dir.join("reserved.osc");
        let mut bad = osc.clone();
        bad.cc_bindings = vec![CcBinding::new(20, "xform.tx")];
        let err = osc_save(bad_path.to_str().unwrap().to_string(), bad)
            .expect_err("a reserved CC must not save");
        assert!(err.contains("reserved"), "unexpected error: {err}");
        assert!(!bad_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// `midi_ports` answers without a device: a list (possibly empty) or an error
    /// naming the MIDI subsystem — never a panic.
    #[test]
    fn midi_ports_lists_without_hardware() {
        match midi_ports() {
            Ok(names) => {
                let _ = names;
            }
            Err(msg) => assert!(msg.to_ascii_lowercase().contains("midi"), "{msg}"),
        }
    }

    fn cc_msg(channel: u8, cc: u8, value: u8) -> MidiMsg {
        MidiMsg::ControlChange {
            channel,
            cc,
            value,
        }
    }

    /// Learn binds the next control change to the armed id; a reserved CC is refused
    /// with the document's validation message; screen-class and unknown ids are
    /// refused when the learn is armed.
    #[test]
    fn midi_learn_binds_the_next_cc_and_refuses_reserved_and_screen_ids() {
        let cc = CcRuntime::new();
        cc.learn(Some("xform.tx".to_string())).expect("signal id arms");
        cc.tap().absorb(&cc_msg(2, 74, 127));
        cc.on_cc();
        let status = cc.learn_status();
        assert_eq!(status.learning, None, "learn completes on the first CC");
        let result = status.result.expect("a learn outcome");
        assert!(result.ok, "{result:?}");
        assert_eq!(result.cc, Some(74));
        assert_eq!(result.param_id.as_deref(), Some("xform.tx"));
        assert_eq!(
            cc.bindings().as_ref(),
            &vec![CcBinding::new(74, "xform.tx")]
        );
        // The outcome is returned once.
        assert!(cc.learn_status().result.is_none());

        // A reserved CC (20–23) is refused with the m1 validation message.
        cc.learn(Some("fit.margin".to_string())).expect("arms");
        cc.tap().absorb(&cc_msg(0, 20, 64));
        cc.on_cc();
        let refused = cc.learn_status().result.expect("a learn outcome");
        assert!(!refused.ok);
        assert!(
            refused
                .error
                .as_deref()
                .is_some_and(|err| err.contains("reserved for the mixer")),
            "{refused:?}"
        );
        assert_eq!(
            cc.bindings().as_ref(),
            &vec![CcBinding::new(74, "xform.tx")],
            "a refused learn leaves the binding list alone"
        );

        // A screen-class id and an unknown id are refused when the learn is armed.
        let err = cc
            .learn(Some("look.exposure".to_string()))
            .expect_err("screen-class cannot be learned");
        assert!(err.contains("screen-class"), "{err}");
        let err = cc
            .learn(Some("no.such.id".to_string()))
            .expect_err("unknown id cannot be learned");
        assert!(err.contains("not a registry parameter"), "{err}");

        // Cancel clears an armed learn.
        cc.learn(Some("xform.ty".to_string())).expect("arms");
        let status = cc.learn(None).expect("cancels");
        assert_eq!(status.learning, None);
    }

    /// The preview frame header carries the `cc` echo entries for changed bound ids
    /// only (a second frame with the same CC stays untouched), plus the mixer gains of
    /// the overridden values.
    #[test]
    fn preview_header_echo_carries_changed_bound_ids_and_gains() {
        let cc = CcRuntime::new();
        cc.set_bindings(vec![
            CcBinding::new(74, "xform.tx"),
            CcBinding::new(75, "mix.gain_a"),
        ])
        .expect("valid bindings");
        let mut values = BTreeMap::new();
        values.insert("mix.gain_a".to_string(), 0.0);
        values.insert("mix.xfade".to_string(), 0.0);
        values.insert("mix.law".to_string(), 2.0);
        cc.remember_preview(&preview::PreviewRequest {
            surface: preview::PreviewSurface::Rack,
            fps: 60.0,
            playing: false,
            loop_play: true,
            preview_res: 256,
            sim_res: 512,
            values,
            has_b: false,
            mute: false,
            live_frames: false,
            stage: false,
            rack: None,
            path: None,
            project: None,
        });
        cc.tap().absorb(&cc_msg(0, 74, 64));
        cc.tap().absorb(&cc_msg(0, 75, 127));

        let header = serde_json::json!({
            "v": 1,
            "surface": "rack",
            "frame": 3,
            "gains": [1.0, 1.0, 0.0, 0.0],
            "mute": false,
            "cc": [],
        });
        let raw = |header: &serde_json::Value| {
            let json = serde_json::to_vec(header).expect("header JSON");
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&(json.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&json);
            bytes.push(0);
            bytes
        };
        let parse = |bytes: &[u8]| -> serde_json::Value {
            let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
            serde_json::from_slice(&bytes[4..4 + len]).expect("patched header parses")
        };

        let patched = patch_preview_header(raw(&header), &cc);
        let body = parse(&patched);
        let echo = body["cc"].as_array().expect("cc entries");
        let ids: Vec<&str> = echo.iter().filter_map(|e| e["id"].as_str()).collect();
        assert_eq!(
            ids,
            vec!["mix.gain_a", "xform.tx"],
            "both bound ids changed and are echoed (BTreeMap id order)"
        );
        // mix.gain_a at CC 127 is the +12 dB registry max: the mixer echo follows the
        // overridden value rather than the stale snapshot.
        let gains = body["gains"].as_array().expect("gains");
        assert_eq!(gains.len(), 4);
        assert!(
            gains[0].as_f64().unwrap() > 1.5,
            "mix.gain_a at 127 must raise the shape echo: {gains:?}"
        );

        // The same CC again: no bound id changed and the mixer echo already matches the
        // computed gains -> the payload passes through untouched.
        let settled = parse(&patched);
        let raw2 = raw(&settled);
        let untouched = patch_preview_header(raw2.clone(), &cc);
        assert_eq!(untouched, raw2, "steady-state frames carry the same header");

        // A project-surface frame is never rewritten.
        let project = serde_json::json!({
            "v": 1,
            "surface": "project",
            "frame": 0,
            "gains": [1.0, 1.0, 0.0, 0.0],
            "mute": false,
            "cc": [],
        });
        let raw3 = raw(&project);
        assert_eq!(patch_preview_header(raw3.clone(), &cc), raw3);

        // A new CC value is echoed again.
        cc.tap().absorb(&cc_msg(0, 74, 127));
        let body = parse(&patch_preview_header(raw(&header), &cc));
        let echo = body["cc"].as_array().expect("cc entries");
        assert_eq!(echo.len(), 1);
        assert_eq!(echo[0]["id"], "xform.tx");
    }

    /// #33: a live OSC param write is echoed in the Rack preview header `cc` list and
    /// rebuilds the preview graph — the same override route a CC binding takes — with no
    /// CC binding configured at all; clearing it releases the override.
    #[test]
    fn osc_live_param_rebuilds_the_rack_preview_and_echoes_without_cc_bindings() {
        let cc = CcRuntime::new();
        cc.set_live_param("xform.tx", 0.25);
        assert_eq!(cc.overrides().get("xform.tx"), Some(&0.25));
        assert!(cc.has_overrides(), "a live OSC write is an override source");
        assert!(cc.bindings().is_empty());
        let mut engine = Engine::new();
        engine.cc = Some(cc.clone());
        let base_values: BTreeMap<String, f64> = params::default_values().into_iter().collect();
        let source = RackSource::Text {
            text: "OWB".to_string(),
            height: 1.0,
        };
        let mut req = req(test_graph("text", "HI"));
        req.cc_apply = true;
        req.cc_values = Some(base_values.clone());
        req.cc_source = Some(source.clone());
        req.cc_mix = None;

        let out = engine
            .cc_override_request(&req)
            .expect("the OSC override rebuilds the Rack graph");
        let mut overridden = base_values.clone();
        overridden.insert("xform.tx".to_string(), 0.25);
        let want = owb_project::rack::rack_graph(&owb_project::rack::RackRequest {
            source: source.clone(),
            values: overridden,
            frame: 0,
            samples: req.samples,
            fs: req.stream_fs,
            bpm: req.bpm.unwrap_or(120.0),
            mix: None,
            tap_modulators: Vec::new(),
            motion_tracks: None,
        })
        .expect("the rack graph builds")
        .to_json()
        .expect("graph JSON");
        assert_eq!(out.graph, want, "the preview graph carries the OSC value");
        assert!(out.fast_seek, "a live OSC write fast-seeks for 300 ms");

        // The frame header echoes the overridden id once, then stays quiet.
        let header = serde_json::json!({
            "v": 1,
            "surface": "rack",
            "frame": 0,
            "gains": [1.0, 1.0, 0.0, 0.0],
            "mute": false,
            "cc": [],
        });
        let raw = |header: &serde_json::Value| {
            let json = serde_json::to_vec(header).expect("header JSON");
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&(json.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&json);
            bytes.push(0);
            bytes
        };
        let parse = |bytes: &[u8]| -> serde_json::Value {
            let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
            serde_json::from_slice(&bytes[4..4 + len]).expect("patched header parses")
        };
        let first = parse(&patch_preview_header(raw(&header), &cc));
        assert_eq!(first["cc"][0]["id"], "xform.tx");
        assert_eq!(first["cc"][0]["value"], 0.25);
        let raw2 = raw(&first);
        assert_eq!(
            patch_preview_header(raw2.clone(), &cc),
            raw2,
            "a second frame with no new write passes through untouched"
        );

        // A new value echoes again; clearing the live write releases the override.
        cc.set_live_param("xform.tx", 0.5);
        let reecho = parse(&patch_preview_header(raw(&header), &cc));
        assert_eq!(reecho["cc"][0]["value"], 0.5);
        cc.clear_live_params();
        assert!(
            engine.cc_override_request(&req).is_none(),
            "clearing the live write returns the preview to the document values"
        );
        assert!(!cc.has_overrides());
    }

    /// The preview render tick applies the CC bindings to the request's registry
    /// values: the rebuilt graph equals `rack_graph` with the overridden value, and the
    /// request is fast-seeked while the CC stream is live.
    #[test]
    fn cc_override_request_rebuilds_the_rack_graph_from_cc_values() {
        let cc = CcRuntime::new();
        cc.set_bindings(vec![CcBinding::new(74, "xform.tx")])
            .expect("valid bindings");
        cc.tap().absorb(&cc_msg(0, 74, 127));
        let mut engine = Engine::new();
        engine.cc = Some(cc);

        let base_values: BTreeMap<String, f64> = params::default_values().into_iter().collect();
        let source = RackSource::Text {
            text: "OWB".to_string(),
            height: 1.0,
        };
        let mut req = req(test_graph("text", "HI"));
        req.cc_apply = true;
        req.cc_values = Some(base_values.clone());
        req.cc_source = Some(source.clone());
        req.cc_mix = None;

        let out = engine
            .cc_override_request(&req)
            .expect("the override applies once a CC was seen");
        let spec = params::spec("xform.tx").expect("xform.tx spec");
        let mut overridden = base_values.clone();
        overridden.insert("xform.tx".to_string(), owb_params::resolve(spec, spec.max));
        let want = owb_project::rack::rack_graph(&owb_project::rack::RackRequest {
            source: source.clone(),
            values: overridden,
            frame: 0,
            samples: req.samples,
            fs: req.stream_fs,
            bpm: req.bpm.unwrap_or(120.0),
            mix: None,
            tap_modulators: Vec::new(),
            motion_tracks: None,
        })
        .expect("the rack graph builds")
        .to_json()
        .expect("graph JSON");
        assert_eq!(out.graph, want);
        assert!(out.fast_seek, "a live CC stream fast-seeks");
        assert!(!out.cc_apply, "the override is applied once");

        // No CC has been seen for a fresh binding -> the request is unchanged.
        let empty = CcRuntime::new();
        empty
            .set_bindings(vec![CcBinding::new(74, "xform.tx")])
            .expect("valid bindings");
        let mut engine = Engine::new();
        engine.cc = Some(empty);
        assert!(engine.cc_override_request(&req).is_none());
    }

    /// A CC bound to a mixer row moves the preview frame the way it moves the play
    /// thread: `cc_override_request` recomputes `mix_shape` / `mix_music` from the
    /// overridden registry values instead of forwarding the snapshot's stale pairs.
    #[test]
    fn cc_override_request_recomputes_the_mix_gains_from_the_overridden_values() {
        let cc = CcRuntime::new();
        let bindings = vec![CcBinding::new(74, "mix.gain_a")];
        cc.set_bindings(bindings.clone()).expect("valid bindings");
        cc.tap().absorb(&cc_msg(0, 74, 64));
        let base_values: BTreeMap<String, f64> = params::default_values().into_iter().collect();
        // The value the override resolves, computed independently.
        let mut overridden = base_values.clone();
        apply_cc_overrides(&mut overridden, &bindings, cc.tap());
        assert_ne!(
            overridden.get("mix.gain_a"),
            base_values.get("mix.gain_a"),
            "the CC must move mix.gain_a for this test to bite"
        );
        let want = owb_project::rack::mix_gains(&overridden, false);

        let mut engine = Engine::new();
        engine.cc = Some(cc);
        let mut req = req(test_graph("text", "HI"));
        req.cc_apply = true;
        req.cc_values = Some(base_values);
        req.cc_source = Some(RackSource::Text {
            text: "OWB".to_string(),
            height: 1.0,
        });
        req.cc_mix = Some(owb_project::rack::RackMix {
            source: MixSource::None,
            path: None,
            device: None,
            mute: false,
        });
        req.mix_shape = Some([1.0, 1.0]);
        req.mix_music = Some([0.0, 0.0]);

        let out = engine
            .cc_override_request(&req)
            .expect("the override applies once a CC was seen");
        assert_eq!(out.mix_shape, Some(want.shape));
        assert_eq!(out.mix_music, Some(want.music));
        assert_ne!(
            out.mix_shape,
            Some([1.0, 1.0]),
            "the stale snapshot pair must not be forwarded"
        );
    }

    /// A `.json` Rack save still writes the bare graph (nodes + edges only, no `.osc`
    /// format tag and no mixer block).
    #[test]
    fn bare_json_save_writes_graph_json_without_a_mix_block() {
        let dir = std::env::temp_dir().join(format!("owb-gui-json-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("rack.json");
        save_project(path.to_str().unwrap().to_string(), test_graph("text", "HI"))
            .expect("the bare graph saves");
        let text = fs::read_to_string(&path).expect("the graph is readable");
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert!(parsed.get("nodes").is_some() && parsed.get("edges").is_some());
        assert!(
            parsed.get("format").is_none(),
            "bare graph JSON carries no .osc format tag"
        );
        assert!(
            parsed.get("mix").is_none(),
            "bare graph JSON carries no mixer block"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// R15: `downsample_energy` tiles the source rows/columns exactly for a non-integer
    /// ratio, so a constant 1.0 buffer averages to exactly 1.0 in every cell (a boundary
    /// row used to be counted in two cells).
    #[test]
    fn downsample_energy_tiles_non_integer_ratios_exactly() {
        for (src, dst) in [(300usize, 256usize), (512, 384), (512, 256), (1024, 256)] {
            let energy = vec![1.0f64; src * src];
            let small = downsample_energy(&energy, src, dst);
            assert_eq!(small.len(), dst * dst, "{src}->{dst} output size");
            for (i, value) in small.iter().enumerate() {
                assert!(
                    (value - 1.0).abs() < 1e-12,
                    "cell {i} of {src}->{dst} averaged {value}: a boundary row was double-counted"
                );
            }
            let sum: f64 = small.iter().sum();
            assert!(
                (sum - (dst * dst) as f64).abs() < 1e-9,
                "{src}->{dst}: total {sum} is not the source area"
            );
        }
        // An equal raster is returned unchanged.
        let same = vec![0.5f64; 16];
        assert_eq!(downsample_energy(&same, 4, 4), same);
    }

    /// R16: `ProfileInfo` is camelCase on the wire (`phosphorTauMs`), like every other
    /// payload struct, and `boot_info` serialises it that way.
    #[test]
    fn boot_info_profiles_serialise_camel_case() {
        let info = boot_info();
        assert!(!info.profiles.is_empty());
        assert!(!info.modules.is_empty());
        let json = serde_json::to_value(&info).expect("boot info serialises");
        let profile = &json["profiles"][0];
        assert!(
            profile.get("phosphorTauMs").is_some(),
            "missing phosphorTauMs: {profile}"
        );
        assert!(
            profile.get("phosphor_tau_ms").is_none(),
            "the snake_case field leaked: {profile}"
        );
        assert!(profile.get("name").is_some());
        assert!(json.get("profileLog").is_some(), "BootInfo is camelCase");
    }

    /// R17: `ensure_extension` appends the requested extension only when the picked name
    /// has none (GTK returns an extensionless name as typed).
    #[test]
    fn ensure_extension_appends_only_a_missing_extension() {
        assert_eq!(ensure_extension("frame", "png"), "frame.png");
        assert_eq!(
            ensure_extension("/tmp/out/frame", "owb"),
            "/tmp/out/frame.owb"
        );
        assert_eq!(ensure_extension("frame.png", "png"), "frame.png");
        assert_eq!(
            ensure_extension("frame.json", "png"),
            "frame.json",
            "an existing suffix is kept"
        );
        assert_eq!(
            ensure_extension("frame", ""),
            "frame",
            "no extension requested"
        );
        assert_eq!(
            ensure_extension("frame", ".png"),
            "frame.png",
            "a leading dot is not doubled"
        );
        assert_eq!(
            ensure_extension("dir.v1/frame", "png"),
            "dir.v1/frame.png",
            "dots in the directory do not count"
        );
        assert_eq!(ensure_extension("", "png"), "");
    }

    // ---- missing coverage from the audit's coverage map -----------------------------------

    /// `resolve_trigger` (the `project_trigger` wiring point): next/prev/goto with wrap and
    /// loop, hold/resume, and the `scene`/`param` rows that are not playhead moves.
    #[test]
    fn resolve_trigger_wraps_loops_holds_and_rejects_scene_param() {
        let text = fs::read_to_string(showcase_path()).expect("the showcase is readable");
        let mut looping = parse_project(&text).expect("the showcase parses");
        looping.looping = true;
        let mut once = looping.clone();
        once.looping = false;
        let next = Trigger::new(TriggerOn::Note(60), TriggerAction::Next);
        let prev = Trigger::new(TriggerOn::Note(59), TriggerAction::Prev);

        // next: cue 0 -> cue 1 (starts at beat 4).
        let out = resolve_trigger(&looping, 0.5, &next).unwrap();
        assert_eq!(out.kind, "play");
        assert_eq!(out.beat, Some(4.0));
        assert_eq!(out.cue_index, Some(1));

        // next from the last cue wraps to 0 when looping, holds the end otherwise.
        let last_beat = looping.total_beats() - 0.5;
        let wrapped = resolve_trigger(&looping, last_beat, &next).unwrap();
        assert_eq!(wrapped.beat, Some(0.0));
        assert_eq!(wrapped.cue_index, Some(0));
        let held_end = resolve_trigger(&once, last_beat, &next).unwrap();
        assert_eq!(held_end.beat, Some(once.total_beats()));
        assert_eq!(held_end.cue_index, Some(once.cues.len() - 1));

        // prev restarts the current cue when past its first beat, else goes to the previous.
        let restart = resolve_trigger(&looping, 5.5, &prev).unwrap();
        assert_eq!(restart.beat, Some(4.0));
        assert_eq!(restart.cue_index, Some(1));
        let back = resolve_trigger(&looping, 5.0, &prev).unwrap();
        assert_eq!(back.beat, Some(0.0));
        assert_eq!(back.cue_index, Some(0));
        // prev from cue 0 wraps to the last cue when looping, stays at 0 otherwise.
        let wrap_prev = resolve_trigger(&looping, 0.5, &prev).unwrap();
        assert_eq!(wrap_prev.cue_index, Some(looping.cues.len() - 1));
        assert_eq!(
            wrap_prev.beat,
            Some(looping.cue_start_beats(looping.cues.len() - 1))
        );
        let stay = resolve_trigger(&once, 0.5, &prev).unwrap();
        assert_eq!(stay.cue_index, Some(0));
        assert_eq!(stay.beat, Some(0.0));

        // goto by index and by name; an unknown target is an error.
        let goto = Trigger::new(TriggerOn::Cc(21), TriggerAction::Goto(CueRef::Index(5)));
        let out = resolve_trigger(&looping, 0.0, &goto).unwrap();
        assert_eq!(out.beat, Some(36.0));
        assert_eq!(out.cue_index, Some(5));
        let by_name = Trigger::new(
            TriggerOn::Cc(22),
            TriggerAction::Goto(CueRef::Name("crystal".into())),
        );
        let out = resolve_trigger(&looping, 0.0, &by_name).unwrap();
        assert_eq!(out.cue_index, Some(4));
        assert_eq!(out.beat, Some(28.0));
        let bad = Trigger::new(TriggerOn::Cc(23), TriggerAction::Goto(CueRef::Index(99)));
        let err = resolve_trigger(&looping, 0.0, &bad).expect_err("goto names no cue");
        assert!(err.contains("cue"), "{err}");
        let bad_name = Trigger::new(
            TriggerOn::Cc(24),
            TriggerAction::Goto(CueRef::Name("nope".into())),
        );
        assert!(resolve_trigger(&looping, 0.0, &bad_name).is_err());

        // hold/resume freeze/continue at the beat, naming the cue there.
        let hold = Trigger::new(TriggerOn::Cc(25), TriggerAction::Hold);
        let out = resolve_trigger(&looping, 5.25, &hold).unwrap();
        assert_eq!(out.kind, "hold");
        assert_eq!(out.beat, Some(5.25));
        assert_eq!(out.cue_index, Some(1));
        let resume = Trigger::new(TriggerOn::Cc(26), TriggerAction::Resume);
        let out = resolve_trigger(&looping, 5.25, &resume).unwrap();
        assert_eq!(out.kind, "resume");
        assert_eq!(out.beat, Some(5.25));

        // scene/param rows are not playhead actions: the error says so.
        let scene = Trigger::new(TriggerOn::Note(36), TriggerAction::Scene("intro".into()));
        let err = resolve_trigger(&looping, 0.0, &scene).expect_err("scene is not a playhead move");
        assert!(err.contains("not a playhead action"), "{err}");
        let param = Trigger::new(
            TriggerOn::Cc(22),
            TriggerAction::Param(ParamAction::new("warp.amount")),
        );
        let err = resolve_trigger(&looping, 0.0, &param).expect_err("param is not a playhead move");
        assert!(err.contains("not a playhead action"), "{err}");
    }

    /// `project_trigger` through the worker job: the open project resolves a trigger row,
    /// and with no project open the job answers with an error.
    #[test]
    fn project_trigger_job_resolves_against_the_open_project() {
        let handle = EngineHandle::start();
        let err = roundtrip(handle.sender().unwrap(), Duration::from_secs(30), |reply| {
            Job::ProjectTrigger {
                beat: 0.0,
                trigger: Trigger::new(TriggerOn::Note(60), TriggerAction::Next),
                reply,
            }
        })
        .expect("the worker answers")
        .expect_err("no project is open yet");
        assert!(err.contains("no project open"), "{err}");

        roundtrip(handle.sender().unwrap(), Duration::from_secs(60), |reply| {
            Job::ProjectOpen(live_path(), reply)
        })
        .expect("the worker answers")
        .expect("the showcase opens");

        let outcome = roundtrip(handle.sender().unwrap(), Duration::from_secs(30), |reply| {
            Job::ProjectTrigger {
                beat: 0.0,
                trigger: Trigger::new(TriggerOn::Note(60), TriggerAction::Next),
                reply,
            }
        })
        .expect("the worker answers")
        .expect("the trigger resolves against the open showcase");
        assert_eq!(outcome.kind, "play");
        assert_eq!(outcome.beat, Some(4.0));
        assert_eq!(outcome.cue_index, Some(1));
    }

    /// A document whose trigger rows carry `quantise` / `scene` / `param` (R1, backend
    /// half): resending the rows the document reported leaves them identical on disk.
    const RICH_TRIGGER_PROJECT: &str = r#"{
        "format": "owb.project/1",
        "name": "rich-triggers",
        "bpm": 120.0,
        "loop": true,
        "settings": { "resolution": 1600, "preview_resolution": 256 },
        "oscillations": [
            { "name": "a", "graph": {
                "nodes": [{"id": "t", "kind": "text", "params": [], "text": "A"},
                          {"id": "s", "kind": "scan", "params": [0.0]}],
                "edges": [{"from": [0, 0], "to": [1, 0]}] } }
        ],
        "scenes": [ { "name": "intro", "params": { "look.exposure": 2.0 } } ],
        "cues": [ { "oscillation": "a", "length_beats": 4.0 } ],
        "triggers": [
            { "on": {"note": 36}, "action": "scene", "scene": "intro", "quantise": "next_bar" },
            { "on": {"cc": 22}, "action": "param", "id": "warp.amount", "value": 0.5, "quantise": "next_beat" },
            { "on": {"note": 60}, "action": "next" },
            { "on": {"note": 37}, "action": "goto", "cue": "a", "quantise": "now" }
        ]
    }"#;

    /// `project_transport` is the preview-only bpm/loop override: it refuses with no
    /// document open instead of panicking or touching a project.
    #[test]
    fn project_transport_refuses_without_an_open_document() {
        let mut engine = Engine::new();
        let err = engine
            .project_transport(120.0, true)
            .expect_err("no document open");
        assert!(err.contains("no document"), "{err}");
    }

    #[test]
    fn project_save_keeps_rich_trigger_rows() {
        let dir = issue_90_dir("triggers");
        let path = dir.join("rich.owb");
        fs::write(&path, RICH_TRIGGER_PROJECT).expect("write the document");
        let mut e = Engine::new();
        let doc = e
            .project_open(path.to_str().unwrap())
            .expect("the document opens");
        assert_eq!(doc.triggers.len(), 4);
        assert_eq!(doc.triggers[0].action, TriggerAction::Scene("intro".into()));
        assert_eq!(doc.triggers[0].quantise, Some(Quantise::NextBar));
        assert!(
            matches!(&doc.triggers[1].action, TriggerAction::Param(p) if p.id == "warp.amount"),
            "the param row keeps its id: {:?}",
            doc.triggers[1].action
        );
        assert_eq!(doc.triggers[1].quantise, Some(Quantise::NextBeat));
        assert_eq!(doc.triggers[3].quantise, Some(Quantise::Now));

        // Resend the rows exactly as the document reported them.
        let edits = ProjectEdits {
            triggers: Some(doc.triggers.clone()),
            ..Default::default()
        };
        let saved = e
            .project_save(path.to_str().unwrap(), &edits)
            .expect("the rows save");
        assert_eq!(
            saved.triggers, doc.triggers,
            "every trigger row must round-trip unchanged"
        );

        let text = fs::read_to_string(&path).expect("the saved file is readable");
        let parsed = parse_project(&text).expect("the saved file parses");
        assert_eq!(parsed.triggers, doc.triggers, "the file keeps the rows");
        assert!(
            text.contains("\"quantise\": \"next_bar\""),
            "quantise kept on disk"
        );
        assert!(
            text.contains("\"action\": \"scene\""),
            "scene row kept on disk"
        );
        assert!(
            text.contains("\"action\": \"param\""),
            "param row kept on disk"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// R7 (C3 backend half): a project frame rendered through `project_frame_raw` becomes
    /// the export raster with its own scanner frame index, so a Show export writes that
    /// frame — not the Rack's last frame — and a pinned export of the old Rack index is
    /// refused.
    #[test]
    fn project_frame_exports_the_show_frame() {
        let mut e = Engine::new();
        // A Rack frame first: the export slots hold frame 3 of the editor's graph.
        let mut q = req(test_graph("text", "HI"));
        q.frame = 3;
        let rack = e.render(&q).unwrap();
        assert_eq!(rack.frame_index, 3);

        e.project_open(showcase_path().to_str().unwrap())
            .expect("the showcase opens");
        let payload = e
            .project_frame_raw(&project_req(0.5))
            .expect("the beat renders");
        let (meta, pixels) = split_raw(&payload);
        let beat_frame = meta["frameIndex"]
            .as_u64()
            .expect("meta carries frameIndex");
        assert_eq!(meta["width"], 128u32);
        assert_ne!(
            beat_frame, 3,
            "the project beat's scanner index differs from the Rack frame's"
        );

        let path =
            std::env::temp_dir().join(format!("owb-gui-test-show-png-{}.png", std::process::id()));
        let _ = fs::remove_file(&path);

        // The Rack frame is no longer the held raster: exporting as frame 3 is refused and
        // writes nothing.
        let err = e
            .save_last_png_for(path.to_str().unwrap(), Some(3))
            .expect_err("the Show frame replaced the Rack's");
        assert!(err.contains("frame 3"), "{err}");
        assert!(!path.exists(), "the refused export wrote a file");

        // Pinned to the Show frame's own index, the export writes exactly that frame.
        e.save_last_png_for(path.to_str().unwrap(), Some(beat_frame))
            .expect("the Show frame exports");
        let png = fs::read(&path).expect("the exported PNG is readable");
        assert_eq!(
            png,
            encode_png_rgb(128, &pixels).expect("the reference PNG encodes"),
            "the exported PNG bytes must be the Show frame"
        );
        let _ = fs::remove_file(&path);
    }

    /// A 24-bit stereo WAV at `rate`: both channels `(i % 97) / 128 - 0.5`.
    fn write_bed_wav(path: &Path, rate: u32, pairs: usize) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: rate,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).expect("create the bed");
        let scale = 8_388_608.0f32;
        for i in 0..pairs {
            let v = ((i % 97) as f32) / 128.0 - 0.5;
            w.write_sample((v * scale).round() as i32).unwrap();
            w.write_sample((v * scale).round() as i32).unwrap();
        }
        w.finalize().expect("finalise the bed");
    }

    fn bed_value(i: usize) -> f32 {
        ((i % 97) as f32) / 128.0 - 0.5
    }

    /// The GUI live twin of `owb project play --music`: the bed is summed into every frame
    /// with the offline rule (frame k = bed samples k·n .. k·n+n, shape·gs + music·gm).
    #[test]
    fn live_runner_sums_a_music_bed_into_the_frames() {
        let path = live_path();
        let bed = std::env::temp_dir().join(format!(
            "owb-gui-live-bed-{}.wav",
            std::process::id()
        ));
        write_bed_wav(&bed, 96_000, 4_000);
        let options = LiveOptions {
            dry: true,
            music: Some(bed.to_string_lossy().into_owned()),
            mix_shape: Some([0.0, 0.0]),
            mix_music: Some([1.0, 1.0]),
            ..LiveOptions::default()
        };
        let mut runner = LiveRunner::prepare(&path, &options).expect("the run prepares");
        runner.start_transport();
        let dt = runner.dt;
        let n = runner.n as usize;
        let f0 = runner
            .turn(0.0)
            .expect("frame 0 renders")
            .expect("a beat at t = 0");
        runner.advance(dt);
        let f1 = runner.turn(dt).expect("frame 1 renders").expect("a beat");

        // Shape gain 0: the frame is the bed alone, frame k from bed pair k·n.
        for i in 0..8 {
            assert!(
                (f0.xy[2 * i] - bed_value(i)).abs() < 1e-6,
                "frame 0 pair {i}: {} != {}",
                f0.xy[2 * i],
                bed_value(i)
            );
            assert!(
                (f1.xy[2 * i] - bed_value(n + i)).abs() < 1e-6,
                "frame 1 pair {i} comes from bed pair n + i"
            );
        }
        let _ = std::fs::remove_file(&bed);

        // A missing bed is refused at prepare, before any device or transport.
        let bad = LiveOptions {
            dry: true,
            music: Some("/nonexistent/owb-gui-bed-missing.wav".to_string()),
            ..LiveOptions::default()
        };
        assert!(LiveRunner::prepare(&path, &bad).is_err());
        // mixMusic without music is refused too.
        let orphan = LiveOptions {
            dry: true,
            mix_music: Some([1.0, 1.0]),
            ..LiveOptions::default()
        };
        assert!(LiveRunner::prepare(&path, &orphan).is_err());
    }

    /// One frame bus on the show side (issue #36): every turn publishes the post-mix
    /// frame the device is fed — the same `xy` the caller writes to the sink, the frame
    /// index, the gains echo the mixer applied and the frame's own beat. The block is
    /// what the preview draws instead of evaluating the document at the polled beat.
    #[test]
    fn live_runner_publishes_the_post_mix_block_on_the_bus() {
        let path = live_path();
        let bed = std::env::temp_dir().join(format!(
            "owb-gui-live-bus-bed-{}.wav",
            std::process::id()
        ));
        write_bed_wav(&bed, 96_000, 4_000);
        let options = LiveOptions {
            dry: true,
            music: Some(bed.to_string_lossy().into_owned()),
            mix_shape: Some([0.0, 0.0]),
            mix_music: Some([0.5, 0.25]),
            ..LiveOptions::default()
        };
        let mut runner = LiveRunner::prepare(&path, &options).expect("the run prepares");
        let bus = FrameBus::new();
        runner.set_bus(bus.clone());
        runner.start_transport();
        let dt = runner.dt;
        let f0 = runner
            .turn(0.0)
            .expect("frame 0 renders")
            .expect("a beat at t = 0");
        let published = bus.latest().expect("the turn publishes the block");
        assert_eq!(published.seq, 1);
        assert_eq!(published.frame, 0, "the producer's frame index");
        assert_eq!(published.n, f0.n);
        assert_eq!(published.fs, LIVE_FS);
        assert_eq!(
            published.xy, f0.xy,
            "the block is the sample slice the sink is fed (bed summed, gains applied)"
        );
        assert_eq!(
            published.gains,
            [0.0, 0.0, 0.5, 0.25],
            "the gains echo is the mixer's own pair"
        );
        assert_eq!(published.beat, 0.0);

        runner.advance(dt);
        let f1 = runner.turn(dt).expect("frame 1 renders").expect("a beat");
        let next = bus.latest().expect("frame 1 publishes");
        assert_eq!(next.seq, 2, "a new block per turn");
        assert_eq!(next.frame, 1);
        assert_eq!(next.xy, f1.xy);
        assert!(next.beat > 0.0, "the block carries the frame's own beat");
        // A reader in order sees both frames: one publish per turn.
        assert_eq!(bus.next_after(0).expect("first").frame, 0);
        assert_eq!(bus.next_after(1).expect("second").frame, 1);
        let _ = std::fs::remove_file(&bed);
    }

    /// The GUI live run's audio tap: the music bed (pre-mix) is the live music input. One
    /// tap frame per video frame latches the document's `tap_modulators` (`Layer::Track`)
    /// and fires the project's `audio` trigger rows — the app-side twin of the CLI dry-run
    /// test `live_dry_music_bed_drives_the_tap_modulators_and_audio_rows`.
    #[test]
    fn live_runner_drives_the_tap_from_the_music_bed() {
        use owb_graph::{Graph, Node};
        use owb_project::{
            to_project_json, AudioBand, AudioKind, AudioTrigger, Cue, Oscillation, Project,
            TapFeature, TapModulator, Transition, Trigger, TriggerAction, TriggerOn,
        };

        // text -> fit -> scan, one 4-beat cue; `fit.margin` follows the high band and a
        // high-band onset row jumps to the next cue.
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text("A"));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![1_600.0]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));
        let mut p = Project::new("live-tap");
        p.bpm = 120.0;
        p.oscillations = vec![Oscillation::new("a", g)];
        p.cues = vec![Cue::new("a", 4.0, Transition::cut())];
        p.tap_modulators = vec![TapModulator {
            target: "fit.margin".into(),
            feature: TapFeature::High,
            amount: 1.0,
            offset: 0.0,
        }];
        p.triggers = vec![Trigger::new(
            TriggerOn::Audio(AudioTrigger {
                kind: AudioKind::Onset,
                band: Some(AudioBand::High),
                threshold: 0.05,
            }),
            TriggerAction::Next,
        )];
        let project_path = std::env::temp_dir().join(format!(
            "owb-gui-live-tap-{}.owb",
            std::process::id()
        ));
        fs::write(
            &project_path,
            to_project_json(&p).expect("the fixture serialises"),
        )
        .expect("write the fixture");

        // A 96 kHz bed: one 2 kHz click burst at sample 4000 (frame 2 at n = 1600, 60 fps),
        // silence elsewhere.
        let bed = std::env::temp_dir().join(format!(
            "owb-gui-live-tap-bed-{}.wav",
            std::process::id()
        ));
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 96_000,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&bed, spec).expect("create the tap bed");
        let scale = 8_388_608.0f64;
        for i in 0..8 * 1_600usize {
            let mut s = 0.0f64;
            if (4_000..5_440).contains(&i) {
                let t = (i - 4_000) as f64 / 96_000.0;
                s = 0.9 * (-t / 0.004).exp() * (2.0 * std::f64::consts::PI * 2_000.0 * t).sin();
            }
            let sample = (s * scale).round() as i32;
            w.write_sample(sample).unwrap();
            w.write_sample(sample).unwrap();
        }
        w.finalize().expect("finalise the tap bed");

        let options = LiveOptions {
            dry: true,
            music: Some(bed.to_string_lossy().into_owned()),
            ..LiveOptions::default()
        };
        let mut runner = LiveRunner::prepare(project_path.to_str().unwrap(), &options)
            .expect("the run prepares");
        runner.start_transport();
        let dt = runner.dt;
        assert_eq!(runner.tap_frames, 0);

        let mut margins = Vec::new();
        for k in 0..4 {
            runner
                .turn(k as f64 * dt)
                .expect("the frame renders")
                .expect("a beat");
            runner.advance(dt);
            margins.push(runner.show.trigger_engine().param_value("fit.margin"));
        }
        assert_eq!(runner.tap_frames, 4, "one tap frame per video frame");
        assert_eq!(
            margins[0],
            Some(0.0),
            "silence latches the modulator's minimum"
        );
        assert_eq!(margins[1], Some(0.0));
        let click_margin = margins[2].expect("the click frame latched a value");
        assert!(
            click_margin > 0.0,
            "the click's high-band RMS drives fit.margin: {click_margin}"
        );
        assert!(
            runner
                .show
                .control_log()
                .iter()
                .any(|event| event.source == "audio"),
            "the band-scoped high onset row fired from the bed"
        );

        let _ = fs::remove_file(&project_path);
        let _ = fs::remove_file(&bed);
    }

    /// The preview pane draws the post-mix signal: `project_render` with `music` sums the
    /// live bed slice (frame k = `mixFrame`) into the frame before the tube.
    #[test]
    fn project_render_preview_draws_the_post_mix_signal() {
        let path = showcase_path();
        let mut e = Engine::new();
        e.project_open(path.to_str().unwrap())
            .expect("the showcase opens");
        let bed = std::env::temp_dir().join(format!(
            "owb-gui-preview-bed-{}.wav",
            std::process::id()
        ));
        write_bed_wav(&bed, 96_000, 5_000);

        // The payload is `[u32 meta length][meta JSON][RGB image]` and the meta carries
        // timings (`total_ms`, `eval_ms`, `crt_ms`), so compare the image bytes only.
        fn image_of(payload: &[u8]) -> &[u8] {
            let n = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
            &payload[4 + n..]
        }

        let plain_payload = e.project_frame_raw(&project_req(0.0)).expect("plain render");
        let plain = image_of(&plain_payload);
        let mut req = project_req(0.0);
        req.music = Some(bed.to_string_lossy().into_owned());
        req.mix_frame = Some(0);

        // Music gain 0: the same shape-only picture.
        req.mix_shape = Some([1.0, 1.0]);
        req.mix_music = Some([0.0, 0.0]);
        let zero = e.project_frame_raw(&req).expect("music gain 0 render");
        assert_eq!(
            image_of(&zero),
            plain,
            "music gain 0 leaves the shape frame"
        );

        // Shape 0, music 1: the bed alone — a different picture.
        req.mix_shape = Some([0.0, 0.0]);
        req.mix_music = Some([1.0, 1.0]);
        let bed_only = e.project_frame_raw(&req).expect("bed-only render");
        assert_ne!(
            image_of(&bed_only),
            plain,
            "the preview draws the post-mix signal, not the shape"
        );

        // Both at unity: a third picture.
        req.mix_shape = Some([1.0, 1.0]);
        let both = e.project_frame_raw(&req).expect("mixed render");
        assert_ne!(image_of(&both), plain);
        assert_ne!(image_of(&both), image_of(&bed_only));

        // A bad bed path is an error, not a blank frame.
        req.music = Some("/nonexistent/owb-preview-bed.wav".to_string());
        assert!(e.project_frame_raw(&req).is_err());
        let _ = std::fs::remove_file(&bed);
    }

    fn rack_request_with_motion(preset: f64, frame: u64) -> owb_project::rack::RackRequest {
        use owb_project::rack::{RackRequest, RackSource};
        let mut values: std::collections::BTreeMap<String, f64> =
            crate::params::default_values().into_iter().collect();
        values.insert("motion.preset".into(), preset);
        values.insert("motion.amp".into(), 0.76);
        values.insert("motion.period_beats".into(), 2.0);
        values.insert("motion.phase".into(), 0.0);
        RackRequest {
            source: RackSource::Text {
                text: "OWB".into(),
                height: 1.0,
            },
            values,
            frame,
            samples: 400,
            fs: 96_000.0,
            bpm: 120.0,
            mix: None,
            tap_modulators: Vec::new(),
            motion_tracks: None,
        }
    }

    /// The engine-side motion path (static graph + `motion*` request fields) must render
    /// byte-identical frames to the old baked path (`rack_graph` evaluated at the frame's
    /// beat) for every preset formula family: sine (sway/orbit/pulse), ramp (spin/tumble)
    /// and `Set` (flip).
    #[test]
    fn engine_motion_matches_the_baked_rack_graph() {
        for &(name, idx) in &[
            ("sway", 1.0),
            ("spin_x", 2.0),
            ("tumble", 5.0),
            ("orbit", 6.0),
            ("pulse", 8.0),
            ("flip_x", 10.0),
        ] {
            for &frame in &[0u64, 7, 45] {
                let baked_graph =
                    owb_project::rack::rack_graph(&rack_request_with_motion(idx, frame))
                        .unwrap()
                        .to_json()
                        .unwrap();
                let mut baked = Engine::new();
                let mut q = req(baked_graph);
                q.frame = frame;
                let a = baked.render(&q).unwrap();

                let static_graph = owb_project::rack::rack_graph(&rack_request_with_motion(0.0, 0))
                    .unwrap()
                    .to_json()
                    .unwrap();
                let mut perf = Engine::new();
                let mut q2 = req(static_graph);
                q2.frame = frame;
                q2.motion_preset = Some(idx);
                q2.motion_amp = Some(0.76);
                q2.motion_period_beats = Some(2.0);
                q2.motion_phase = Some(0.0);
                q2.bpm = Some(120.0);
                let b = perf.render(&q2).unwrap();
                assert_eq!(
                    a.png_base64, b.png_base64,
                    "{name} frame {frame}: engine motion differs from the baked rack_graph"
                );
            }
        }
    }

    /// Playing a motion preset keeps the plan and simulator history: frames 1.. must
    /// advance one frame (no replay), and only a motion parameter edit rewinds.
    #[test]
    fn engine_motion_playback_never_replays_history() {
        let static_graph = owb_project::rack::rack_graph(&rack_request_with_motion(0.0, 0))
            .unwrap()
            .to_json()
            .unwrap();
        let mut e = Engine::new();
        let mut q = req(static_graph);
        q.motion_preset = Some(6.0);
        q.motion_amp = Some(0.76);
        q.motion_period_beats = Some(2.0);
        q.motion_phase = Some(0.0);
        q.bpm = Some(120.0);
        for frame in 0..10u64 {
            q.frame = frame;
            let out = e.render(&q).unwrap();
            if frame > 0 {
                assert!(
                    out.advance_ms < 1.0,
                    "frame {frame} replayed {:.1} ms with motion active",
                    out.advance_ms
                );
            }
        }
        // A motion parameter change is an animation change: rewind and replay history
        // (the paused edit path), so the paused picture reflects the new motion.
        q.frame = 9;
        q.motion_preset = Some(2.0);
        let rewound = e.render(&q).unwrap();
        assert!(rewound.advance_ms > 0.0);
    }

    /// Issue #67: applying an edited `custom` motion track to a held frame redraws it.
    /// The tracks are evaluated into the transform every frame, but neither cache key
    /// (`anim_key`, `sim_key`) carried them, so the Motion sheet's Apply re-rendered the
    /// same frame and `already_current` composited the cached beam: the paused picture
    /// did not change.
    #[test]
    fn applying_a_custom_motion_track_redraws_the_held_frame() {
        let custom = params::spec("motion.preset")
            .and_then(|s| s.discrete.as_deref())
            .and_then(|labels| labels.iter().position(|label| *label == "custom"))
            .expect("motion.preset has a custom label") as f64;
        let mut e = Engine::new();
        let mut q = req(test_graph("text", "HI"));
        q.motion_preset = Some(custom);
        q.motion_amp = Some(0.1);
        q.motion_period_beats = Some(2.0);
        q.motion_phase = Some(0.0);
        q.bpm = Some(120.0);
        q.motion_tracks = Some(Vec::new());
        let before = e.render(&q).unwrap();
        // The identical request again composites the held frame from the cached beam.
        let cached = e.render(&q).unwrap();
        assert_eq!(before.png_base64, cached.png_base64);

        // A `xform.rz` keyframe track that is non-zero at t = 0 (the issue's repro: Apply
        // on a held frame commits the bundle and re-renders the same frame).
        use owb_control::modulate::{Ease as ModEase, Keyframe, Keyframes};
        use owb_project::motion::{TrackMode, TrackSource};
        q.motion_tracks = Some(vec![MotionTrack {
            target: "xform.rz".into(),
            source: TrackSource::Keyframes(Keyframes::new(vec![
                Keyframe {
                    t: 0.0,
                    value: 10.0,
                    ease: ModEase::Linear,
                },
                Keyframe {
                    t: 1.0,
                    value: 200.0,
                    ease: ModEase::Linear,
                },
            ])),
            amount: 1.0,
            offset: 0.0,
            period_beats: 2.0,
            phase: 0.0,
            mode: TrackMode::Add,
        }]);
        let after = e.render(&q).unwrap();
        assert_eq!(after.frame_index, 0, "the held frame is still frame 0");
        assert_ne!(
            before.png_base64, after.png_base64,
            "applying a t=0 motion track left the held frame unchanged"
        );
        // Unchanged tracks keep the cached held frame.
        let again = e.render(&q).unwrap();
        assert_eq!(after.png_base64, again.png_base64);
    }

    /// The one frame bus on the Rack side (issue #36): `Engine::preview_live_frame`
    /// draws the play thread's post-mix block — `xy`, frame index, gains echo, beat —
    /// with no graph evaluation, through the Rack's **own** tube (`self.sim`), so a
    /// paused frame at the block's index is already current and replays nothing. A
    /// malformed block is refused rather than padded.
    #[test]
    fn live_preview_frame_draws_the_block_through_the_rack_tube() {
        let mut engine = Engine::new();
        let mut r = req(test_graph("text", "HI"));
        r.preview = true;
        r.preview_resolution = Some(128);
        // Warm the plan on the graph path first: the first `render_frame` compiles the
        // plan and drops the simulator history by design (`ensure_plan`), so the tube
        // comparison below is about the tube, not about that compile.
        let mut warm = r.clone();
        warm.frame = 0;
        engine.render_frame(&warm, true).expect("the warm frame renders");
        let n = 160u32;
        let circle: Vec<f32> = (0..n)
            .flat_map(|i| {
                let t = i as f32 / n as f32 * std::f32::consts::TAU;
                [0.7 * t.cos(), 0.7 * t.sin()]
            })
            .collect();
        let block = |frame: u64, xy: Vec<f32>| {
            FrameBlock::new(frame, n, 96_000.0, xy, [0.5, 0.5, 0.25, 0.25], 1.5)
        };
        let f0 = engine
            .preview_live_frame(&block(1, circle.clone()), &r, 128)
            .expect("the live frame renders");
        assert_eq!((f0.width, f0.height), (128, 128));
        assert!(f0.rgb, "the live preview is an RGB8 raster");
        assert_eq!(f0.frame_index, 1, "the block's own frame index");
        assert_eq!(f0.frame_n, n);
        assert_eq!(f0.eval_ms, 0.0, "no graph evaluation for the picture");
        assert_eq!(f0.beat, 1.5, "the block's beat, not a re-derived one");
        assert_eq!(
            f0.gains,
            Some([0.5, 0.5, 0.25, 0.25]),
            "the gains echo rides the block"
        );
        assert_eq!(f0.bytes.len(), 3 * 128 * 128);
        assert!(
            f0.bytes.iter().any(|b| *b > 0),
            "the mixed xy draws into the raster"
        );

        // A different xy draws a different raster: the block is what is drawn.
        let flat = vec![0.0f32; 2 * n as usize];
        let f1 = engine
            .preview_live_frame(&block(2, flat.clone()), &r, 128)
            .expect("the flat frame renders");
        assert_eq!(f1.frame_index, 2);
        assert_ne!(f0.bytes, f1.bytes, "the raster follows the mixed xy");

        // One tube: the block is deposited in the Rack's own simulator, so the graph
        // path at the block's own frame is already current — no reset, no replay.
        let resets = engine.sim_resets;
        let same = engine
            .preview_live_frame(&block(3, circle.clone()), &r, 128)
            .expect("frame 3 renders");
        assert_eq!(same.frame_index, 3);
        assert_eq!(engine.sim_resets, resets, "the live frames reset nothing");
        let mut at3 = r.clone();
        at3.frame = 3;
        let paused = engine
            .render_frame(&at3, true)
            .expect("the paused frame renders");
        assert_eq!(paused.frame_index, 3);
        assert_eq!(
            engine.sim_resets, resets,
            "the graph path reuses the tube the live frames filled"
        );
        assert_eq!(
            engine.seek_frames, 0,
            "frame 3 was already deposited by the bus: nothing to replay"
        );

        // A malformed block (too few samples for `n`) is refused, not padded.
        let err = engine
            .preview_live_frame(&block(4, flat[..4].to_vec()), &r, 128)
            .err()
            .expect("a short xy is refused");
        assert!(err.contains("live frame"), "{err}");
    }

    // ---- control recording and the jack bay (issue #24) --------------------------------

    /// A tiny recordable `.owb`: one oscillation, one 8-beat cue, one scene and two rows —
    /// note 70 fires the scene, CC 24 sets `warp.amount`. Written into a scratch dir so the
    /// live runner can open it like any document.
    fn recordable_project(tag: &str) -> std::path::PathBuf {
        let mut g = Graph::new();
        let src = g.add_node(owb_graph::Node::new("src", "text").with_text("OWB"));
        let fit = g.add_node(owb_graph::Node::new("fit", "fit").with_params(vec![0.08]));
        let scan = g.add_node(owb_graph::Node::new("scan", "scan").with_params(vec![128.0]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));

        let mut project = Project::new("record-test");
        project.bpm = 120.0;
        project.oscillations = vec![owb_project::osc::Oscillation::new("a", g)];
        project.cues = vec![Cue::new("a", 8.0, Transition::cut())];
        let mut scene = owb_project::Scene::new("intro");
        scene.oscillation = Some("a".into());
        scene.params.insert("fit.margin".into(), 0.3);
        project.scenes = vec![scene];
        project.triggers = vec![
            Trigger::new(TriggerOn::Note(70), TriggerAction::Scene("intro".into())),
            Trigger::new(
                TriggerOn::Cc(24),
                TriggerAction::Param(owb_project::ParamAction {
                    id: "warp.amount".into(),
                    value: Some(0.5),
                    range: None,
                    curve: owb_project::ParamCurve::Linear,
                }),
            ),
        ];
        let text = owb_project::to_project_json(&project).expect("the fixture is valid");
        let dir = std::env::temp_dir().join(format!("owb-gui-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create the scratch dir");
        let path = dir.join("record.owb");
        fs::write(&path, text).expect("write the fixture");
        path
    }

    /// A dry runner on the internal clock with its command channel and a take slot attached.
    fn recordable_runner(
        path: &std::path::Path,
    ) -> (LiveRunner, mpsc::Sender<LiveCommand>, Arc<Mutex<TakeSlot>>) {
        let text = path.to_str().expect("path is UTF-8").to_string();
        let mut runner = LiveRunner::prepare(
            &text,
            &LiveOptions {
                clock: Some("internal".to_string()),
                dry: true,
                ..LiveOptions::default()
            },
        )
        .expect("the fixture plays");
        let (tx, rx) = mpsc::channel();
        runner.set_commands(rx);
        let take = Arc::new(Mutex::new(TakeSlot::default()));
        runner.take_out = Some(Arc::clone(&take));
        runner.start_transport();
        (runner, tx, take)
    }

    /// Step the dry transport `frames` times, one frame period each (the `live_thread` loop
    /// without a device). At 128 samples per frame and 96 kHz a frame is 1.33 ms, so a beat at
    /// 120 bpm (`FRAMES_PER_BEAT`) is 375 of them.
    fn step_dry(runner: &mut LiveRunner, frames: u64) {
        let dt = runner.dt;
        for k in 0..frames {
            let now = k as f64 * dt;
            runner.turn(now).expect("frame");
            runner.advance(dt);
        }
    }

    /// Frames per beat for the `recordable_project` fixture: 0.5 s of 128-sample frames at
    /// 96 kHz.
    const FRAMES_PER_BEAT: u64 = 375;

    /// #24: the jack bay only fires while it is armed, and an armed fire lands the row's
    /// action on the run's quantise — the scene trigger now has a producer in the live run
    /// (the runtime is a `ShowRuntime`, so the scene actually launches).
    #[test]
    fn issue_24_jack_bay_fires_a_scene_only_while_armed() {
        let path = recordable_project("bay");
        let (mut runner, tx, _take) = recordable_runner(&path);

        // Disarmed: the click is refused and the status says why.
        tx.send(LiveCommand::Fire(0)).expect("the run is listening");
        step_dry(&mut runner, 2);
        let status = runner.snapshot(0.0, true, None);
        assert!(
            status
                .last_fire
                .as_deref()
                .unwrap_or("")
                .contains("disarmed"),
            "an unarmed bay must refuse the fire: {:?}",
            status.last_fire
        );
        assert_eq!(status.scene, None, "nothing launched");

        // Armed: the scene row lands on the next beat and the runtime launches it.
        tx.send(LiveCommand::Arm(true)).expect("arm");
        tx.send(LiveCommand::Fire(0)).expect("fire");
        // The run's quantise is `beat`: the scene lands on the next grid line.
        step_dry(&mut runner, FRAMES_PER_BEAT + 8);
        let status = runner.snapshot(60.0 / 120.0, true, None);
        assert!(status.armed, "the bay stays armed");
        assert!(
            status
                .last_fire
                .as_deref()
                .unwrap_or("")
                .contains("scene \"intro\""),
            "the fire is echoed with its action: {:?}",
            status.last_fire
        );
        assert_eq!(
            status.scene.as_deref(),
            Some("intro"),
            "the scene actually launched on the run"
        );

        // A row past the end is refused into the status, not as an error: the run keeps going.
        tx.send(LiveCommand::Fire(42)).expect("fire");
        step_dry(&mut runner, 2);
        let status = runner.snapshot(0.0, true, None);
        assert!(
            status.last_fire.as_deref().unwrap_or("").contains("42"),
            "{:?}",
            status.last_fire
        );
        assert!(status.running, "a mis-click never stops the run");
        let _ = fs::remove_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
    }

    /// #24: the take recorder is explicit — armed, it records the desk's parameter moves
    /// (one move per change, sample-stamped on the 96 kHz show grid); disarming publishes
    /// the take for `live_take`.
    #[test]
    fn issue_24_take_records_a_fired_param_row_and_publishes_on_disarm() {
        let path = recordable_project("take");
        let (mut runner, tx, take) = recordable_runner(&path);
        tx.send(LiveCommand::Arm(true)).expect("arm");
        tx.send(LiveCommand::Record(true)).expect("record");

        // Nothing written yet: an untouched parameter never lands in the take (its registry
        // default would overwrite the document's own graph value on replay).
        step_dry(&mut runner, 2);
        let status = runner.snapshot(0.0, true, None);
        assert!(status.recording, "the recorder is armed");
        assert_eq!(status.take_moves, 0, "no move without a control change");

        // A `param` row set by hand is a live control move: it is recorded once, not once
        // per frame.
        tx.send(LiveCommand::Fire(1)).expect("fire");
        step_dry(&mut runner, FRAMES_PER_BEAT + 8);
        let status = runner.snapshot(0.0, true, None);
        assert!(status.take_moves >= 1, "the moved parameter is recorded");
        let moves = take.lock().expect("take slot").moves.clone();
        assert!(
            moves.is_empty(),
            "the take is only published on disarm, not while recording"
        );

        tx.send(LiveCommand::Record(false)).expect("disarm");
        step_dry(&mut runner, 2);
        let moves = take.lock().expect("take slot").moves.clone();
        assert_eq!(
            moves.iter().filter(|mv| mv.id == "warp.amount").count(),
            1,
            "one move per change, not one per frame: {moves:?}"
        );
        assert_eq!(moves[0].id, "warp.amount");
        assert!(
            (moves[0].value - 0.5).abs() < 1e-9,
            "the recorded value is the one the row wrote: {:?}",
            moves[0]
        );
        assert!(
            moves[0].sample > 0,
            "the move is stamped where it was performed: {:?}",
            moves[0]
        );
        let _ = fs::remove_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
    }

    /// #24: the take reaches the document through the ordinary write path —
    /// `ProjectEdit::AutomationSet` sorts it, validates it and refuses a bad move without
    /// touching the track that is already there.
    #[test]
    fn issue_24_automation_set_edit_writes_the_take_into_the_show() {
        let path = recordable_project("edit");
        let text = fs::read_to_string(&path).expect("the fixture reads");
        let mut project = parse_project(&text).expect("the fixture parses");

        let moves = vec![
            AutoMove::new(96_000, "warp.amount", 0.75),
            AutoMove::new(0, "warp.amount", 0.25),
        ];
        apply_project_edit(&mut project, &ProjectEdit::AutomationSet { moves })
            .expect("a take is a valid edit");
        let samples: Vec<u64> = project.automation.iter().map(|mv| mv.sample).collect();
        assert_eq!(samples, vec![0, 96_000], "the write path sorts the take");
        let json = owb_project::to_project_json(&project).expect("the document serialises");
        assert!(json.contains("\"automation\""), "{json}");
        let back = parse_project(&json).expect("its own output parses");
        assert_eq!(back.automation, project.automation);

        // A move that names no registry id is refused and the existing track survives.
        let err = apply_project_edit(
            &mut project,
            &ProjectEdit::AutomationSet {
                moves: vec![AutoMove::new(0, "nope.nope", 1.0)],
            },
        )
        .expect_err("an unknown id is a document error");
        assert!(err.contains("unknown parameter id"), "{err}");
        assert_eq!(
            project.automation.len(),
            2,
            "the refused edit changed nothing"
        );
        let _ = fs::remove_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
    }

    /// A tiny `.owb` for issue #70: one 8-beat cue and two `param` trigger rows — CC 24
    /// sets `warp.amount` 0.5 and note 70 sets `xform.rz` 45 — so a shared-port live run
    /// that receives clock, CC and note records both moves.
    fn shared_input_project(tag: &str) -> std::path::PathBuf {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text("OWB"));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![128.0]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));
        let mut project = Project::new("shared-input-test");
        project.bpm = 120.0;
        project.oscillations = vec![owb_project::osc::Oscillation::new("a", g)];
        project.cues = vec![Cue::new("a", 8.0, Transition::cut())];
        project.triggers = vec![
            Trigger::new(
                TriggerOn::Cc(24),
                TriggerAction::Param(ParamAction {
                    id: "warp.amount".into(),
                    value: Some(0.5),
                    range: None,
                    curve: owb_project::ParamCurve::Linear,
                }),
            ),
            Trigger::new(
                TriggerOn::Note(70),
                TriggerAction::Param(ParamAction {
                    id: "xform.rz".into(),
                    value: Some(45.0),
                    range: None,
                    curve: owb_project::ParamCurve::Linear,
                }),
            ),
        ];
        let text = owb_project::to_project_json(&project).expect("the fixture is valid");
        let dir = std::env::temp_dir().join(format!("owb-gui-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create the scratch dir");
        let path = dir.join("shared.owb");
        fs::write(&path, text).expect("write the fixture");
        path
    }

    /// #70: the shared-port queue keeps clock/transport, note and CC messages and drops
    /// the ones a live session ignores; it stays bounded at 512 (oldest dropped).
    #[test]
    fn issue_70_forward_live_input_keeps_clock_notes_and_cc() {
        let queue = Mutex::new(Vec::new());
        let batch = vec![
            MidiMsg::Other(0xE0),
            MidiMsg::Start,
            MidiMsg::Clock,
            MidiMsg::ControlChange {
                channel: 0,
                cc: 24,
                value: 127,
            },
            MidiMsg::NoteOn {
                channel: 0,
                note: 70,
                velocity: 100,
            },
            MidiMsg::NoteOff {
                channel: 0,
                note: 70,
                velocity: 0,
            },
        ];
        forward_live_input(&queue, &batch);
        assert_eq!(
            queue.lock().expect("queue").as_slice(),
            &[
                MidiMsg::Start,
                MidiMsg::Clock,
                MidiMsg::ControlChange {
                    channel: 0,
                    cc: 24,
                    value: 127
                },
                MidiMsg::NoteOn {
                    channel: 0,
                    note: 70,
                    velocity: 100
                },
                MidiMsg::NoteOff {
                    channel: 0,
                    note: 70,
                    velocity: 0
                },
            ],
            "CC and note are forwarded with the clock; Other is not"
        );
        forward_live_input(&queue, &vec![MidiMsg::Clock; 600]);
        assert_eq!(queue.lock().expect("queue").len(), 512, "bounded queue");
    }

    /// #70: a `clock: "midi"` live run on the shared port follows the clock AND receives
    /// CC/note trigger rows through `SharedClockPump` -> `Session::on_midi`, so both
    /// `param` rows fire and the armed take records their moves.
    #[test]
    fn issue_70_shared_pump_delivers_clock_cc_and_note_to_the_live_session() {
        let path = shared_input_project("shared-pump");
        let text = path.to_str().expect("UTF-8").to_string();
        let mut runner = LiveRunner::prepare(
            &text,
            &LiveOptions {
                clock: Some("midi".to_string()),
                quantise: Some("now".to_string()),
                ..LiveOptions::default()
            },
        )
        .expect("the fixture prepares");
        let queue = Arc::new(Mutex::new(Vec::new()));
        runner.midi = Some((
            Box::new(SharedClockPump {
                queue: Arc::clone(&queue),
            }) as Box<dyn MidiPump>,
            "shared".to_string(),
        ));
        let take = Arc::new(Mutex::new(TakeSlot::default()));
        runner.take_out = Some(Arc::clone(&take));
        runner.recording = true;

        forward_live_input(&queue, &[MidiMsg::Start]);
        runner.turn(0.0).expect("start turn");
        let period = 60.0 / (120.0 * 24.0);
        for k in 1..=48u64 {
            forward_live_input(&queue, &[MidiMsg::Clock]);
            runner.turn(k as f64 * period).expect("clock turn");
        }
        let status = runner.snapshot(48.0 * period, true, None);
        assert!(status.playing, "the shared clock runs the transport");
        assert!(
            (status.beat - 2.0).abs() < 1e-3,
            "48 ticks = 2 beats at 120 bpm, got {}",
            status.beat
        );

        let now = 49.0 * period;
        forward_live_input(
            &queue,
            &[MidiMsg::ControlChange {
                channel: 0,
                cc: 24,
                value: 127,
            }],
        );
        runner.turn(now).expect("cc turn");
        forward_live_input(
            &queue,
            &[MidiMsg::NoteOn {
                channel: 0,
                note: 70,
                velocity: 100,
            }],
        );
        runner.turn(now + period).expect("note turn");
        assert_eq!(
            runner.show.param_value("warp.amount"),
            Some(0.5),
            "the CC row wrote warp.amount"
        );
        assert_eq!(
            runner.show.param_value("xform.rz"),
            Some(45.0),
            "the note row wrote xform.rz"
        );
        let ids: Vec<&str> = runner.take.iter().map(|mv| mv.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["warp.amount", "xform.rz"],
            "the armed take recorded both trigger moves"
        );
        let status = runner.snapshot(now + period, true, None);
        assert_eq!(status.take_moves, 2, "{status:?}");
        let _ = fs::remove_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
    }

    /// #71: a desk command replies with the snapshot *after* the run applied it — the fake
    /// transport holds `Record(false)` unprocessed for 30 ms, so the pre-fix immediate
    /// snapshot still said `recording: true` with an empty take (`live_record` returned
    /// before `drain_commands` ran, and the UI's immediate `live_take` read nothing).
    #[test]
    fn issue_71_live_record_reply_is_the_post_command_status() {
        let (tx, rx) = mpsc::channel::<LiveCommand>();
        let shared = Arc::new(LiveShared {
            frames: FrameBus::new(),
            stop: AtomicBool::new(false),
            status: Mutex::new(LiveStatus {
                running: true,
                recording: true,
                take_moves: 1,
                ..LiveStatus::default()
            }),
            commands: Mutex::new(Some(tx)),
            take: Arc::new(Mutex::new(TakeSlot::default())),
        });
        let handle = LiveHandle {
            slot: Arc::new(Mutex::new(LiveSlot {
                shared: Some(Arc::clone(&shared)),
                thread: None,
            })),
            cc: None,
            frames: FrameBus::new(),
        };
        let moves = vec![AutoMove::new(96_000, "warp.amount", 0.5)];
        let expected_take = moves.clone();
        let responder_shared = Arc::clone(&shared);
        let responder = std::thread::spawn(move || {
            let first = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("command posted");
            assert!(matches!(first, LiveCommand::Record(false)), "got {first:?}");
            // Leave the command unadopted long enough that an immediate reply would be the
            // pre-command snapshot.
            std::thread::sleep(Duration::from_millis(30));
            {
                let take = responder_shared.take.lock().expect("take");
                assert!(take.moves.is_empty(), "the take publishes on disarm");
            }
            {
                let mut take = responder_shared.take.lock().expect("take");
                take.moves = expected_take;
                take.takes += 1;
            }
            let post = {
                let mut status = responder_shared.status.lock().expect("status");
                status.recording = false;
                status.clone()
            };
            let reply = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("sync posted");
            match reply {
                LiveCommand::Sync(tx) => {
                    tx.send(post).expect("the caller listens");
                }
                other => panic!("expected Sync after the command, got {other:?}"),
            }
        });
        let status = handle
            .command(LiveCommand::Record(false))
            .expect("the live record command replies");
        assert!(
            !status.recording,
            "the reply must carry the disarm, not the pre-command snapshot: {status:?}"
        );
        assert_eq!(status.take_moves, 1);
        responder.join().expect("responder");
        assert_eq!(handle.take(), moves);
    }

    /// #71: the real drain path answers `Sync` from the same turn that applied the disarm,
    /// after `publish_take`, so `live_take` is non-empty as soon as `live_record` returns.
    #[test]
    fn issue_71_runner_sync_replies_after_the_disarm() {
        let path = recordable_project("sync");
        let (mut runner, tx, take) = recordable_runner(&path);
        tx.send(LiveCommand::Arm(true)).expect("arm");
        tx.send(LiveCommand::Record(true)).expect("record");
        step_dry(&mut runner, 2);
        tx.send(LiveCommand::Fire(1)).expect("fire");
        step_dry(&mut runner, FRAMES_PER_BEAT + 8);
        assert!(
            take.lock().expect("take").moves.is_empty(),
            "not published while recording"
        );

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(LiveCommand::Record(false)).expect("disarm");
        tx.send(LiveCommand::Sync(reply_tx)).expect("sync");
        step_dry(&mut runner, 1);
        let status = reply_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("sync reply");
        assert!(!status.recording, "post-disarm snapshot: {status:?}");
        assert!(
            status.take_moves >= 1,
            "the snapshot carries the take count: {status:?}"
        );
        let moves = take.lock().expect("take").moves.clone();
        assert!(
            !moves.is_empty(),
            "the disarm published the take before the reply"
        );
        assert_eq!(moves[0].id, "warp.amount");
        let _ = fs::remove_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
    }
}
