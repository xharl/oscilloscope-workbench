//! App-wide settings persisted as `<app config dir>/settings.json`.
//!
//! The UI's Settings menu edits the audio output device, the MIDI input for CC
//! control and the Rack/preview raster preferences through `get_settings` /
//! `save_settings`; this module is the pure, testable half (defaults, normalisation,
//! atomic load/save). The Tauri commands in `lib.rs` only resolve the config directory
//! (`app.path().app_config_dir()`).

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Rack / preview raster edge in pixels: lower / upper bound (`preview_res`).
const MIN_PREVIEW_RES: u32 = 128;
const MAX_PREVIEW_RES: u32 = 1024;
/// Default raster edge in pixels.
const DEFAULT_PREVIEW_RES: u32 = 512;
/// Fast-seek replay window cap in frames (issue #22): `0` disables the fast-seek path
/// entirely (every edit replays exactly from frame 0); `N` caps the tail window the
/// look's time constants ask for at `N` frames. Upper bound = 10 s at 60 fps.
const MAX_REPLAY_TAIL_FRAMES: u32 = 600;
/// Default fast-seek replay window: the engine's own `DEFAULT_SEEK_TAIL` (96 frames).
const DEFAULT_REPLAY_TAIL_FRAMES: u32 = 96;
/// Idle delay before a moving signal edit settles on the exact replay, milliseconds.
const MAX_REPLAY_SETTLE_MS: u32 = 5000;
/// Default settle delay: the 300 ms the Rack has always used.
const DEFAULT_REPLAY_SETTLE_MS: u32 = 300;
/// Rack playback frames per second: lower / upper bound (`preview_fps`).
const MIN_PREVIEW_FPS: f64 = 1.0;
const MAX_PREVIEW_FPS: f64 = 60.0;
/// Default Rack playback rate, frames per second.
const DEFAULT_PREVIEW_FPS: f64 = 10.0;
/// File name inside the app config directory.
const SETTINGS_FILE: &str = "settings.json";
/// Where an unreadable/malformed `settings.json` is kept before the defaults take over:
/// the file is renamed here instead of being silently overwritten by the next save.
const SETTINGS_BACKUP_FILE: &str = "settings.json.bak";
/// Default NDI source name for the Stage video output (issue #28).
const DEFAULT_VIDEO_OUT_NAME: &str = owb_video_out::DEFAULT_NAME;

/// App-wide settings persisted as `<app config dir>/settings.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct AppSettings {
    /// `live_devices()` id; `None` = the host default output device.
    pub audio_output_device: Option<String>,
    /// Open a MIDI input for CC control (`midi_ports()` names the ports).
    pub midi_in_enabled: bool,
    /// `midi_ports()` port name to open; `None` = the first available input port.
    pub midi_in_port: Option<String>,
    /// Rack / preview raster edge in pixels (128..=1024).
    pub preview_res: u32,
    /// Rack playback frames per second, 1..=60.
    pub preview_fps: f64,
    /// Fast-seek replay window cap in frames (0..=600, issue #22): `0` = exact replay
    /// only (the fast-seek path is never sent); `N` = cap the tail window, computed from
    /// the tube's time constants, at `N` frames. Default 96.
    pub replay_tail_frames: u32,
    /// Idle delay in milliseconds before a moving signal edit settles on the exact
    /// replay (0..=5000). Default 300.
    pub replay_settle_ms: u32,
    /// Stage video output (issue #28): send the Stage frame to NDI while the Stage
    /// view is up. Only a build with the `ndi` feature can open a sender; the toggle
    /// persists either way.
    pub video_out: bool,
    /// NDI source name advertised by the Stage output (normalized: control characters
    /// dropped, trimmed, empty → `OWB Stage`, at most 64 characters).
    pub video_out_name: String,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            audio_output_device: None,
            midi_in_enabled: false,
            midi_in_port: None,
            preview_res: DEFAULT_PREVIEW_RES,
            preview_fps: DEFAULT_PREVIEW_FPS,
            replay_tail_frames: DEFAULT_REPLAY_TAIL_FRAMES,
            replay_settle_ms: DEFAULT_REPLAY_SETTLE_MS,
            video_out: false,
            video_out_name: DEFAULT_VIDEO_OUT_NAME.to_string(),
        }
    }
}

