//! Editor-thread preview core for the show plugin.
//!
//! The embedded Stage window in the CLAP plugin is **deferred** (D7/D9: neither plugin
//! carries a GUI toolkit, the window output lives in the app / `owb scope`, and an embedded
//! webview cannot be verified headlessly). This module is the host-free, std-only core a
//! future `Editor` backend wraps:
//!
//! - [`PreviewSettings`] — preview raster, fps and the fullscreen toggle for the future
//! OS-window `Editor`, persisted in the plugin state under `"preview"` (state options,
//! **never host parameters** — D14).
//! - [`ScopePreview`] — a deterministic RGB8 scope rasterizer: stereo interleaved XY pairs
//! (`x = left`, `y = right`, clamped to `-1..=1`) drawn into a square frame.
//! - [`ShowPreview`] — the editor-thread step: drain the plugin's audio ring through
//! [`TapConsumer`], feed the loaded [`ShowHost`] a preview-fps transport clock, and
//! rasterise the drained interleaved samples.
//!
//! # Editor-thread pacing contract
//!
//! The caller owns the editor loop and paces [`ShowPreview::step`] at
//! `preview.settings().fps` using [`ShowPreview::interval`] (the `1 / fps` period as a
//! [`std::time::Duration`]): sleep until the next deadline, call `step` once per period,
//! and read the raster with [`ShowPreview::frame_rgb`]. `step` itself never sleeps and
//! never looks at a wall clock — deterministic pacing is the caller's job, so the same
//! ring contents and settings always produce the same frame bit for bit.
//! [`ShowPreview::frames`] returns the number of **completed** `step` calls (the step
//! counter that also drives the preview transport beat); [`ShowPreview::clear_frame`]
//! clears the raster to black while keeping that counter and the tap state intact.
//!
//! Nothing here runs on the audio thread, and nothing locks or waits on the audio side: the
//! ring is consumed at the preview's own pace (audio side never blocks; a full ring drops,
//! see [`crate::Ring`]). The full Stage web UI lives in `app/web`; the plugin core only
//! draws the trace the editor window would host.
//!
//! # Raster rules
//!
//! A [`ScopePreview`] owns one square RGB8 frame of `raster * raster * 3` bytes (row-major,
//! top row first), cleared to the background colour `(0, 0, 0)` (black).
//!
//! - **Mapping**: a finite pair `(x, y)` is clamped to `-1..=1`, then mapped to the nearest
//! pixel edge:
//! `col = round((x / 2 + 0.5) * (raster - 1))`
//! `row = round((0.5 - y / 2) * (raster - 1))`
//! so `(-1, +1)` is the top-left corner, `(+1, -1)` the bottom-right, and `(0, 0)` the
//! centre pixel (`raster / 2`, `raster / 2` on even rasters — e.g. `(128, 128)` at 256).
//! The Y axis points up: a positive `y` is the upper half of the frame.
//! - **Non-finite input**: a pair where either `x` or `y` is NaN or infinite is skipped (it
//! draws nothing); an odd trailing sample is ignored (only whole pairs are drawn).
//! - **Brightness accumulation**: every drawn sample adds the fixed trace colour
//! `(32, 96, 64)` (R, G, B) to its pixel with saturating `u8` arithmetic — repeated hits
//! brighten the pixel up to `(255, 255, 255)`. `draw_interleaved` accumulates into the
//! current frame; it never clears implicitly — call [`ScopePreview::clear`] between
//! frames (or use [`ShowPreview::step`], which clears at the start of every step).
//! - **Determinism**: no RNG, no clock, no floating-point accumulation beyond the per-sample
//! mapping formula above; the same settings and the same input pairs produce bit-for-bit
//! identical frames.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use owb_react::{TapFrame, TapSettings};
use serde::{Deserialize, Serialize};

use crate::clock::ShowClock;
use crate::consumer::TapConsumer;
use crate::ring::Ring;
use crate::show::ShowHost;

