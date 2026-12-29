//! The Render dialog's backend: a full-definition render — 24-bit stereo WAV, and
//! optionally the MP4 of the same frames through ffmpeg — of the open `.owb` timeline or
//! of the Rack's own loop (the live instrument), on its own thread.
//!
//! The work itself is [`owb_cli::api`]: the exact pipeline `owb project render` drives
//! (engine, cue looks, transitions, music bed, WAV writer, CRT simulator, ffmpeg pipe) and
//! the Rack's per-frame graph loop. Nothing here re-implements a frame; this module only
//! validates the job, resolves the frame clock (`fps → fs`), holds the progress the UI
//! polls (`render_status`) and the stop flag (`render_cancel`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tauri::State;

use owb_cli::api::{self, Progress, RackRenderOptions, RenderOptions};
use owb_graph::Registry;
use owb_project::rack::{frame_samples, RackRequest};

/// What the Render dialog can offer on this host: video export needs an `ffmpeg` on PATH
/// (the same requirement `owb project render --video` has).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderCapabilities {
    pub ffmpeg: bool,
}

/// One render request, as the dialog sends it. `kind: "project"` renders the saved `.owb`
/// at `path`; `kind: "rack"` renders the Rack's live request for `frames` frames.
///
/// `fps` is the clip's frame rate: the stream rate becomes `fps × samples per frame`
/// (for a project the document's own budget, for the Rack `scan.samples` or `samples`).
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum RenderJob {
    /// The saved `.owb` timeline (whole set, one pass).
    #[serde(rename_all = "camelCase")]
    Project {
        path: String,
        /// WAV output (24-bit stereo).
        wav: Option<String>,
        /// MP4 output through ffmpeg.
        video: Option<String>,
        /// PNG of one frame at `beat`.
        png: Option<String>,
        /// Beat the PNG is taken at.
        #[serde(default)]
        beat: f64,
        /// Raster edge of the MP4 / PNG (even for video).
        res: u32,
        /// Clip frame rate.
        fps: f64,
        /// `scope` (photoreal CRT, RGB) or `oracle` (grayscale self-test).
        look: String,
        /// Optional music bed mixed into every frame.
        music: Option<String>,
        /// Shape gains `[X, Y]` when a music bed is set (default `1,1`).
        mix_shape: Option<[f32; 2]>,
        /// Music gains `[L, R]` when a music bed is set (default `1,1`).
        mix_music: Option<[f32; 2]>,
    },
    /// The Rack's live loop: the same graph the preview draws, frame by frame.
    #[serde(rename_all = "camelCase")]
    Rack {
        /// The Rack request the preview sends (`source`, `values`, `samples`; `frame` and
        /// `fs` are set by the render).
        request: RackRequest,
        /// Frames to render (`motion.loop` × repeats).
        frames: u64,
        /// Raster edge of the MP4 (even for video).
        res: u32,
        /// Clip frame rate.
        fps: f64,
        /// `scope` or `oracle`.
        look: String,
        /// Tube profile (`profile.kind`).
        profile: String,
        /// `look.exposure`.
        exposure: f64,
        /// `look.bloom`.
        bloom: f64,
        /// `look.halo`.
        halo: f64,
        /// `look.persistence`.
        persistence: f64,
        /// WAV output (24-bit stereo).
        wav: Option<String>,
        /// MP4 output through ffmpeg.
        video: Option<String>,
    },
}

/// What a finished render wrote.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderSummary {
    pub frames: u64,
    pub fps: f64,
    pub seconds: f64,
    pub res: u32,
    pub profile: String,
    pub wav: Option<String>,
    pub video: Option<String>,
    pub png: Option<String>,
}

