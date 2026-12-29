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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use owb_audio::music::MusicBed;
use owb_core::frame::Frame;
use owb_dsp::mix::{mix_into, MixGains};
use owb_graph::{FrameCtx, Registry};
use owb_project::rack::{frame_samples, mix_gains, rack_graph, RackMix, RackRequest};
use owb_project::{parse_project, MixSource, OscLook};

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

/// The channel-B mixer block prepared for one `render_rack` run (`docs/rack-mixer.md` §7).
struct RackMixRender {
    /// The loaded stereo WAV bed for `source = file` (`None` for `none`).
    bed: Option<MusicBed>,
    /// The constant gains every frame is mixed with (`rack::mix_gains`, all-zero when muted).
    gains: MixGains,
    /// `mix.mute`: the output is exact silence whatever the source says.
    mute: bool,
}

/// Validate a request's optional mix block and load its bed once, before any output is
/// written: `stream` cannot be rendered offline, a `file` source needs a readable stereo
/// WAV, and `mute` zeroes the gains. Errors use the Rack's `rack: …` wording (the stream
/// refusal carries the render's own sentence).
fn prepare_rack_mix(
    mix: Option<&RackMix>,
    values: &BTreeMap<String, f64>,
    fs: f64,
) -> Result<RackMixRender, Fail> {
    let source = mix.map_or(MixSource::None, |mix| mix.source);
    let mute = mix.is_some_and(|mix| mix.mute);
    let bed =
        match source {
            MixSource::None => None,
            MixSource::Stream => return Err(Fail::failed(
                "rack render: a stream cannot be rendered — choose a file or turn channel B off"
                    .to_string(),
            )),
            MixSource::File => {
                let path = mix
                    .and_then(|mix| mix.path.as_deref())
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| Fail::failed("rack: mix file path is empty".to_string()))?;
                let bed = MusicBed::load(Path::new(path), fs)
                    .map_err(|err| Fail::failed(format!("rack: mix file {err}")))?;
                Some(bed)
            }
        };
    let gains = if mute {
        // `rack_gains(mute = true)` zeroes all four gains: exact silence everywhere.
        MixGains::new([0.0, 0.0], [0.0, 0.0])
    } else {
        mix_gains(values, bed.is_some())
    };
    Ok(RackMixRender { bed, gains, mute })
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

        // The mixer: validate the request's optional block and load its bed once, before
        // any output file is created (`stream` is refused; `mute` zeroes the gains).
        let mix = prepare_rack_mix(opts.request.mix.as_ref(), &opts.request.values, fs)?;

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
            let mut frame = plan
                .eval_frame(&ctx)
                .map_err(|e| Fail::failed(format!("frame {k}: {e}")))?;
            // The Rack mixer before the tube: channel B is the bed slice `k·n..k·n+n`, the
            // gains constant (no ramp — offline parity), `mute` exact silence. The video
            // and the WAV both carry the post-mix frame.
            if mix.mute {
                mix_into(&mut frame.xy, &[], mix.gains);
            } else if mix.bed.is_some() || mix.gains != MixGains::SHAPE_ONLY {
                let frame_n = frame.n;
                let music: &[f32] = mix.bed.as_ref().map_or(&[], |bed| bed.frame(k, frame_n));
                mix_into(&mut frame.xy, music, mix.gains);
            }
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
            "{}/../../tests/data/showcase/showcase.owb",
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
            mix: None,
            tap_modulators: Vec::new(),
            motion_tracks: None,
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

    // ---- the Rack mixer in `render_rack` (`docs/rack-mixer.md` §7) ----------------------

    /// A stereo 16-bit PCM WAV at `rate` with `pairs` deterministic sample pairs.
    fn write_bed(path: &Path, rate: u32, pairs: usize) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("create the bed wav");
        for i in 0..pairs {
            let l = (i % 101) as f32 / 128.0 - 0.39;
            let r = 0.4 - (i % 97) as f32 / 128.0;
            writer
                .write_sample((l * 32767.0).round() as i16)
                .expect("write left");
            writer
                .write_sample((r * 32767.0).round() as i16)
                .expect("write right");
        }
        writer.finalize().expect("finalise the bed wav");
    }

    /// A mono 16-bit PCM WAV (not a valid channel-B bed).
    fn write_mono_wav(path: &Path, rate: u32, samples: usize) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("create the mono wav");
        for i in 0..samples {
            writer
                .write_sample(((i % 64) as i16 - 32) * 100)
                .expect("write sample");
        }
        writer.finalize().expect("finalise the mono wav");
    }

    /// The raw Rack frames for `0..frames` (no mixer), the build `render_rack` runs.
    fn rack_frames(req: &RackRequest, frames: u64) -> Vec<Frame> {
        let registry = Registry::builtin();
        let n = frame_samples(req);
        let fs = req.fs;
        let mut out = Vec::new();
        for k in 0..frames {
            let mut r = req.clone();
            r.frame = k;
            let graph = rack_graph(&r).expect("the rack graph builds");
            let mut plan = graph.compile(&registry).expect("the rack graph compiles");
            let ctx = FrameCtx::new(k, n, fs);
            out.push(plan.eval_frame(&ctx).expect("the rack frame evaluates"));
        }
        out
    }

    /// Render `req` for `frames` frames to a WAV and return the scratch path.
    fn render_rack_wav(req: &RackRequest, frames: u64, wav: &Path) {
        let opts = RackRenderOptions {
            request: req.clone(),
            frames,
            res: 64,
            look: "scope".to_string(),
            profile: "ideal-dc".to_string(),
            exposure: 1.0,
            bloom: 0.5,
            halo: 0.3,
            persistence: 0.04,
            wav: Some(wav.to_path_buf()),
            video: None,
        };
        render_rack(&opts, &mut |_| true).expect("the rack render succeeds");
    }

    #[test]
    fn rack_render_without_mix_is_bit_identical_to_the_pure_graph() {
        let wav_none = scratch("rack-none.wav");
        let wav_empty_block = scratch("rack-empty-mix.wav");
        let reference = scratch("rack-none-ref.wav");
        let req = rack_request();

        render_rack_wav(&req, 3, &wav_none);

        // An explicit empty mix block (source none, unmuted) and default values is the
        // same output: the mixer is the identity.
        let mut with_none = req.clone();
        with_none.mix = Some(RackMix {
            source: MixSource::None,
            path: None,
            device: None,
            mute: false,
        });
        render_rack_wav(&with_none, 3, &wav_empty_block);

        // The pre-mixer golden bytes: the raw graph frames written by the same WAV writer.
        let frames = rack_frames(&req, 3);
        write_wav(&reference, &frames, req.fs).expect("write the reference wav");

        let plain = std::fs::read(&wav_none).expect("plain wav");
        assert_eq!(
            plain,
            std::fs::read(&reference).expect("reference wav"),
            "no mix block = the pure graph frames"
        );
        assert_eq!(
            plain,
            std::fs::read(&wav_empty_block).expect("empty mix wav"),
            "source none with default values is the identity"
        );
        for path in [&wav_none, &wav_empty_block, &reference] {
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn rack_render_with_a_bed_matches_hand_computed_mix_into_for_every_law() {
        let n = 1600u32; // `rack_request()`: no scan values, samples = 1600
        for (law_idx, law) in [
            (0.0, owb_dsp::mix::FaderLaw::Linear),
            (1.0, owb_dsp::mix::FaderLaw::EqualPower),
            (2.0, owb_dsp::mix::FaderLaw::Smooth),
        ] {
            let tag = format!("law{}", law_idx as u32);
            let wav = scratch(&format!("rack-mix-{tag}.wav"));
            let reference = scratch(&format!("rack-mix-{tag}-ref.wav"));
            let bed_path = scratch(&format!("rack-bed-{tag}.wav"));
            write_bed(&bed_path, 96_000, 3 * n as usize);

            let mut req = rack_request();
            req.values.insert("mix.gain_a".to_string(), -6.0);
            req.values.insert("mix.gain_b".to_string(), 0.0);
            req.values.insert("mix.xfade".to_string(), 0.5);
            req.values.insert("mix.law".to_string(), law_idx);
            req.mix = Some(RackMix {
                source: MixSource::File,
                path: Some(bed_path.display().to_string()),
                device: None,
                mute: false,
            });
            render_rack_wav(&req, 3, &wav);

            // Hand-computed expectation: the plain frames through `mix_into` with the same
            // gains (the registry resolves to the same f32 literals).
            let bed = MusicBed::load(&bed_path, req.fs).expect("load the bed");
            let gains = mix_gains(&req.values, true);
            assert_eq!(
                gains,
                owb_dsp::mix::rack_gains(-6.0, 0.0, 0.5, law, true, false),
                "{law:?}: mix_gains resolves the four ids through the registry"
            );
            let mut expected = rack_frames(&req, 3);
            for (k, frame) in expected.iter_mut().enumerate() {
                let frame_n = frame.n;
                let music = bed.frame(k as u64, frame_n).to_vec();
                mix_into(&mut frame.xy, &music, gains);
            }
            write_wav(&reference, &expected, req.fs).expect("write the reference wav");

            let got = std::fs::read(&wav).expect("mixed wav");
            let want = std::fs::read(&reference).expect("reference wav");
            assert_eq!(got, want, "{law:?}: post-mix frame must be bit-identical");
            // The mixed output differs from the plain render (channel A is gained, B summed).
            let plain = scratch(&format!("rack-mix-{tag}-plain.wav"));
            render_rack_wav(&rack_request(), 3, &plain);
            assert_ne!(
                got,
                std::fs::read(&plain).expect("plain wav"),
                "{law:?}: the bed must change the rendered output"
            );
            for path in [&wav, &reference, &bed_path, &plain] {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    #[test]
    fn rack_render_mute_zeroes_the_output() {
        let bed_path = scratch("rack-mute-bed.wav");
        write_bed(&bed_path, 96_000, 3 * 1600);
        for (tag, source) in [("file", MixSource::File), ("none", MixSource::None)] {
            let wav = scratch(&format!("rack-mute-{tag}.wav"));
            let mut req = rack_request();
            req.values.insert("mix.gain_a".to_string(), 0.0);
            req.values.insert("mix.gain_b".to_string(), 6.0);
            req.values.insert("mix.xfade".to_string(), 0.5);
            req.mix = Some(RackMix {
                source,
                path: if source == MixSource::File {
                    Some(bed_path.display().to_string())
                } else {
                    None
                },
                device: None,
                mute: true,
            });
            render_rack_wav(&req, 3, &wav);
            let (samples, _) = crate::wav::read_stereo(&wav).expect("read the muted wav");
            assert!(
                samples.iter().all(|&s| s == 0.0),
                "{tag}: mute must write silence (first non-zero: {:?})",
                samples.iter().find(|&&s| s != 0.0)
            );
            let _ = std::fs::remove_file(&wav);
        }
        let _ = std::fs::remove_file(&bed_path);
    }

    #[test]
    fn rack_render_refuses_a_stream_mix_offline() {
        let wav = scratch("rack-stream.wav");
        let mut req = rack_request();
        req.mix = Some(RackMix {
            source: MixSource::Stream,
            path: None,
            device: Some("alsa:hw:1,0".into()),
            mute: false,
        });
        let opts = RackRenderOptions {
            request: req,
            frames: 2,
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
        let err = render_rack(&opts, &mut |_| true).expect_err("a stream cannot be rendered");
        assert_eq!(
            err,
            "rack render: a stream cannot be rendered — choose a file or turn channel B off"
        );
        assert!(!wav.exists(), "a refused render leaves no output file");
    }

    #[test]
    fn rack_render_mix_file_errors_use_the_rack_wording() {
        let wav = scratch("rack-badbed.wav");
        let mono = scratch("rack-mono.wav");
        write_mono_wav(&mono, 96_000, 256);
        let missing = "/nonexistent/owb-rack-mix-bed.wav";

        let cases: Vec<(&str, Option<String>, Vec<&str>)> = vec![
            ("missing path", None, vec!["rack:", "path"]),
            ("empty path", Some("   ".into()), vec!["rack:", "path"]),
            (
                "missing file",
                Some(missing.into()),
                vec!["rack: mix file", "cannot read", "owb-rack-mix-bed.wav"],
            ),
            (
                "mono bed",
                Some(mono.display().to_string()),
                vec!["rack: mix file", "2-channel"],
            ),
        ];
        for (what, path, needles) in cases {
            let mut req = rack_request();
            req.mix = Some(RackMix {
                source: MixSource::File,
                path,
                device: None,
                mute: false,
            });
            let opts = RackRenderOptions {
                request: req,
                frames: 1,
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
            let err = render_rack(&opts, &mut |_| true)
                .expect_err("the bad mix file must fail the render");
            for needle in needles {
                assert!(
                    err.contains(needle),
                    "{what}: {err:?} must contain {needle:?}"
                );
            }
            assert!(
                !wav.exists(),
                "{what}: a failed render leaves no output file"
            );
        }
        let _ = std::fs::remove_file(&mono);
    }
}
