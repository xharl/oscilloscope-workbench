//! Host-free editor preview core (`s7-01`): preview settings and the scope rasterizer.
//!
//! D9 (decided): the in-plugin OS editor window is deferred ("instrument editor preview:
//! later (scope window standalone first)"); `owb scope` is the standalone preview
//! today. This module is the **editor-thread core** a future `Editor` backend wraps: the
//! preview settings persisted in the instrument state and a deterministic stereo-XY scope
//! rasterizer. It is `std`-only and is owned by the editor thread — the audio thread
//! (`process`) never calls it, locks it or shares a buffer with it.
//!
//! # Preview settings
//!
//! [`PreviewSettings`] is a **state option, never a host parameter** (D14 / §4.1: screen-class
//! settings are not host-automatable params; the 41-param registry set is frozen). It rides
//! in `StateOptions.preview`, defaults to [`DEFAULT_PREVIEW_RASTER`] × [`DEFAULT_PREVIEW_FPS`],
//! and is validated on every state decode ([`PreviewSettings::validate`]).
//!
//! # Raster rules (exact, deterministic — no RNG, no clock)
//!
//! The preview is a square RGB8 frame of `raster × raster` pixels (`3 * raster * raster`
//! bytes), row-major from the top-left corner, initially filled with
//! [`PREVIEW_BACKGROUND_RGB`] (`[4, 6, 10]`).
//!
//! - [`ScopePreview::draw`] consumes one stereo block: left is X, right is Y. Only
//! `min(left.len(), right.len())` pairs are drawn (a short pair is ignored). A non-finite
//! sample is treated as `0.0`; every sample is clamped to `-1.0..=1.0`.
//! - Mapping, with `last = raster - 1`:
//! - `col = round((x + 1) / 2 * last)`, clamped to `0..=last` (`-1` → left edge `0`,
//! `+1` → right edge `last`; `0` → `round(last / 2)`).
//! - `row = round((1 - y) / 2 * last)`, clamped to `0..=last` (**Y up**: `+1` → top edge
//! `0`, `-1` → bottom edge `last`; `0` → `round(last / 2)`).
//! - Brightness: each drawn sample is one hit on its pixel. A per-pixel `u8` intensity
//! accumulator starts at `0` and adds [`PREVIEW_HIT_BRIGHTNESS`] (`32`) per hit,
//! saturating at `255` (so 2 hits = 64, …, 8 hits = 255; thickness is one pixel per
//! sample — no anti-aliasing, no line interpolation between samples).
//! - Colour: a pixel with intensity `L` is `[bgR + L/4, bgG + L, bgB + L/2]` (integer
//! division, each channel saturating at `255`) — a green-dominant phosphor trace on the
//! dark background. An untouched pixel (`L = 0`) stays exactly the background.
//! - Every call mutates only `self`'s own `frame`/`work` buffers: no allocation in
//! [`ScopePreview::draw`], [`ScopePreview::clear`] or [`ScopePreview::frame_rgb`].
//! Identical inputs on identical settings produce bit-for-bit identical frames.
//!
//! [`ScopePreview::clear`] resets both the intensity accumulator and the RGB frame to the
//! background. [`ScopePreview::set_settings`] validates first; an invalid setting is
//! rejected and leaves the current settings and frame untouched. Changing `raster`
//! reallocates and clears the frame; changing only `fps` keeps the drawn frame.

use serde::{Deserialize, Serialize};

/// Default preview raster edge in pixels (`256 × 256`).
pub const DEFAULT_PREVIEW_RASTER: u32 = 256;
/// Default preview frame rate in frames per second.
pub const DEFAULT_PREVIEW_FPS: f64 = 30.0;

/// Smallest accepted preview raster edge (`32 × 32`).
pub const MIN_PREVIEW_RASTER: u32 = 32;
/// Largest accepted preview raster edge (`1024 × 1024`).
pub const MAX_PREVIEW_RASTER: u32 = 1024;
/// Smallest accepted preview frame rate (frames per second).
pub const MIN_PREVIEW_FPS: f64 = 1.0;
/// Largest accepted preview frame rate (frames per second).
pub const MAX_PREVIEW_FPS: f64 = 240.0;