/// Clamp the raster edge and playback rate into their valid ranges; a non-finite fps
/// resolves to the default (10.0) instead of poisoning the playback loop.
pub fn normalize(settings: &mut AppSettings) {
    settings.preview_res = settings.preview_res.clamp(MIN_PREVIEW_RES, MAX_PREVIEW_RES);
    settings.preview_fps = if settings.preview_fps.is_finite() {
        settings.preview_fps.clamp(MIN_PREVIEW_FPS, MAX_PREVIEW_FPS)
    } else {
        DEFAULT_PREVIEW_FPS
    };
    settings.replay_tail_frames = settings.replay_tail_frames.min(MAX_REPLAY_TAIL_FRAMES);
    settings.replay_settle_ms = settings.replay_settle_ms.min(MAX_REPLAY_SETTLE_MS);
    settings.video_out_name = owb_video_out::normalize_name(&settings.video_out_name);
}

/// Load `settings.json` from `dir`; a missing, unreadable or malformed file (including an
/// unknown field, rejected by `deny_unknown_fields`) yields the normalized defaults. A
/// missing field takes its serde default.
///
/// A file that exists but does not parse is renamed to `settings.json.bak` before the
/// defaults are returned: the next `save` then writes a fresh file instead of destroying
/// the user's settings (their chosen audio device, a newer build's field) with nothing
/// left to recover from.
pub fn load(dir: &Path) -> AppSettings {
    let path = dir.join(SETTINGS_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<AppSettings>(&text) {
            Ok(mut settings) => {
                normalize(&mut settings);
                settings
            }
            Err(_) => {
                let _ = fs::rename(&path, dir.join(SETTINGS_BACKUP_FILE));
                AppSettings::default()
            }
        },
        Err(_) => AppSettings::default(),
    }
}

