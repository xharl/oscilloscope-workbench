//! Optional Stage video output (issue #28): route the Stage frame to NDI.
//!
//! [`StageOut`] is the one frame sink the app's preview thread talks to. With the
//! crate's `ndi` feature off — and the app builds it off by default — the crate has no
//! video dependency at all and every call is a no-op, so the Stage surface behaves
//! exactly as it did before. With the feature on, [`StageOut`] owns an NDI 6 sender
//! (`grafton-ndi` loads the NDI runtime dynamically at run time; no NDI SDK is needed
//! to build) and sends the RGBA frame it is handed, the same frame the Stage view
//! paints.
//!
//! The runtime side is gated too: [`StageOut::set_config`]`(false, …)` (the app's
//! settings toggle) keeps the sender closed and every [`StageOut::send_rgba`] call
//! returns immediately. An NDI runtime that is missing or refuses the sender is
//! reported through [`StageOutStatus::error`] instead of failing the app, and the
//! failed attachment is not retried on every frame — only the next `set_config` does.
//!
//! Build note: the optional `ndi` feature pulls in `grafton-ndi`, which needs Rust 1.88;
//! the default (feature-off) build keeps the workspace's 1.80 floor.

/// NDI source name when the caller does not set one.
pub const DEFAULT_NAME: &str = "OWB Stage";
/// Longest accepted NDI source name, in characters.
pub const MAX_NAME_LEN: usize = 64;
/// Frame rate used when the caller does not pass a usable one.
pub const DEFAULT_FPS: u32 = 60;
/// Highest frame rate handed to the sender.
pub const MAX_FPS: u32 = 240;

/// Sanitize an NDI source name: control characters dropped, surrounding whitespace
/// trimmed, empty → [`DEFAULT_NAME`], truncated to [`MAX_NAME_LEN`] characters.
pub fn normalize_name(name: &str) -> String {
    let cleaned: String = name.chars().filter(|c| !c.is_control()).collect();
    let out: String = cleaned.trim().chars().take(MAX_NAME_LEN).collect();
    let out = out.trim_end();
    if out.is_empty() {
        DEFAULT_NAME.to_string()
    } else {
        out.to_string()
    }
}

/// `width * height * 4` checked, `None` for a zero dimension or an overflow.
pub fn frame_bytes(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 {
        return None;
    }
    (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)
}

/// A frame rate clamped to `1..=MAX_FPS`; non-finite or non-positive → [`DEFAULT_FPS`].
pub fn clamp_fps(fps: f64) -> u32 {
    if fps.is_finite() && fps >= 1.0 {
        fps.round().clamp(1.0, f64::from(MAX_FPS)) as u32
    } else {
        DEFAULT_FPS
    }
}

/// What the app reports to its Settings sheet for the Stage output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageOutStatus {
    /// The crate was built with the `ndi` feature.
    pub compiled: bool,
    /// The settings toggle asks for Stage output.
    pub enabled: bool,
    /// The feature is compiled and an NDI sender is attached and ready.
    pub active: bool,
    /// The normalized NDI source name the sender advertises.
    pub name: String,
    /// Frames handed to NDI since the sender attached (reset when the toggle or name
    /// changes, because the attachment is dropped and rebuilt).
    pub frames_sent: u64,
    /// The last runtime error (missing NDI runtime, refused sender, rejected frame).
    pub error: Option<String>,
}

/// The Stage frame sink (NDI behind the `ndi` feature, a no-op otherwise).
pub struct StageOut {
    enabled: bool,
    name: String,
    frames_sent: u64,
    error: Option<String>,
    #[cfg(feature = "ndi")]
    backend: Option<NdiBackend>,
    #[cfg(feature = "ndi")]
    init_failed: bool,
}

impl StageOut {
    /// Build the output closed (off) or open for `name`; opening attaches the NDI
    /// sender on the first frame, so a runtime-less machine reports the error then.
    pub fn new(enabled: bool, name: &str) -> Self {
        Self {
            enabled,
            name: normalize_name(name),
            frames_sent: 0,
            error: None,
            #[cfg(feature = "ndi")]
            backend: None,
            #[cfg(feature = "ndi")]
            init_failed: false,
        }
    }

    /// The closed output: no sender, every frame dropped.
    pub fn off() -> Self {
        Self::new(false, DEFAULT_NAME)
    }

