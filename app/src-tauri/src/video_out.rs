//! Stage video output (issue #28): NDI behind the optional `ndi` Cargo feature.
//!
//! The preview thread hands every rendered Stage frame to [`VideoOutHandle::send_rgba`]
//! while the Stage view is up (`PreviewRequest::stage`). The Settings **OUTPUT**
//! section toggles the output (`videoOut` / `videoOutName` in `settings.json`), and
//! `video_out_status` reports what the sink is doing. With the feature off — the
//! default build — `owb-video-out` compiles the sink to a no-op, so the preview
//! transport and the Stage view behave exactly as before.

use std::sync::{Arc, Mutex, MutexGuard};

use owb_video_out::{StageOut, StageOutStatus};

/// Shared Stage output state: the preview thread sends frames, the settings commands
/// reconfigure it and `video_out_status` reports it.
#[derive(Clone)]
pub struct VideoOutHandle {
    inner: Arc<Mutex<StageOut>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl VideoOutHandle {
    /// Build the handle from the saved settings (closed by default).
    pub fn new(enabled: bool, name: &str) -> Self {
        Self {
            inner: Arc::new(Mutex::new(StageOut::new(enabled, name))),
        }
    }

    /// Apply the saved settings after a `save_settings` (or at boot).
    pub fn configure(&self, enabled: bool, name: &str) {
        lock(&self.inner).set_config(enabled, name);
    }

    /// Hand one Stage frame (RGBA8) to the output; a disabled or feature-less build
    /// returns immediately.
    pub fn send_rgba(&self, width: u32, height: u32, pixels: &[u8], fps: f64) {
        lock(&self.inner).send_rgba(width, height, pixels, fps);
    }

    pub fn status(&self) -> StageOutStatus {
        lock(&self.inner).status()
    }
}

/// The Settings sheet's OUTPUT status note: whether this build can send NDI, whether
/// the output is open, the frames sent and the last runtime error.
#[tauri::command]
pub fn video_out_status(handle: tauri::State<'_, VideoOutHandle>) -> serde_json::Value {
    let status = handle.status();
    serde_json::json!({
        "compiled": status.compiled,
        "enabled": status.enabled,
        "active": status.active,
        "name": status.name,
        "framesSent": status.frames_sent,
        "error": status.error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_handle_ignores_frames_and_reports_the_feature_flag() {
        let handle = VideoOutHandle::new(false, "OWB Stage");
        handle.send_rgba(2, 2, &[0u8; 16], 60.0);
        let status = handle.status();
        assert!(!status.enabled);
        assert!(!status.active);
        assert_eq!(status.frames_sent, 0);
        assert_eq!(status.compiled, cfg!(feature = "ndi"));
    }

    #[test]
    fn configure_toggles_the_handle() {
        let handle = VideoOutHandle::new(false, "");
        assert_eq!(handle.status().name, owb_video_out::DEFAULT_NAME);
        handle.configure(true, "  Desk Stage ");
        let status = handle.status();
        assert!(status.enabled);
        assert_eq!(status.name, "Desk Stage");
        if !status.compiled {
            // The default test build has the feature off: enabled but never active.
            assert!(!status.active);
            assert_eq!(status.frames_sent, 0);
            assert_eq!(status.error, None);
        }
        handle.configure(false, "Desk Stage");
        assert!(!handle.status().enabled);
    }
}