/// The render's state as the dialog polls it. `stage` is `idle` before any run,
/// `prepare` while the job is being validated, `audio` / `video` / `frame` while it runs,
/// then `done`, `cancelled` or `failed`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderStatus {
    /// The job's id (`0` before the first run).
    pub id: u64,
    pub running: bool,
    pub cancelled: bool,
    pub stage: String,
    /// Units done in this stage's walk (`wav frames + video frames + 1`).
    pub done: u64,
    pub total: u64,
    /// Milliseconds since the job started.
    pub elapsed_ms: u64,
    /// Set when the render finished; `None` otherwise.
    pub summary: Option<RenderSummary>,
    /// The error message when it failed.
    pub error: Option<String>,
    /// The files the render wrote (or, after a stop, nothing — partial outputs are removed).
    pub outputs: Vec<String>,
}

impl RenderStatus {
    fn idle() -> Self {
        Self {
            id: 0,
            running: false,
            cancelled: false,
            stage: "idle".to_string(),
            done: 0,
            total: 0,
            elapsed_ms: 0,
            summary: None,
            error: None,
            outputs: Vec::new(),
        }
    }
}

#[derive(Default)]
struct Shared {
    running: bool,
    cancelled: bool,
    stage: String,
    done: u64,
    total: u64,
    summary: Option<RenderSummary>,
    error: Option<String>,
    outputs: Vec<String>,
}