    /// Apply the runtime settings. A changed toggle or name drops the attachment so
    /// the next frame rebuilds it (an NDI source name is fixed at sender creation,
    /// and a failed attachment is retried only here).
    pub fn set_config(&mut self, enabled: bool, name: &str) {
        let name = normalize_name(name);
        if self.name != name || self.enabled != enabled {
            #[cfg(feature = "ndi")]
            {
                self.backend = None;
                self.init_failed = false;
            }
            self.error = None;
            self.frames_sent = 0;
        }
        self.enabled = enabled;
        self.name = name;
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn frames_sent(&self) -> u64 {
        self.frames_sent
    }

    /// The feature is compiled and a ready sender is attached.
    pub fn is_active(&self) -> bool {
        #[cfg(feature = "ndi")]
        {
            self.enabled && self.backend.is_some()
        }
        #[cfg(not(feature = "ndi"))]
        {
            false
        }
    }

    /// Snapshot for the status command; clones only the name and the last error.
    pub fn status(&self) -> StageOutStatus {
        StageOutStatus {
            compiled: cfg!(feature = "ndi"),
            enabled: self.enabled,
            active: self.is_active(),
            name: self.name.clone(),
            frames_sent: self.frames_sent,
            error: self.error.clone(),
        }
    }

    /// Hand one RGBA8 frame (`pixels` is `width * height * 4` bytes; NDI ignores the
    /// alpha byte) to the output. A disabled output, a build without the feature, or
    /// an unreachable runtime is a no-op — errors are recorded once in
    /// [`Self::status`] and never surface to the caller.
    pub fn send_rgba(&mut self, width: u32, height: u32, pixels: &[u8], fps: f64) {
        if !self.enabled {
            return;
        }
        #[cfg(not(feature = "ndi"))]
        {
            let _ = (width, height, pixels, fps);
        }
        #[cfg(feature = "ndi")]
        self.send_ndi(width, height, pixels, fps);
    }

    #[cfg(feature = "ndi")]
    fn send_ndi(&mut self, width: u32, height: u32, pixels: &[u8], fps: f64) {
        let Some(expected) = frame_bytes(width, height) else {
            self.error = Some(format!("invalid frame size {width}x{height}"));
            return;
        };
        if pixels.len() < expected {
            self.error = Some(format!(
                "frame buffer is {} bytes, {width}x{height} RGBA needs {expected}",
                pixels.len()
            ));
            return;
        }
        if self.backend.is_none() {
            if self.init_failed {
                return;
            }
            match NdiBackend::open(&self.name) {
                Ok(backend) => self.backend = Some(backend),
                Err(err) => {
                    self.init_failed = true;
                    self.error = Some(err);
                    return;
                }
            }
        }
        let rate = clamp_fps(fps);
        let sent = self
            .backend
            .as_ref()
            .map(|backend| backend.send(width, height, &pixels[..expected], rate));
        match sent {
            Some(Ok(())) => {
                self.frames_sent += 1;
                self.error = None;
            }
            Some(Err(err)) => self.error = Some(err),
            None => {}
        }
    }
}

/// The attached NDI 6 sender.
#[cfg(feature = "ndi")]
struct NdiBackend {
    // Declaration order is drop order: the sender goes first, then the runtime handle
    // that keeps the loaded NDI library alive for every send.
    sender: grafton_ndi::Sender,
    _ndi: grafton_ndi::Ndi,
}

#[cfg(feature = "ndi")]
impl NdiBackend {
    fn open(name: &str) -> Result<Self, String> {
        use grafton_ndi::{Ndi, Sender, SenderOptions};
        let ndi = Ndi::new().map_err(|e| format!("NDI runtime unavailable: {e}"))?;
        let sender = Sender::new(&ndi, &SenderOptions::new(name))
            .map_err(|e| format!("NDI sender refused: {e}"))?;
        Ok(Self { sender, _ndi: ndi })
    }