/// The dark frame background (RGB8) an untouched pixel has.
pub const PREVIEW_BACKGROUND_RGB: [u8; 3] = [4, 6, 10];
/// Intensity added to a pixel per drawn sample (saturating at `255`).
pub const PREVIEW_HIT_BRIGHTNESS: u8 = 32;

/// Preview settings (state options, NEVER host params — D14; `s7-01`).
///
/// `raster` is the square frame edge in pixels (`MIN_PREVIEW_RASTER..=MAX_PREVIEW_RASTER`,
/// 32..=1024); `fps` is the editor preview frame rate (`MIN_PREVIEW_FPS..=MAX_PREVIEW_FPS`,
/// 1..=240, finite). Missing fields fall back to [`Default`] (256 px, 30 fps) and unknown
/// fields are rejected by the serde decode. Validation is explicit via
/// [`PreviewSettings::validate`] so a malformed state payload rejects the whole state.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PreviewSettings {
    /// Square frame edge in pixels, `32..=1024`.
    pub raster: u32,
    /// Preview frame rate in frames per second, finite and `1.0..=240.0`.
    pub fps: f64,
}

impl Default for PreviewSettings {
    fn default() -> Self {
        Self {
            raster: DEFAULT_PREVIEW_RASTER,
            fps: DEFAULT_PREVIEW_FPS,
        }
    }
}

impl PreviewSettings {
    /// Validate the ranges and finiteness of the preview settings.
    ///
    /// Rejects a raster outside `32..=1024` and a non-finite or out-of-range
    /// (`1.0..=240.0`) frame rate. Never panics.
    pub fn validate(&self) -> Result<(), String> {
        if !(MIN_PREVIEW_RASTER..=MAX_PREVIEW_RASTER).contains(&self.raster) {
            return Err(format!(
                "preview settings: raster {} is out of range (must be {MIN_PREVIEW_RASTER}..={MAX_PREVIEW_RASTER})",
                self.raster
            ));
        }
        if !self.fps.is_finite() {
            return Err(format!(
                "preview settings: fps {} is not finite (must be {MIN_PREVIEW_FPS}..={MAX_PREVIEW_FPS})",
                self.fps
            ));
        }
        if !(MIN_PREVIEW_FPS..=MAX_PREVIEW_FPS).contains(&self.fps) {
            return Err(format!(
                "preview settings: fps {} is out of range (must be {MIN_PREVIEW_FPS}..={MAX_PREVIEW_FPS})",
                self.fps
            ));
        }
        Ok(())
    }
}

