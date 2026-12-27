//! The render API a host links instead of shelling out: the desktop app's **Render
//! dialog**.
//!
//! Two entry points, one engine behind them:
//!
//! - [`render_project_file`] — a saved `.owb` timeline, through the exact pipeline
//!   `owb project render` drives ([`pipeline::render_with`]): per-cue profiles and looks,
//!   transitions, the optional music bed, WAV then MP4.
//! - [`render_rack`] — the Rack (the live instrument's own graph), frame by frame: at
//!   frame `k` the graph is [`rack_graph`]`(&req)` — motion baked at the frame's beat,
//!   exactly what the live preview renders — compiled, scanned, then written to the WAV
//!   and (when asked) exposed through the same CRT simulator and ffmpeg pipe as the
//!   project render.
//!
//! Both take a progress hook that returns `false` to stop; on stop or any failure the
//! output files named in the options are removed (a partial WAV/MP4 is not a render) and
//! the error text is the CLI's own wording.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use owb_core::frame::Frame;
use owb_dsp::mix::MixGains;
use owb_graph::{FrameCtx, Registry};
use owb_project::rack::{frame_samples, rack_graph, RackRequest};
use owb_project::{parse_project, OscLook};

use crate::cmd::args::{Fail, Look};
use crate::cmd::osc::{check_beat_in_span, refuse_nothing_to_draw};
use crate::cmd::pipeline::{self, PipeSubject, Request, Subject, VideoPipe};
use crate::wav::write_wav;

pub use crate::cmd::pipeline::{Progress, ProgressStage};

/// Everything one render of a saved `.owb` timeline needs. `wav` / `video` / `png` are the
/// outputs (at least one must be set); `fs` is the stream rate (the frame rate is
/// `fs / samples per frame`); `beat` is where the still comes from.
#[derive(Debug, Clone)]
pub struct RenderOptions {
    /// `--wav`: every frame as a 24-bit stereo stream.
    pub wav: Option<PathBuf>,
    /// `--video`: every frame through ffmpeg (H.264 MP4).
    pub video: Option<PathBuf>,
    /// `--out`: the frame containing `beat` as a PNG.
    pub png: Option<PathBuf>,
    /// The beat the PNG is taken at (ignored without `png`).
    pub beat: f64,
    /// Stream rate of the frames (`96_000.0` is the default preset rate).
    pub fs: f64,
    /// Raster edge of the PNG / video (even for video; `1024` is the default).
    pub res: u32,
    /// `scope` (photoreal CRT, RGB) or `oracle` (grayscale self-test raster).
    pub look: String,
    /// Optional music bed mixed into every frame.
    pub music: Option<PathBuf>,
    /// Per-channel gain on the shape deflection `[X, Y]` when `music` is set.
    pub mix_shape: [f32; 2],
    /// Per-channel gain on the music bed `[left, right]` when `music` is set.
    pub mix_music: [f32; 2],
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            wav: None,
            video: None,
            png: None,
            beat: 0.0,
            fs: pipeline::DEFAULT_FS,
            res: pipeline::DEFAULT_RES,
            look: "scope".to_string(),
            music: None,
            mix_shape: [1.0, 1.0],
            mix_music: [1.0, 1.0],
        }
    }
}

/// Everything one render of the Rack needs: the live request (`source`, `values`, `fs`,
/// `bpm` — `frame` is overridden per frame), how many frames, the raster, and the CRT
/// `look.*` values the preview is using.
#[derive(Debug, Clone)]
pub struct RackRenderOptions {
    /// The Rack request (its `frame` is ignored: the render walks `0..frames`).
    pub request: RackRequest,
    /// Frames to render (`motion.loop` × repeats, in the app's terms).
    pub frames: u64,
    /// Raster edge of the video (even when `video` is set).
    pub res: u32,
    /// `scope` (photoreal CRT, RGB) or `oracle` (grayscale self-test raster).
    pub look: String,
    /// Tube profile name (the registry's `profile.kind`).
    pub profile: String,
    /// `look.exposure`.
    pub exposure: f64,
    /// `look.bloom`.
    pub bloom: f64,
    /// `look.halo`.
    pub halo: f64,
    /// `look.persistence` (the tube's `slow_frac`).
    pub persistence: f64,
    /// WAV output, 24-bit stereo at `request.fs`.
    pub wav: Option<PathBuf>,
    /// MP4 output through ffmpeg.
    pub video: Option<PathBuf>,
}

/// What a finished render produced.
#[derive(Debug, Clone)]
pub struct RenderSummary {
    /// Frames rendered.
    pub frames: u64,
    /// Frames per second (`fs / samples per frame`).
    pub fps: f64,
    /// Clip length in seconds.
    pub seconds: f64,
    /// Raster edge of the video / PNG.
    pub res: u32,
    /// The tube profile the render played through.
    pub profile: String,
    /// The WAV written, when asked for.
    pub wav: Option<String>,
    /// The MP4 written, when asked for.
    pub video: Option<String>,
    /// The PNG written, when asked for.
    pub png: Option<String>,
}

