//! The post-mix preview: the tap ring → a scope raster.
//!
//! The plugin carries no editor window (D7/D9, like the other OWB plugins): this is the
//! host-free core an `Editor` backend (or any preview surface) wraps. It drains the
//! plugin's **post-mix** tap ([`OwbMixPlug::drain_tap`] — the output samples after the
//! shape + music sum, never the shape alone) into a square RGB8 frame.
//!
//! # Raster rules (the same as the show plugin's `ScopePreview`)
//!
//! - `raster` square edge in pixels (`32..=1024`, default 256), RGB8 `raster²·3` bytes,
//!   row-major, top row first, cleared to black.
//! - A finite pair `(x, y)` is clamped to `-1..=1` and mapped to the nearest pixel:
//!   `col = round((x/2 + 0.5)·(raster − 1))`, `row = round((0.5 − y/2)·(raster − 1))`
//!   (`y` points up: `+1` is the top row). Non-finite pairs are skipped; an odd trailing
//!   sample is ignored.
//! - Every drawn sample adds the trace colour `(32, 96, 64)` with saturating arithmetic —
//!   repeated hits brighten the pixel. `draw` never clears; `step` draws what the tap had
//!   and leaves the frame to accumulate (call [`MixPreview::clear`] between exposures).
//! - Deterministic: the same tap contents and settings produce the same frame bytes.

use crate::OwbMixPlug;

/// Default preview raster edge in pixels (square frame).
pub const DEFAULT_RASTER: u32 = 256;
/// Default preview frame rate in frames per second (pacing is the caller's job).
pub const DEFAULT_FPS: f64 = 30.0;
/// Smallest / largest accepted raster edge in pixels (inclusive).
pub const MIN_RASTER: u32 = 32;
/// Largest accepted raster edge in pixels (inclusive).
pub const MAX_RASTER: u32 = 1024;
/// Smallest / largest accepted preview frame rate in frames per second (inclusive).
pub const MIN_FPS: f64 = 1.0;
/// Largest accepted preview frame rate in frames per second (inclusive).
pub const MAX_FPS: f64 = 240.0;
/// Background RGB of a cleared frame.
pub const BACKGROUND: [u8; 3] = [0, 0, 0];
/// RGB added to a pixel per drawn stereo sample.
pub const TRACE: [u8; 3] = [32, 96, 64];

/// Preview settings: square raster edge and preview frame rate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewSettings {
    /// Square frame edge in pixels (`32..=1024`, default 256).
    pub raster: u32,
    /// Preview frame rate in frames per second (`1..=240`, default 30).
    pub fps: f64,
}

impl Default for PreviewSettings {
    fn default() -> Self {
        Self {
            raster: DEFAULT_RASTER,
            fps: DEFAULT_FPS,
        }
    }
}

impl PreviewSettings {
    /// Validate the settings; out-of-range or non-finite values are an `Err`.
    pub fn validate(&self) -> Result<(), String> {
        if !(MIN_RASTER..=MAX_RASTER).contains(&self.raster) {
            return Err(format!(
                "preview: raster must be in {MIN_RASTER}..={MAX_RASTER}, got {}",
                self.raster
            ));
        }
        if !(self.fps.is_finite() && (MIN_FPS..=MAX_FPS).contains(&self.fps)) {
            return Err(format!(
                "preview: fps must be in {MIN_FPS}..={MAX_FPS}, got {}",
                self.fps
            ));
        }
        Ok(())
    }
}

/// Map one axis value in `-1..=1` to a pixel index in `0..raster`.
fn map_axis(value: f32, raster: u32) -> u32 {
    let last = raster.saturating_sub(1) as f32;
    let scaled = (value.clamp(-1.0, 1.0) * 0.5 + 0.5).clamp(0.0, 1.0);
    (scaled * last).round() as u32
}

/// Draw interleaved stereo pairs into `frame` (RGB8, `raster²·3` bytes), accumulating.
fn draw_into(frame: &mut [u8], raster: u32, xy: &[f32]) {
    let raster_usize = raster as usize;
    for pair in xy.chunks_exact(2) {
        let (x, y) = (pair[0], pair[1]);
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        let col = map_axis(x, raster) as usize;
        let row = map_axis(-y, raster) as usize;
        let index = (row * raster_usize + col) * 3;
        if let Some(pixel) = frame.get_mut(index..index + 3) {
            for (channel, add) in pixel.iter_mut().zip(TRACE) {
                *channel = channel.saturating_add(add);
            }
        }
    }
}

/// The host-free post-mix preview rasterizer.
#[derive(Debug, Clone)]
pub struct MixPreview {
    settings: PreviewSettings,
    frame: Vec<u8>,
    /// Reused drain buffer for [`MixPreview::step`] (no per-call allocation).
    scratch: Vec<f32>,
}

impl MixPreview {
    /// A cleared rasterizer for `settings` (`Err` for out-of-range values).
    pub fn new(settings: PreviewSettings) -> Result<Self, String> {
        settings.validate()?;
        let len = settings.raster as usize * settings.raster as usize * 3;
        let mut preview = Self {
            settings,
            frame: vec![0u8; len],
            scratch: Vec::new(),
        };
        preview.clear();
        Ok(preview)
    }

    /// The settings this rasterizer is built for.
    pub fn settings(&self) -> PreviewSettings {
        self.settings
    }

    /// Replace the settings (validated) and reset the frame to the background.
    pub fn set_settings(&mut self, settings: PreviewSettings) -> Result<(), String> {
        settings.validate()?;
        self.settings = settings;
        let len = settings.raster as usize * settings.raster as usize * 3;
        self.frame = vec![0u8; len];
        self.clear();
        Ok(())
    }

    /// Clear every pixel to the background colour.
    pub fn clear(&mut self) {
        for pixel in self.frame.chunks_exact_mut(3) {
            pixel.copy_from_slice(&BACKGROUND);
        }
    }

    /// Draw interleaved stereo pairs (`[x0, y0, …]`) into the current frame.
    pub fn draw(&mut self, xy: &[f32]) {
        draw_into(&mut self.frame, self.settings.raster, xy);
    }

    /// Drain `plug`'s post-mix tap and draw it into the current frame. Returns how many
    /// samples were drawn (whole pairs; a trailing odd sample is left for the next step — it
    /// cannot happen, the tap is written a pair at a time).
    pub fn step(&mut self, plug: &OwbMixPlug) -> usize {
        self.scratch.clear();
        plug.drain_tap(&mut self.scratch);
        let pairs = self.scratch.len() & !1;
        draw_into(
            &mut self.frame,
            self.settings.raster,
            &self.scratch[..pairs],
        );
        pairs
    }

    /// The RGB8 frame (`raster · raster · 3` bytes, row-major, top row first).
    pub fn frame_rgb(&self) -> &[u8] {
        &self.frame
    }
}