    fn send(&self, width: u32, height: u32, pixels: &[u8], fps: u32) -> Result<(), String> {
        use grafton_ndi::{BorrowedVideoFrame, FrameRate, PixelFormat};
        let rate = FrameRate::new(fps, 1).map_err(|e| format!("NDI frame rate: {e}"))?;
        let frame = BorrowedVideoFrame::builder(pixels, width, height, PixelFormat::Rgba)
            .frame_rate(rate)
            .build()
            .map_err(|e| format!("NDI frame: {e}"))?;
        self.sender
            .send_video(&frame)
            .map_err(|e| format!("NDI send: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: [u8; 4 * 4 * 4] = [0x40; 4 * 4 * 4];

    #[test]
    fn off_is_a_noop_on_every_build() {
        let mut out = StageOut::off();
        for _ in 0..10 {
            out.send_rgba(4, 4, &FRAME, 60.0);
        }
        let st = out.status();
        assert!(!st.enabled);
        assert!(!st.active);
        assert_eq!(st.frames_sent, 0);
        assert_eq!(st.error, None);
        assert_eq!(st.name, DEFAULT_NAME);
        assert_eq!(st.compiled, cfg!(feature = "ndi"));
    }

    #[test]
    fn names_are_sanitized_and_bounded() {
        assert_eq!(normalize_name(""), DEFAULT_NAME);
        assert_eq!(normalize_name("   \t\n"), DEFAULT_NAME);
        assert_eq!(normalize_name("  OWB Stage  "), "OWB Stage");
        assert_eq!(normalize_name("a\0b\nc"), "abc");
        let long = "x".repeat(MAX_NAME_LEN + 20);
        let name = normalize_name(&long);
        assert_eq!(name.chars().count(), MAX_NAME_LEN);
        assert_eq!(name, "x".repeat(MAX_NAME_LEN));
        // A truncated name keeps a clean tail instead of trailing spaces.
        let spaced = format!("{}   tail", "y".repeat(MAX_NAME_LEN - 1));
        assert_eq!(normalize_name(&spaced).chars().count(), MAX_NAME_LEN - 1);
    }

    #[test]
    fn frame_bytes_is_checked() {
        assert_eq!(frame_bytes(512, 512), Some(512 * 512 * 4));
        assert_eq!(frame_bytes(0, 10), None);
        assert_eq!(frame_bytes(10, 0), None);
        assert_eq!(frame_bytes(u32::MAX, u32::MAX), None);
    }

    #[test]
    fn fps_is_clamped() {
        assert_eq!(clamp_fps(60.0), 60);
        assert_eq!(clamp_fps(59.6), 60);
        assert_eq!(clamp_fps(0.0), DEFAULT_FPS);
        assert_eq!(clamp_fps(-5.0), DEFAULT_FPS);
        assert_eq!(clamp_fps(f64::NAN), DEFAULT_FPS);
        assert_eq!(clamp_fps(f64::INFINITY), DEFAULT_FPS);
        assert_eq!(clamp_fps(1e9), MAX_FPS);
    }

    #[test]
    fn set_config_normalizes_and_resets_the_attachment() {
        let mut out = StageOut::new(false, "  ");
        assert_eq!(out.name(), DEFAULT_NAME);
        out.set_config(true, "My Stage\n");
        assert!(out.is_enabled());
        assert_eq!(out.name(), "My Stage");
        out.set_config(true, "  My Stage ");
        assert_eq!(out.status().error, None);
        // An unchanged configuration keeps the counter; a real change drops the
        // attachment and starts the count again.
        out.frames_sent = 3;
        out.set_config(true, "My Stage");
        assert_eq!(out.frames_sent(), 3);
        out.set_config(false, "My Stage");
        assert!(!out.is_enabled());
        assert!(!out.is_active());
        assert_eq!(out.frames_sent(), 0);
    }

    #[test]
    fn disabled_output_drops_frames_even_when_compiled() {
        let mut out = StageOut::new(false, DEFAULT_NAME);
        out.send_rgba(4, 4, &FRAME, 60.0);
        assert_eq!(out.frames_sent(), 0);
        assert_eq!(out.status().error, None);
    }

    #[cfg(not(feature = "ndi"))]
    #[test]
    fn without_the_feature_an_enabled_output_stays_inert() {
        let mut out = StageOut::new(true, "OWB Stage");
        for _ in 0..5 {
            out.send_rgba(4, 4, &FRAME, 60.0);
        }
        let st = out.status();
        assert!(!st.compiled);
        assert!(st.enabled);
        assert!(!st.active);
        assert_eq!(st.frames_sent, 0);
        assert_eq!(st.error, None);
    }

    #[cfg(feature = "ndi")]
    #[test]
    fn feature_build_rejects_a_short_buffer_before_touching_the_runtime() {
        let mut out = StageOut::new(true, "OWB Stage");
        out.send_rgba(4, 4, &[0u8; 8], 60.0);
        let st = out.status();
        assert!(st.compiled);
        assert!(!st.active);
        assert_eq!(st.frames_sent, 0);
        let err = st.error.expect("short buffer reports an error");
        assert!(err.contains("needs 64"), "unexpected error: {err}");
    }

    #[cfg(feature = "ndi")]
    #[test]
    fn feature_build_reports_a_missing_or_working_runtime_without_panicking() {
        // On a host without the NDI runtime `send_rgba` latches the runtime error and
        // drops further frames; on a host with the runtime it attaches a sender and
        // counts the frame. Either outcome is a valid run — never a panic, and never a
        // frame counted while an error is recorded.
        let mut out = StageOut::new(true, "OWB Stage Test");
        out.send_rgba(4, 4, &FRAME, 60.0);
        let first = out.status();
        if first.error.is_some() {
            out.send_rgba(4, 4, &FRAME, 60.0);
            let second = out.status();
            assert_eq!(second.frames_sent, 0);
            assert_eq!(second.error, first.error, "a failed attach is latched");
        } else {
            assert_eq!(first.frames_sent, 1);
            assert!(first.active);
        }
    }
}