/// Whether an `ffmpeg` on PATH answers (`-version` exits 0) — the one external program a
/// video render needs.
pub fn ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Render the saved `.owb` at `path` with `opts`, reporting progress to `hook` (one call
/// per frame; `false` stops the render).
///
/// The file is read, parsed and validated as `owb project render` does; the render itself
/// is [`pipeline::render_with`] with `Subject::Project`. Stops and failures remove the
/// output files named in `opts` before returning the error.
pub fn render_project_file(
    path: &str,
    opts: &RenderOptions,
    hook: &mut dyn FnMut(&Progress) -> bool,
) -> Result<RenderSummary, String> {
    let missing = opts.wav.is_none() && opts.video.is_none() && opts.png.is_none();
    if missing {
        return Err("nothing to render: name a WAV, a video or a PNG output".to_string());
    }
    let look = match Look::parse(&opts.look) {
        Ok(look) => look,
        Err(fail) => return Err(fail.msg),
    };
    let origin = Path::new(path);

    let result = (|| -> Result<pipeline::Outcome, Fail> {
        let text = std::fs::read_to_string(origin)
            .map_err(|e| Fail::failed(format!("cannot read {}: {e}", origin.display())))?;
        let project = parse_project(&text)
            .map_err(|e| Fail::failed(format!("cannot load {}: {e}", origin.display())))?;
        project
            .validate()
            .map_err(|e| Fail::failed(format!("cannot render {}: {e}", origin.display())))?;

        // The refusals `owb project render` makes before any output is written: a beat
        // outside the setlist, and a cue whose graph draws nothing.
        check_beat_in_span(opts.beat, project.total_beats(), "project")?;
        for cue in &project.cues {
            if let Some(osc) = project.oscillation(&cue.oscillation) {
                refuse_nothing_to_draw(&osc.graph, origin)?;
            }
        }

        let request = Request {
            wav: opts.wav.clone(),
            out: opts.png.clone(),
            video: opts.video.clone(),
            beat: opts.beat,
            fs: opts.fs,
            res: opts.res,
            look,
            music: opts.music.as_ref().map(|p| pipeline::MusicRequest {
                path: p.clone(),
                gains: MixGains::new(opts.mix_shape, opts.mix_music),
            }),
        };
        pipeline::render_with(&project, origin, &request, Subject::Project, hook)
    })();

    match result {
        Ok(outcome) => Ok(RenderSummary {
            frames: outcome.frames,
            fps: outcome.fps,
            seconds: outcome.frames as f64 / outcome.fps,
            res: opts.res,
            profile: outcome.profile,
            wav: opts.wav.as_ref().map(|p| p.display().to_string()),
            video: opts.video.as_ref().map(|p| p.display().to_string()),
            png: opts.png.as_ref().map(|p| p.display().to_string()),
        }),
        Err(fail) => {
            remove_outputs(&[
                opts.wav.as_deref(),
                opts.video.as_deref(),
                opts.png.as_deref(),
            ]);
            Err(fail.msg)
        }
    }
}

/// Render the Rack (`opts.request`) for `opts.frames` frames, reporting progress to `hook`
/// (one call per frame; `false` stops the render).
///
/// Frame `k` is the live preview's frame `k`: [`rack_graph`] builds the graph at
/// `req.frame = k` (motion evaluated at that frame's beat), it is compiled and scanned at
/// `FrameCtx::new(k, n, fs)` with `n = frame_samples(&req)`, and — when a video is asked
/// for — exposed through one CRT simulator (phosphor carries over frame to frame, as in
/// the live run) and streamed to ffmpeg at `fs / n` fps. Stops and failures remove the
/// output files named in `opts` before returning the error.
pub fn render_rack(
    opts: &RackRenderOptions,
    hook: &mut dyn FnMut(&Progress) -> bool,
) -> Result<RenderSummary, String> {
    if opts.wav.is_none() && opts.video.is_none() {
        return Err("nothing to render: name a WAV or a video output".to_string());
    }
    if opts.frames == 0 {
        return Err("nothing to render: the loop is 0 frames".to_string());
    }
    let look = match Look::parse(&opts.look) {
        Ok(look) => look,
        Err(fail) => return Err(fail.msg),
    };
    let res = opts.res;
    if opts.video.is_some() {
        if res == 0 || res % 2 != 0 {
            return Err(format!(
                "video export needs an even raster, got {res}x{res}"
            ));
        }
    }

    let result = (|| -> Result<(u64, f64, String), Fail> {
        let n = frame_samples(&opts.request);
        let fs = opts.request.fs;
        let fps = fs / f64::from(n);
        let total = opts.frames;
        let mut done = 0u64;

        // One simulator for the whole clip: the phosphor and analog state carry over
        // frame to frame exactly as in the live run and in `project render`'s video pass.
        let mut pipe = match &opts.video {
            Some(video) => Some(VideoPipe::spawn(
                video,
                res,
                fps,
                look,
                PipeSubject::Render,
            )?),
            None => None,
        };
        let tube = OscLook {
            exposure: opts.exposure,
            bloom: opts.bloom,
            halo: opts.halo,
            slow_frac: opts.persistence,
            slow_tau_ms: OscLook::default().slow_tau_ms,
        };
        let mut sim = if pipe.is_some() {
            Some(pipeline::build_sim(&opts.profile, &tube, fs, res, look)?)
        } else {
            None
        };

        let registry = Registry::builtin();
        let mut frames: Vec<Frame> = Vec::new();
        if opts.wav.is_some() {
            frames.reserve(opts.frames as usize);
        }
        for k in 0..opts.frames {
            let mut req = opts.request.clone();
            req.frame = k;
            let graph = rack_graph(&req)
                .map_err(|e| Fail::failed(format!("rack graph at frame {k}: {e}")))?;
            let mut plan = graph
                .compile(&registry)
                .map_err(|e| Fail::failed(format!("cannot compile the rack graph: {e}")))?;
            let ctx = FrameCtx::new(k, n, fs);
            let frame = plan
                .eval_frame(&ctx)
                .map_err(|e| Fail::failed(format!("frame {k}: {e}")))?;
            if let Some(sim) = sim.as_mut() {
                let image = pipeline::render_frame(sim, &frame, look);
                pipeline::check_image(&image, res, look)?;
                if let Some(pipe) = pipe.as_mut() {
                    pipe.write_frame(&image)?;
                }
            }
            if opts.wav.is_some() {
                frames.push(frame);
            }
            done += 1;
            let report = Progress {
                stage: if opts.video.is_some() {
                    ProgressStage::Video
                } else {
                    ProgressStage::Audio
                },
                done,
                total,
            };
            if !hook(&report) {
                return Err(Fail::cancelled());
            }
        }

        if let Some(pipe) = pipe {
            pipe.finish()?;
        }
        if let Some(wav) = &opts.wav {
            write_wav(wav, &frames, fs)
                .map_err(|e| Fail::failed(format!("cannot write {}: {e}", wav.display())))?;
        }
        Ok((opts.frames, fps, opts.profile.clone()))
    })();

    match result {
        Ok((frames, fps, profile)) => Ok(RenderSummary {
            frames,
            fps,
            seconds: frames as f64 / fps,
            res,
            profile,
            wav: opts.wav.as_ref().map(|p| p.display().to_string()),
            video: opts.video.as_ref().map(|p| p.display().to_string()),
            png: None,
        }),
        Err(fail) => {
            remove_outputs(&[opts.wav.as_deref(), opts.video.as_deref()]);
            Err(fail.msg)
        }
    }
}

/// Remove the outputs a stopped or failed render was writing: a partial WAV/MP4 is not a
/// render, and the caller named these paths for this run.
fn remove_outputs(paths: &[Option<&Path>]) {
    for path in paths.iter().flatten() {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_project::rack::RackSource;
    use std::collections::BTreeMap;

    /// A scratch file path under the system temp dir, unique per test name.
    fn scratch(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("owb-api-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn showcase() -> String {
        format!(
            "{}/../../examples/apex-live-showcase/apex-live-showcase.owb",
            env!("CARGO_MANIFEST_DIR")
        )
    }

    fn rack_request() -> RackRequest {
        RackRequest {
            source: RackSource::Text {
                text: "OSC".to_string(),
                height: 0.6,
            },
            values: BTreeMap::new(),
            frame: 0,
            samples: 1600,
            fs: 96_000.0,
            bpm: 120.0,
        }
    }

    #[test]
    fn project_render_reports_progress_and_writes_the_wav() {
        let wav = scratch("project.wav");
        let opts = RenderOptions {
            wav: Some(wav.clone()),
            res: 64,
            ..RenderOptions::default()
        };
        let mut reports = 0u64;
        let mut last = None;
        let summary = render_project_file(&showcase(), &opts, &mut |p| {
            reports += 1;
            last = Some(p.done);
            p.done == reports
        })
        .expect("the showcase renders");
        assert_eq!(reports, summary.frames, "one report per frame");
        assert_eq!(last, Some(summary.frames));
        assert!(summary.video.is_none() && summary.png.is_none());
        assert_eq!(
            std::fs::metadata(&wav).expect("wav written").len() > 44,
            true
        );
        let _ = std::fs::remove_file(&wav);
    }

    #[test]
    fn project_render_stops_on_the_hook_and_removes_the_output() {
        let wav = scratch("project-cancel.wav");
        let opts = RenderOptions {
            wav: Some(wav.clone()),
            res: 64,
            ..RenderOptions::default()
        };
        let err = render_project_file(&showcase(), &opts, &mut |p| p.done < 1)
            .expect_err("stopping on the first frame is a cancelled render");
        assert_eq!(err, "cancelled");
        assert!(!wav.exists(), "a cancelled render leaves no partial wav");
    }

    #[test]
    fn project_render_refuses_nothing_to_render() {
        let opts = RenderOptions::default();
        let err =
            render_project_file(&showcase(), &opts, &mut |_| true).expect_err("no output named");
        assert!(err.contains("nothing to render"), "{err}");
    }

    #[test]
    fn rack_render_writes_the_frames_and_the_wav_and_reports_each_frame() {
        let wav = scratch("rack.wav");
        let opts = RackRenderOptions {
            request: rack_request(),
            frames: 4,
            res: 64,
            look: "scope".to_string(),
            profile: "ideal-dc".to_string(),
            exposure: 1.0,
            bloom: 0.5,
            halo: 0.3,
            persistence: 0.04,
            wav: Some(wav.clone()),
            video: None,
        };
        let mut reports = Vec::new();
        let summary = render_rack(&opts, &mut |p| {
            reports.push(p.done);
            true
        })
        .expect("the rack renders");
        assert_eq!(reports, vec![1, 2, 3, 4]);
        assert_eq!(summary.frames, 4);
        assert_eq!(summary.fps, 60.0, "1600 samples at 96 kHz is 60 fps");
        let bytes = std::fs::metadata(&wav).expect("wav written").len() as i64;
        // The sample data is 4 frames x 1600 samples x 2 ch x 3 bytes, plus hound's header.
        let data = 4 * 1600 * 2 * 3;
        let header = bytes - data;
        assert!(
            (44..128).contains(&header),
            "expected a WAV header under 128 bytes, got {header}"
        );
        let _ = std::fs::remove_file(&wav);
    }

    #[test]
    fn rack_render_stops_on_the_hook_and_removes_the_output() {
        let wav = scratch("rack-cancel.wav");
        let opts = RackRenderOptions {
            request: rack_request(),
            frames: 4,
            res: 64,
            look: "scope".to_string(),
            profile: "ideal-dc".to_string(),
            exposure: 1.0,
            bloom: 0.5,
            halo: 0.3,
            persistence: 0.04,
            wav: Some(wav.clone()),
            video: None,
        };
        let err = render_rack(&opts, &mut |p| p.done < 2).expect_err("cancelled on frame 2");
        assert_eq!(err, "cancelled");
        assert!(
            !wav.exists(),
            "a cancelled rack render leaves no partial wav"
        );
    }

    #[test]
    fn rack_video_refuses_an_odd_raster() {
        let opts = RackRenderOptions {
            request: rack_request(),
            frames: 1,
            res: 65,
            look: "scope".to_string(),
            profile: "ideal-dc".to_string(),
            exposure: 1.0,
            bloom: 0.5,
            halo: 0.3,
            persistence: 0.04,
            wav: None,
            video: Some(scratch("rack-odd.mp4")),
        };
        let err = render_rack(&opts, &mut |_| true).expect_err("odd raster");
        assert!(err.contains("even raster"), "{err}");
    }

    #[test]
    fn rack_video_renders_through_ffmpeg_when_it_is_on_path() {
        if !ffmpeg_available() {
            eprintln!("ffmpeg not on PATH: skipping the rack video render");
            return;
        }
        let video = scratch("rack.mp4");
        let wav = scratch("rack-v.mp4.wav");
        let opts = RackRenderOptions {
            request: rack_request(),
            frames: 6,
            res: 128,
            look: "scope".to_string(),
            profile: "ideal-dc".to_string(),
            exposure: 1.0,
            bloom: 0.5,
            halo: 0.3,
            persistence: 0.04,
            wav: Some(wav.clone()),
            video: Some(video.clone()),
        };
        let mut reports = 0;
        let summary = render_rack(&opts, &mut |_| {
            reports += 1;
            true
        })
        .expect("the rack video renders");
        assert_eq!(reports, 6);
        assert!(summary.seconds > 0.0 && summary.seconds < 1.0);
        let size = std::fs::metadata(&video).expect("mp4 written").len();
        assert!(size > 512, "mp4 holds a clip, got {size} bytes");
        let _ = std::fs::remove_file(&video);
        let _ = std::fs::remove_file(&wav);
    }
}