struct Slot {
    id: u64,
    started: Instant,
    shared: Arc<Mutex<Shared>>,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct Jobs {
    next_id: u64,
    slot: Option<Slot>,
}

/// The app's render state (one job at a time): `manage`d by [`crate::run`].
#[derive(Clone, Default)]
pub struct RenderHandle {
    inner: Arc<Mutex<Jobs>>,
}

/// The validated job the worker thread runs.
enum Prepared {
    Project { path: String, opts: RenderOptions },
    Rack(RackRenderOptions),
}

impl RenderHandle {
    /// Start `job` on its own thread. `Err` when a render is already running, when the
    /// job names no output, or when the inputs cannot be resolved yet (an unreadable
    /// `.owb`, a non-positive frame rate, a zero-frame loop).
    pub fn start(&self, job: RenderJob) -> Result<u64, String> {
        let prepared = prepare(job)?;

        let mut jobs = self.inner.lock().map_err(|_| "render state poisoned".to_string())?;
        if let Some(slot) = &jobs.slot {
            let shared = slot.shared.lock().map_err(|_| "render state poisoned".to_string())?;
            if shared.running {
                return Err("a render is already running".to_string());
            }
        }
        jobs.next_id += 1;
        let id = jobs.next_id;
        let shared = Arc::new(Mutex::new(Shared {
            running: true,
            stage: "prepare".to_string(),
            ..Shared::default()
        }));
        let cancel = Arc::new(AtomicBool::new(false));
        jobs.slot = Some(Slot {
            id,
            started: Instant::now(),
            shared: shared.clone(),
            cancel: cancel.clone(),
        });
        drop(jobs);

        let thread_shared = shared.clone();
        let thread_cancel = cancel.clone();
        let spawned = std::thread::Builder::new()
            .name("owb-render".to_string())
            .spawn(move || {
                let result = match prepared {
                    Prepared::Project { path, opts } => {
                        let mut hook = |p: &Progress| {
                            record(&thread_shared, &thread_cancel, p)
                        };
                        api::render_project_file(&path, &opts, &mut hook)
                    }
                    Prepared::Rack(opts) => {
                        let mut hook = |p: &Progress| {
                            record(&thread_shared, &thread_cancel, p)
                        };
                        api::render_rack(&opts, &mut hook)
                    }
                };
                let Ok(mut shared) = thread_shared.lock() else {
                    return;
                };
                shared.running = false;
                if let Ok(summary) = result {
                    let outputs = [
                        summary.wav.clone(),
                        summary.video.clone(),
                        summary.png.clone(),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    shared.outputs = outputs;
                    shared.summary = Some(RenderSummary {
                        frames: summary.frames,
                        fps: summary.fps,
                        seconds: summary.seconds,
                        res: summary.res,
                        profile: summary.profile,
                        wav: summary.wav,
                        video: summary.video,
                        png: summary.png,
                    });
                    shared.stage = "done".to_string();
                } else if thread_cancel.load(Ordering::SeqCst) {
                    shared.cancelled = true;
                    shared.stage = "cancelled".to_string();
                } else {
                    shared.error = result.err();
                    shared.stage = "failed".to_string();
                }
            });
        if let Err(err) = spawned {
            if let Ok(mut jobs) = self.inner.lock() {
                jobs.slot = None;
            }
            return Err(format!("cannot start the render thread: {err}"));
        }
        Ok(id)
    }

    /// The current or last job's state.
    pub fn status(&self) -> RenderStatus {
        let Ok(jobs) = self.inner.lock() else {
            return RenderStatus::idle();
        };
        let Some(slot) = &jobs.slot else {
            return RenderStatus::idle();
        };
        let Ok(shared) = slot.shared.lock() else {
            return RenderStatus::idle();
        };
        RenderStatus {
            id: slot.id,
            running: shared.running,
            cancelled: shared.cancelled,
            stage: shared.stage.clone(),
            done: shared.done,
            total: shared.total,
            elapsed_ms: slot.started.elapsed().as_millis() as u64,
            summary: shared.summary.clone(),
            error: shared.error.clone(),
            outputs: shared.outputs.clone(),
        }
    }

    /// Ask the running job to stop (`false` when nothing is running). The worker notices
    /// at the next frame, removes the partial outputs, and reports `cancelled`.
    pub fn cancel(&self) -> bool {
        let Ok(jobs) = self.inner.lock() else {
            return false;
        };
        let Some(slot) = &jobs.slot else {
            return false;
        };
        let running = slot
            .shared
            .lock()
            .map(|shared| shared.running)
            .unwrap_or(false);
        if running {
            slot.cancel.store(true, Ordering::SeqCst);
        }
        running
    }
}

/// The progress hook: copy the report into the shared slot and answer "keep going?".
fn record(shared: &Arc<Mutex<Shared>>, cancel: &Arc<AtomicBool>, progress: &Progress) -> bool {
    if cancel.load(Ordering::SeqCst) {
        return false;
    }
    let Ok(mut shared) = shared.lock() else {
        return false;
    };
    shared.stage = match progress.stage {
        owb_cli::api::ProgressStage::Audio => "audio",
        owb_cli::api::ProgressStage::Video => "video",
        owb_cli::api::ProgressStage::Frame => "frame",
    }
    .to_string();
    shared.done = progress.done;
    shared.total = progress.total;
    true
}

/// Validate a job and resolve its frame clock (`fps → fs`) before a thread exists.
fn prepare(job: RenderJob) -> Result<Prepared, String> {
    match job {
        RenderJob::Project {
            path,
            wav,
            video,
            png,
            beat,
            res,
            fps,
            look,
            music,
            mix_shape,
            mix_music,
        } => {
            if wav.is_none() && video.is_none() && png.is_none() {
                return Err("nothing to render: pick at least one output (WAV or MP4)".to_string());
            }
            if !(fps.is_finite() && fps > 0.0) {
                return Err(format!("frame rate {fps} is not a positive number"));
            }
            let n = project_samples_per_frame(&path)?;
            let opts = RenderOptions {
                wav: wav.map(PathBuf::from),
                video: video.map(PathBuf::from),
                png: png.map(PathBuf::from),
                beat,
                fs: fps * f64::from(n),
                res,
                look,
                music: music.map(PathBuf::from),
                mix_shape: mix_shape.unwrap_or([1.0, 1.0]),
                mix_music: mix_music.unwrap_or([1.0, 1.0]),
            };
            Ok(Prepared::Project { path, opts })
        }
        RenderJob::Rack {
            mut request,
            frames,
            res,
            fps,
            look,
            profile,
            exposure,
            bloom,
            halo,
            persistence,
            wav,
            video,
        } => {
            if wav.is_none() && video.is_none() {
                return Err("nothing to render: pick at least one output (WAV or MP4)".to_string());
            }
            if !(fps.is_finite() && fps > 0.0) {
                return Err(format!("frame rate {fps} is not a positive number"));
            }
            if frames == 0 {
                return Err("nothing to render: the loop is 0 frames".to_string());
            }
            let n = frame_samples(&request);
            if n == 0 {
                return Err("nothing to render: the scanner produces 0 samples per frame".to_string());
            }
            request.fs = fps * f64::from(n);
            Ok(Prepared::Rack(RackRenderOptions {
                request,
                frames,
                res,
                look,
                profile,
                exposure,
                bloom,
                halo,
                persistence,
                wav: wav.map(PathBuf::from),
                video: video.map(PathBuf::from),
            }))
        }
    }
}

/// The `.owb`'s samples-per-frame budget (`settings.resolution`, or a scan node's `n`):
/// the `n` that turns the dialog's frame rate into a stream rate.
fn project_samples_per_frame(path: &str) -> Result<u32, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let project =
        owb_project::parse_project(&text).map_err(|e| format!("cannot load {path}: {e}"))?;
    project
        .validate()
        .map_err(|e| format!("cannot render {path}: {e}"))?;
    project
        .samples_per_frame(&Registry::default())
        .map_err(|e| format!("cannot render {path}: {e}"))
}

#[tauri::command]
pub fn render_capabilities() -> RenderCapabilities {
    RenderCapabilities {
        ffmpeg: api::ffmpeg_available(),
    }
}

#[tauri::command]
pub fn render_start(handle: State<'_, RenderHandle>, job: RenderJob) -> Result<u64, String> {
    handle.inner().start(job)
}

#[tauri::command]
pub fn render_status(handle: State<'_, RenderHandle>) -> RenderStatus {
    handle.inner().status()
}

#[tauri::command]
pub fn render_cancel(handle: State<'_, RenderHandle>) -> bool {
    handle.inner().cancel()
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_project::rack::RackSource;
    use std::collections::BTreeMap;

    fn rack_job(wav: Option<String>, frames: u64) -> RenderJob {
        RenderJob::Rack {
            request: RackRequest {
                source: RackSource::Text {
                    text: "GUI".to_string(),
                    height: 0.6,
                },
                values: BTreeMap::new(),
                frame: 0,
                samples: 1600,
                fs: 96_000.0,
                bpm: 120.0,
                mix: None,
                tap_modulators: Vec::new(),
                motion_tracks: None,
            },
            frames,
            res: 64,
            fps: 60.0,
            look: "scope".to_string(),
            profile: "ideal-dc".to_string(),
            exposure: 1.0,
            bloom: 0.5,
            halo: 0.3,
            persistence: 0.04,
            wav,
            video: None,
        }
    }

    fn scratch(name: &str) -> String {
        let mut p = std::env::temp_dir();
        p.push(format!("owb-gui-render-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p.display().to_string()
    }

    /// Poll the handle until the job leaves `running` (a bounded wait, as the UI does).
    fn wait_for_done(handle: &RenderHandle) -> RenderStatus {
        for _ in 0..600 {
            let status = handle.status();
            if !status.running {
                return status;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("the render did not finish in 15 s");
    }

    #[test]
    fn a_job_with_no_output_is_refused_before_a_thread_starts() {
        let handle = RenderHandle::default();
        let err = handle
            .start(rack_job(None, 4))
            .expect_err("nothing to render");
        assert!(err.contains("nothing to render"), "{err}");
        assert_eq!(handle.status().stage, "idle");
    }

    #[test]
    fn a_zero_frame_loop_is_refused() {
        let handle = RenderHandle::default();
        let err = handle
            .start(rack_job(Some(scratch("zero.wav")), 0))
            .expect_err("empty loop");
        assert!(err.contains("0 frames"), "{err}");
    }

    #[test]
    fn the_rack_job_renders_the_wav_and_reports_done_with_the_outputs() {
        let handle = RenderHandle::default();
        let wav = scratch("rack.wav");
        let id = handle.start(rack_job(Some(wav.clone()), 3)).expect("start");
        assert!(id >= 1);
        let status = wait_for_done(&handle);
        assert_eq!(status.stage, "done", "error: {:?}", status.error);
        assert!(status.error.is_none());
        let summary = status.summary.expect("summary");
        assert_eq!(summary.frames, 3);
        assert_eq!(summary.fps, 60.0);
        assert_eq!(status.outputs, vec![wav.clone()]);
        assert!(
            std::fs::metadata(&wav).expect("wav written").len() > 44,
            "the wav holds samples"
        );
        let _ = std::fs::remove_file(&wav);
    }

    #[test]
    fn a_second_job_while_one_runs_is_refused_and_a_finished_one_is_replaced() {
        let handle = RenderHandle::default();
        let wav = scratch("seq.wav");
        let first = handle.start(rack_job(Some(wav.clone()), 2)).expect("start");
        // A 2-frame job can finish before this second call lands; either outcome is a
        // correct handle — the refusal only applies while `running` is still true.
        match handle.start(rack_job(Some(wav.clone()), 2)) {
            Err(err) => assert!(err.contains("already running"), "{err}"),
            Ok(second) => assert!(second > first),
        }
        let status = wait_for_done(&handle);
        assert_eq!(status.stage, "done", "error: {:?}", status.error);
        let third = handle.start(rack_job(Some(wav.clone()), 2)).expect("a finished job is replaced");
        assert!(third > first);
        let _ = wait_for_done(&handle);
        let _ = std::fs::remove_file(&wav);
    }

    #[test]
    fn cancelling_a_long_job_marks_it_cancelled_and_leaves_no_partial_output() {
        let handle = RenderHandle::default();
        let wav = scratch("cancel.wav");
        // Enough frames that the job cannot finish before the cancel lands.
        handle.start(rack_job(Some(wav.clone()), 400)).expect("start");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let asked = handle.cancel();
        assert!(asked, "the job was still running when cancel was asked");
        let status = wait_for_done(&handle);
        if status.cancelled {
            assert_eq!(status.stage, "cancelled");
            assert!(status.summary.is_none());
            assert!(status.error.is_none());
            assert!(!std::path::Path::new(&wav).exists(), "no partial wav");
        } else {
            // The job finished before the stop was seen: a complete render, not a lie.
            assert_eq!(status.stage, "done", "error: {:?}", status.error);
            let _ = std::fs::remove_file(&wav);
        }
    }

    #[test]
    fn a_missing_project_path_fails_before_the_thread_starts() {
        let handle = RenderHandle::default();
        let err = handle
            .start(RenderJob::Project {
                path: "/nonexistent/does-not-exist.owb".to_string(),
                wav: Some(scratch("p.wav")),
                video: None,
                png: None,
                beat: 0.0,
                res: 64,
                fps: 60.0,
                look: "scope".to_string(),
                music: None,
                mix_shape: None,
                mix_music: None,
            })
            .expect_err("unreadable project");
        assert!(err.contains("cannot read"), "{err}");
    }

    #[test]
    fn the_project_job_resolves_the_stream_rate_from_the_documents_budget() {
        let path = format!(
            "{}/../../tests/data/showcase/showcase.owb",
            env!("CARGO_MANIFEST_DIR")
        );
        let prepared = prepare(RenderJob::Project {
            path,
            wav: Some(scratch("p2.wav")),
            video: None,
            png: None,
            beat: 0.0,
            res: 64,
            fps: 30.0,
            look: "scope".to_string(),
            music: None,
            mix_shape: None,
            mix_music: None,
        })
        .expect("the showcase prepares");
        match prepared {
            Prepared::Project { opts, .. } => {
                assert_eq!(opts.fs, 30.0 * 1600.0, "30 fps × 1600 samples = 48 kHz");
            }
            _ => panic!("expected a project job"),
        }
    }

    #[test]
    fn the_rack_job_sets_the_stream_rate_from_fps_times_the_scanner_budget() {
        let prepared = prepare(rack_job(Some(scratch("r2.wav")), 4)).expect("prepares");
        match prepared {
            Prepared::Rack(opts) => {
                assert_eq!(opts.request.fs, 60.0 * 1600.0, "60 fps × 1600 = 96 kHz");
            }
            _ => panic!("expected a rack job"),
        }
    }
}