/// Clamp a sample to `-1.0..=1.0`; non-finite input is treated as `0.0` (centre).
fn sanitize_sample(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Map a pixel intensity (`0..=255`) onto its RGB8 colour: background plus a
/// green-dominant trace (`R += L/4`, `G += L`, `B += L/2`, saturating at 255).
fn shade(level: u8) -> [u8; 3] {
    let l = level as u32;
    let r = (PREVIEW_BACKGROUND_RGB[0] as u32 + l / 4).min(255) as u8;
    let g = (PREVIEW_BACKGROUND_RGB[1] as u32 + l).min(255) as u8;
    let b = (PREVIEW_BACKGROUND_RGB[2] as u32 + l / 2).min(255) as u8;
    [r, g, b]
}

/// Editor-thread scope rasterizer (`s7-01`): draws a stereo XY trace (left = X, right = Y,
/// clamped to `-1.0..=1.0`) into a square RGB8 frame at `settings.raster`.
///
/// Owned by the editor thread; the audio thread never calls it (see the module docs for the
/// exact raster, brightness and colour rules). Deterministic: identical draw calls on the
/// same settings give bit-for-bit identical [`frame_rgb`][Self::frame_rgb] bytes.
pub struct ScopePreview {
    settings: PreviewSettings,
    /// RGB8 frame, `raster * raster * 3` bytes, row-major from the top-left.
    frame: Vec<u8>,
    /// Per-pixel intensity accumulator, `raster * raster` bytes (`0..=255`, saturating).
    work: Vec<u8>,
}

impl ScopePreview {
    /// Create a preview at `settings`, validating them first (`Err` leaves nothing
    /// allocated). The frame starts cleared to [`PREVIEW_BACKGROUND_RGB`].
    pub fn new(settings: PreviewSettings) -> Result<Self, String> {
        settings.validate()?;
        let pixels = (settings.raster as usize) * (settings.raster as usize);
        let mut preview = Self {
            settings,
            frame: vec![0; pixels * 3],
            work: vec![0; pixels],
        };
        preview.clear();
        Ok(preview)
    }

    /// The current preview settings.
    pub fn settings(&self) -> PreviewSettings {
        self.settings
    }

    /// Replace the preview settings. Validates first: `Err` leaves the current settings and
    /// frame untouched. A raster change reallocates and clears the frame; a change to `fps`
    /// only keeps the drawn frame.
    pub fn set_settings(&mut self, settings: PreviewSettings) -> Result<(), String> {
        settings.validate()?;
        if settings.raster != self.settings.raster {
            let pixels = (settings.raster as usize) * (settings.raster as usize);
            self.frame = vec![0; pixels * 3];
            self.work = vec![0; pixels];
            self.settings = settings;
            self.clear();
        } else {
            self.settings = settings;
        }
        Ok(())
    }

    /// Clear the frame to the dark background and reset the intensity accumulator.
    pub fn clear(&mut self) {
        self.work.fill(0);
        for pixel in self.frame.chunks_exact_mut(3) {
            pixel[0] = PREVIEW_BACKGROUND_RGB[0];
            pixel[1] = PREVIEW_BACKGROUND_RGB[1];
            pixel[2] = PREVIEW_BACKGROUND_RGB[2];
        }
    }

    /// Draw one stereo block (left = X, right = Y) into the frame.
    ///
    /// Only `min(left.len(), right.len())` pairs are drawn (short pairs are ignored);
    /// non-finite samples are treated as `0.0` and every sample is clamped to `-1.0..=1.0`.
    /// Each pair is one single-pixel hit accumulating [`PREVIEW_HIT_BRIGHTNESS`] (saturating)
    /// on its pixel; see the module docs for the exact mapping and colour rules. Allocates
    /// nothing and never panics.
    pub fn draw(&mut self, left: &[f32], right: &[f32]) {
        let pairs = left.len().min(right.len());
        let edge = self.settings.raster as usize;
        if edge == 0 || self.frame.len() < edge * edge * 3 || self.work.len() < edge * edge {
            return;
        }
        let last = (edge - 1) as f32;
        let edge_i32 = edge as i32;
        for i in 0..pairs {
            let x = sanitize_sample(left[i]);
            let y = sanitize_sample(right[i]);
            // X -> column (left to right), Y -> row (Y up: +1 is the top row).
            let col = ((((x + 1.0) * 0.5) * last).round() as i32).clamp(0, edge_i32 - 1) as usize;
            let row = ((((1.0 - y) * 0.5) * last).round() as i32).clamp(0, edge_i32 - 1) as usize;
            let pixel = row * edge + col;
            let level = self.work[pixel].saturating_add(PREVIEW_HIT_BRIGHTNESS);
            self.work[pixel] = level;
            let rgb = shade(level);
            let base = pixel * 3;
            self.frame[base] = rgb[0];
            self.frame[base + 1] = rgb[1];
            self.frame[base + 2] = rgb[2];
        }
    }

    /// The RGB8 frame (`raster * raster * 3` bytes, row-major from the top-left).
    pub fn frame_rgb(&self) -> &[u8] {
        &self.frame
    }
}