/// Default preview raster edge in pixels (square frame).
pub const DEFAULT_PREVIEW_RASTER: u32 = 256;
/// Default preview frame rate in frames per second.
pub const DEFAULT_PREVIEW_FPS: f64 = 30.0;
/// Smallest accepted preview raster edge in pixels (inclusive).
pub const MIN_PREVIEW_RASTER: u32 = 32;
/// Largest accepted preview raster edge in pixels (inclusive).
pub const MAX_PREVIEW_RASTER: u32 = 1024;
/// Smallest accepted preview frame rate in frames per second (inclusive).
pub const MIN_PREVIEW_FPS: f64 = 1.0;
/// Largest accepted preview frame rate in frames per second (inclusive).
pub const MAX_PREVIEW_FPS: f64 = 240.0;

/// Background RGB of a cleared preview frame (black).
const BACKGROUND: [u8; 3] = [0, 0, 0];
/// RGB added to a pixel per drawn stereo sample (saturating accumulation).
const TRACE_RGB: [u8; 3] = [32, 96, 64];
/// Channels in the ring layout: stereo interleaved `[L, R, …]` (`x = L`, `y = R`).
const CHANNELS: usize = 2;

/// Preview settings: square raster edge in pixels, preview frame rate and the OS-window
/// fullscreen toggle for the future `Editor`.
///
/// State options persisted under `"preview"` — **never host parameters** (D14): screen-class
/// settings do not change the audio. Declared field order (`raster`, `fps`, `fullscreen`) is
/// the golden JSON order; a missing field/object falls back to the defaults, an unknown key
/// is rejected. `fullscreen` is the OS-window fullscreen toggle a future `Editor` backend
/// applies; it is persisted with the raster/fps in the one `"preview"` state field.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PreviewSettings {
    /// Square frame edge in pixels (`32..=1024`, default 256).
    pub raster: u32,
    /// Preview frame rate in frames per second (finite, `1..=240`, default 30).
    pub fps: f64,
    /// OS-window fullscreen toggle a future `Editor` applies (default `false`; absent in
    /// older state JSON also loads as `false`). Persisted with the raster/fps in the one
    /// `"preview"` state field.
    pub fullscreen: bool,
}

impl Default for PreviewSettings {
    fn default() -> Self {
        Self {
            raster: DEFAULT_PREVIEW_RASTER,
            fps: DEFAULT_PREVIEW_FPS,
            fullscreen: false,
        }
    }
}

impl PreviewSettings {
    /// Validate the preview settings. Out-of-range or non-finite values are an `Err`, never
    /// a panic.
    pub fn validate(&self) -> Result<(), String> {
        if !(MIN_PREVIEW_RASTER..=MAX_PREVIEW_RASTER).contains(&self.raster) {
            return Err(format!(
                "preview: raster must be in {MIN_PREVIEW_RASTER}..={MAX_PREVIEW_RASTER}, got {}",
                self.raster
            ));
        }
        if !self.fps.is_finite() {
            return Err(format!("preview: fps must be finite, got {}", self.fps));
        }
        if !(MIN_PREVIEW_FPS..=MAX_PREVIEW_FPS).contains(&self.fps) {
            return Err(format!(
                "preview: fps must be in {MIN_PREVIEW_FPS}..={MAX_PREVIEW_FPS}, got {}",
                self.fps
            ));
        }
        Ok(())
    }
}

/// Map one axis value in `-1..=1` to a pixel index in `0..raster`: nearest pixel of the
/// linearly scaled range (`-1` → `0`, `+1` → `raster - 1`, `0` → the centre).
fn map_axis(value: f32, raster: u32) -> u32 {
    let last = raster.saturating_sub(1) as f32;
    let scaled = (value.clamp(-1.0, 1.0) * 0.5 + 0.5).clamp(0.0, 1.0);
    (scaled * last).round() as u32
}

/// Deterministic scope rasterizer: draws stereo interleaved XY pairs (`x = left`,
/// `y = right`) into a square RGB8 frame at `settings.raster`.
///
/// Owned by the editor thread; the audio thread never calls it. See the module docs for the
/// mapping, brightness-accumulation and background rules.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopePreview {
    /// The validated settings the frame and mapping are built for.
    settings: PreviewSettings,
    /// Row-major RGB8 frame: `raster * raster * 3` bytes, top row first.
    frame: Vec<u8>,
}