/// Normalize `settings`, create `dir` if needed and write `settings.json` atomically
/// (pretty JSON to a temporary sibling, then rename over the target).
pub fn save(dir: &Path, settings: &AppSettings) -> Result<(), String> {
    let mut normalized = settings.clone();
    normalize(&mut normalized);
    let json = serde_json::to_string_pretty(&normalized)
        .map_err(|e| format!("serialize settings: {e}"))?;
    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let path = dir.join(SETTINGS_FILE);
    let tmp = dir.join(format!("{SETTINGS_FILE}.tmp"));
    fs::write(&tmp, json + "\n").map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("replace {}: {e}", path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// `name` under the system temp dir, cleaned and created; the caller removes it.
    fn scratch_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("owb-gui-settings-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create the scratch directory");
        dir
    }

    #[test]
    fn missing_file_loads_defaults() {
        let dir = scratch_dir("missing");
        let settings = load(&dir);
        assert_eq!(settings, AppSettings::default());
        assert_eq!(settings.audio_output_device, None);
        assert!(!settings.midi_in_enabled);
        assert_eq!(settings.midi_in_port, None);
        assert_eq!(settings.preview_res, 512);
        assert_eq!(settings.preview_fps, 10.0);
        assert_eq!(settings.replay_tail_frames, 96);
        assert_eq!(settings.replay_settle_ms, 300);
        assert!(!settings.video_out);
        assert_eq!(settings.video_out_name, "OWB Stage");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn video_out_settings_round_trip_and_default_off() {
        let dir = scratch_dir("video-out");
        let settings = AppSettings {
            video_out: true,
            video_out_name: "Desk Stage".into(),
            ..AppSettings::default()
        };
        save(&dir, &settings).expect("save settings with video out");
        let text = fs::read_to_string(dir.join("settings.json")).expect("read settings.json");
        assert!(text.contains("\"videoOut\": true"), "{text}");
        assert!(text.contains("\"videoOutName\": \"Desk Stage\""), "{text}");
        let loaded = load(&dir);
        assert!(loaded.video_out);
        assert_eq!(loaded.video_out_name, "Desk Stage");

        // An older settings file without the output keys keeps NDI off.
        fs::write(dir.join("settings.json"), r#"{"previewRes": 256}"#).expect("write old settings");
        let old = load(&dir);
        assert!(!old.video_out);
        assert_eq!(old.video_out_name, "OWB Stage");
        assert_eq!(old.preview_res, 256);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = scratch_dir("roundtrip");
        let settings = AppSettings {
            audio_output_device: Some("hw:1".into()),
            midi_in_enabled: true,
            midi_in_port: Some("Launchpad MIDI 1".into()),
            preview_res: 256,
            preview_fps: 24.0,
            replay_tail_frames: 48,
            replay_settle_ms: 0,
            video_out: true,
            video_out_name: "Desk Stage".into(),
        };
        save(&dir, &settings).expect("save settings");
        assert_eq!(load(&dir), settings);
        assert!(!dir.join("settings.json.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_creates_the_directory() {
        let dir = scratch_dir("nested").join("a/b");
        let settings = AppSettings::default();
        save(&dir, &settings).expect("save into a missing directory");
        assert!(dir.join("settings.json").exists());
        assert_eq!(load(&dir), settings);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_json_loads_defaults() {
        let dir = scratch_dir("malformed");
        fs::write(dir.join("settings.json"), "{ not json").expect("write malformed settings");
        assert_eq!(load(&dir), AppSettings::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_field_loads_defaults() {
        let dir = scratch_dir("unknown");
        fs::write(
            dir.join("settings.json"),
            r#"{"previewRes": 256, "unknownField": 1}"#,
        )
        .expect("write settings with unknown field");
        assert_eq!(load(&dir), AppSettings::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_field_takes_its_default() {
        let dir = scratch_dir("partial");
        fs::write(
            dir.join("settings.json"),
            r#"{"previewRes": 256, "audioOutputDevice": "hw:2"}"#,
        )
        .expect("write partial settings");
        let settings = load(&dir);
        assert_eq!(settings.audio_output_device.as_deref(), Some("hw:2"));
        assert!(!settings.midi_in_enabled);
        assert_eq!(settings.midi_in_port, None);
        assert_eq!(settings.preview_res, 256);
        assert_eq!(settings.preview_fps, 10.0);
        assert_eq!(settings.replay_tail_frames, 96);
        assert_eq!(settings.replay_settle_ms, 300);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn midi_input_settings_round_trip_and_default_off() {
        let dir = scratch_dir("midi");
        let settings = AppSettings {
            audio_output_device: None,
            midi_in_enabled: true,
            midi_in_port: Some("Arturia KeyStep".into()),
            preview_res: 512,
            preview_fps: 10.0,
            ..AppSettings::default()
        };
        save(&dir, &settings).expect("save settings with MIDI input");
        let text = fs::read_to_string(dir.join("settings.json")).expect("read settings.json");
        assert!(text.contains("\"midiInEnabled\": true"), "{text}");
        assert!(
            text.contains("\"midiInPort\": \"Arturia KeyStep\""),
            "{text}"
        );
        let loaded = load(&dir);
        assert!(loaded.midi_in_enabled);
        assert_eq!(loaded.midi_in_port.as_deref(), Some("Arturia KeyStep"));

        // An older settings file without the MIDI keys keeps the input off.
        fs::write(dir.join("settings.json"), r#"{"previewRes": 256}"#).expect("write old settings");
        let old = load(&dir);
        assert!(!old.midi_in_enabled);
        assert_eq!(old.midi_in_port, None);
        assert_eq!(old.preview_res, 256);
        let _ = fs::remove_dir_all(&dir);
    }

    /// R12: a settings file that fails to parse is kept as `settings.json.bak` before
    /// the defaults take over, so the next save cannot silently destroy the device choice
    /// (or a newer build's field) the user had written.
    #[test]
    fn unparsable_file_is_kept_as_a_backup() {
        let dir = scratch_dir("backup");
        let bad = r#"{"audioOutputDevice": "hw:2", "previewRes": 256, "unknownField": 1}"#;
        fs::write(dir.join("settings.json"), bad).expect("write settings with a bad field");
        assert_eq!(load(&dir), AppSettings::default());
        assert!(
            !dir.join("settings.json").exists(),
            "the unparsable file is moved aside, not left to be overwritten"
        );
        assert_eq!(
            fs::read_to_string(dir.join("settings.json.bak")).expect("the backup is readable"),
            bad,
            "the backup keeps the original bytes"
        );

        // The next save writes a fresh file and leaves the backup alone.
        save(&dir, &AppSettings::default()).expect("save defaults");
        assert!(dir.join("settings.json").exists());
        assert_eq!(
            fs::read_to_string(dir.join("settings.json.bak")).expect("the backup survives"),
            bad
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A valid file loads without a backup being created.
    #[test]
    fn valid_file_leaves_no_backup() {
        let dir = scratch_dir("no-backup");
        save(&dir, &AppSettings::default()).expect("save settings");
        assert_eq!(load(&dir), AppSettings::default());
        assert!(!dir.join(SETTINGS_BACKUP_FILE).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_clamps_raster_and_fps() {
        let mut low = AppSettings {
            audio_output_device: None,
            midi_in_enabled: false,
            midi_in_port: None,
            preview_res: 1,
            preview_fps: 0.0,
            replay_tail_frames: 0,
            replay_settle_ms: 0,
            video_out: false,
            video_out_name: "  ".into(),
        };
        normalize(&mut low);
        assert_eq!(low.preview_res, 128);
        assert_eq!(low.preview_fps, 1.0);
        assert_eq!(low.replay_tail_frames, 0, "0 is the exact-replay setting");
        assert_eq!(low.replay_settle_ms, 0);
        assert_eq!(
            low.video_out_name, "OWB Stage",
            "a blank name takes the default"
        );

        let mut high = AppSettings {
            audio_output_device: None,
            midi_in_enabled: false,
            midi_in_port: None,
            preview_res: 5000,
            preview_fps: 999.0,
            replay_tail_frames: 99_999,
            replay_settle_ms: 99_999,
            video_out: true,
            video_out_name: "x".repeat(200),
        };
        normalize(&mut high);
        assert_eq!(high.preview_res, 1024);
        assert_eq!(high.preview_fps, 60.0);
        assert_eq!(high.replay_tail_frames, 600);
        assert_eq!(high.replay_settle_ms, 5000);
        assert_eq!(
            high.video_out_name.chars().count(),
            64,
            "the NDI source name is capped at 64 characters"
        );

        let mut inside = AppSettings {
            audio_output_device: None,
            midi_in_enabled: false,
            midi_in_port: None,
            preview_res: 256,
            preview_fps: 24.0,
            replay_tail_frames: 48,
            replay_settle_ms: 0,
            video_out: false,
            video_out_name: "OWB Stage".into(),
        };
        normalize(&mut inside);
        assert_eq!(inside.preview_res, 256);
        assert_eq!(inside.preview_fps, 24.0);
    }

    #[test]
    fn normalize_maps_non_finite_fps_to_default() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut settings = AppSettings {
                audio_output_device: None,
                midi_in_enabled: false,
                midi_in_port: None,
                preview_res: 512,
                preview_fps: value,
                ..AppSettings::default()
            };
            normalize(&mut settings);
            assert_eq!(settings.preview_fps, 10.0, "fps {value} must map to 10.0");
        }
    }
}