impl ScopePreview {
    /// Creates a rasterizer with `settings` and a cleared frame. `Err` for out-of-range
    /// raster/fps (see [`PreviewSettings::validate`]).
    pub fn new(settings: PreviewSettings) -> Result<Self, String> {
        settings.validate()?;
        let mut preview = Self {
            settings,
            frame: Vec::new(),
        };
        let len = preview.frame_len();
        preview.frame = vec![0u8; len];
        preview.clear();
        Ok(preview)
    }

    /// The settings this rasterizer is currently built for.
    pub fn settings(&self) -> PreviewSettings {
        self.settings
    }

    /// Replaces the settings after validating them and resets the frame to the cleared
    /// background at the new raster. `Err` leaves the previous settings and frame untouched.
    pub fn set_settings(&mut self, settings: PreviewSettings) -> Result<(), String> {
        settings.validate()?;
        self.settings = settings;
        let len = self.frame_len();
        self.frame = vec![0u8; len];
        self.clear();
        Ok(())
    }

    /// Clears every pixel to the background colour (black).
    pub fn clear(&mut self) {
        for pixel in self.frame.chunks_exact_mut(3) {
            pixel.copy_from_slice(&BACKGROUND);
        }
    }

    /// Draws interleaved stereo pairs `[x0, y0, x1, y1, …]` (`x = left`, `y = right`) into
    /// the current frame, accumulating brightness. An odd trailing sample is ignored;
    /// non-finite pairs are skipped. Never clears implicitly.
    pub fn draw_interleaved(&mut self, xy: &[f32]) {
        let raster = self.settings.raster;
        let raster_usize = raster as usize;
        for pair in xy.chunks_exact(CHANNELS) {
            let (x, y) = (pair[0], pair[1]);
            if !x.is_finite() || !y.is_finite() {
                continue;
            }
            let col = map_axis(x, raster) as usize;
            // Y points up: negating maps +1 to the top row (row 0) and -1 to the bottom.
            let row = map_axis(-y, raster) as usize;
            let index = (row * raster_usize + col) * 3;
            if let Some(pixel) = self.frame.get_mut(index..index + 3) {
                for (channel, add) in pixel.iter_mut().zip(TRACE_RGB) {
                    *channel = channel.saturating_add(add);
                }
            }
        }
    }

    /// The RGB8 frame (`raster * raster * 3` bytes, row-major, top row first).
    pub fn frame_rgb(&self) -> &[u8] {
        &self.frame
    }

    /// Length of the RGB8 frame in bytes for the current raster (`raster * raster * 3`).
    fn frame_len(&self) -> usize {
        let edge = self.settings.raster as usize;
        edge * edge * 3
    }
}

/// The editor-thread preview step: drains the plugin's audio ring, feeds the loaded
/// [`ShowHost`] a transport clock at the preview fps and rasterises the drained interleaved
/// samples into a [`ScopePreview`].
///
/// Never called from the audio thread; never locks the audio side (the ring is lock-free and
/// the show host mutex is the plugin's own `try_lock`-guarded host, which the audio callback
/// never blocks on — a contended audio block simply skips its show update).
#[derive(Debug)]
pub struct ShowPreview {
    /// The scope rasterizer the drained samples are drawn into.
    scope: ScopePreview,
    /// Visual-side tap consumer: the drained samples are also fed through the same
    /// `Ring → Tap → AudioBridge` consumer the live visual thread uses (its tap state stays
    /// in step with the stream; the frames are not needed by the preview).
    consumer: TapConsumer,
    /// Effective sample rate the tap and preview clock run at.
    sample_rate: f64,
    /// Fixed-size pop buffer, sized one analysis frame of stereo samples so the pop
    /// chunking matches [`TapConsumer::drain`].
    scratch: Vec<f32>,
    /// One-chunk staging ring so the drained even-prefix samples can be handed to
    /// [`TapConsumer::drain`] (which consumes a [`Ring`]) after being drawn.
    stage: Ring,
    /// Reused output for the tap frames produced by the staging drain.
    tap_frames: Vec<TapFrame>,
    /// Preview step counter: step `k` reports beat `k * (fallback bpm / 60) / fps`.
    frame: u64,
}

impl ShowPreview {
    /// Creates a preview at `sample_rate` Hz with `settings`. `Err` for invalid settings;
    /// a non-finite or non-positive sample rate falls back to
    /// [`ShowClock::FALLBACK_SAMPLE_RATE`] (48 kHz).
    pub fn new(sample_rate: f64, settings: PreviewSettings) -> Result<Self, String> {
        let scope = ScopePreview::new(settings)?;
        let sample_rate = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            ShowClock::FALLBACK_SAMPLE_RATE
        };
        let consumer = TapConsumer::new(sample_rate, TapSettings::default());
        let chunk = consumer
            .tap()
            .samples_per_frame()
            .saturating_mul(CHANNELS)
            .max(CHANNELS);
        let mut scratch = Vec::new();
        scratch.resize(chunk, 0.0);
        Ok(Self {
            scope,
            consumer,
            sample_rate,
            scratch,
            stage: Ring::new(chunk),
            tap_frames: Vec::new(),
            frame: 0,
        })
    }

    /// One editor-thread preview step: clears the frame, drains every queued sample from
    /// `ring` (in whole stereo pairs — an odd tail sample is dropped like
    /// [`TapConsumer::drain`] does), draws the drained pairs into the scope and feeds the
    /// same stream through the [`TapConsumer`]; then reports a transport clock at the
    /// preview fps (`playing = true`, fallback 120 bpm, beat `k * 2 / fps` for step `k`) to
    /// `show`. Returns how many samples were drawn (even, `0` on an empty ring).
    ///
    /// The frame is cleared at the start of the step, so an empty ring leaves a blank frame
    /// and the frame always reflects exactly the samples drained by this step.
    pub fn step(&mut self, ring: &Ring, show: &Arc<Mutex<ShowHost>>) -> usize {
        self.scope.clear();
        let mut drawn = 0usize;
        loop {
            let n = ring.pop_into(&mut self.scratch);
            if n == 0 {
                break;
            }
            let even = n - (n % CHANNELS);
            if even == 0 {
                continue;
            }
            self.scope.draw_interleaved(&self.scratch[..even]);
            drawn += even;
            // Feed the same even-prefix stream to the tap consumer through the one-chunk
            // staging ring (capacity >= chunk, drained empty each time, so it always fits).
            let written = self.stage.push_slice(&self.scratch[..even]);
            if written > 0 {
                self.tap_frames.clear();
                let _ = self.consumer.drain(&self.stage, &mut self.tap_frames);
            }
        }

        let bpm = ShowClock::FALLBACK_BPM;
        let fps = self.scope.settings().fps;
        let clock = ShowClock {
            playing: true,
            tempo_bpm: bpm,
            beat: self.frame as f64 * (bpm / 60.0) / fps,
            sample_rate: self.sample_rate,
            bar_beats: crate::clock::DEFAULT_BAR_BEATS,
        };
        {
            let mut host = show.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = host.feed_transport(&clock);
        }
        self.frame = self.frame.wrapping_add(1);
        drawn
    }

    /// The RGB8 frame of the last step (`raster * raster * 3` bytes).
    pub fn frame_rgb(&self) -> &[u8] {
        self.scope.frame_rgb()
    }

    /// The editor pacing period for the current settings: `1 / fps` as a
    /// [`Duration`]. Validated settings keep `fps` finite and `1..=240`, so the conversion
    /// cannot overflow; the editor loop sleeps this long between [`ShowPreview::step`]
    /// calls.
    pub fn interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / self.scope.settings().fps)
    }

    /// Number of completed [`ShowPreview::step`] calls (the preview's frame counter).
    pub fn frames(&self) -> u64 {
        self.frame
    }

    /// Clears the raster to the black background without touching the frame counter or the
    /// tap state. The next [`ShowPreview::step`] clears it again anyway; this is for an
    /// editor that wants to drop the displayed trace between steps.
    pub fn clear_frame(&mut self) {
        self.scope.clear();
    }

    /// The preview settings the rasterizer is built for.
    pub fn settings(&self) -> PreviewSettings {
        self.scope.settings()
    }
}
