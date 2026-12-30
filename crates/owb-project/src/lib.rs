//! owb-project — the timeline layer: `.osc` (one oscillation), `.owb` (one project)
//! and [`ProjectEngine`], a pure function of the beat.
//!
//! Vocabulary (docs/project.md):
//!
//! | word | file | what it is |
//! |---|---|---|
//! | **oscillation** | `.osc` | one animation: graph + tube look + motion + scanner |
//! | **project** | `.owb` | a setlist: embedded oscillations, cue order/lengths/transitions, MIDI triggers |
//!
//! The crate has no clock and no RNG: loading parses JSON strings, validation
//! returns `Err(String)` naming the offending cue / oscillation / trigger, and the
//! engine renders any beat deterministically. Its only filesystem access is an import
//! node's file, read once when a graph compiles (`ProjectEngine::new`) and once more by
//! [`check_imports`] on open, so a missing asset is an error rather than a blank beat
//! (issue #90).

pub mod cc;
pub mod cue_edit;
pub mod engine;
pub mod frame_bus;
pub mod motion;
pub mod osc;
pub mod project;
pub mod rack;
pub mod scene;
pub mod session;
pub mod show;
pub mod tap_mod;
pub mod targets;
pub mod trigger;

use std::path::Path;

pub use cc::{
    apply_cc_overrides, is_reserved_cc, validate_cc_bindings, CcBinding, RESERVED_MIXER_CCS,
};
pub use engine::{blend_frames, ProjectEngine};
pub use frame_bus::{FrameBlock, FrameBus, BUS_HISTORY};
pub use motion::{MotionPreset, MotionSpec, MotionTrack, TrackMode, TrackSource};
pub use osc::{
    parse_osc, to_osc_json, MixLaw, MixSource, MotionMode, OscCamera, OscCameraMode, OscFile,
    OscLook, OscMix, OscMotion, Oscillation, OSC_FORMAT,
};
pub use project::{
    automation_sample, oscillation_samples_per_frame, parse_project, to_project_json, AudioBand,
    AudioKind, AudioTrigger, AutoMove, Cue, CuePos, CueRef, Ease, ParamAction, ParamCurve, Project,
    ProjectFile, ProjectSettings, Scene, Transition, TransitionKind, Trigger, TriggerAction,
    TriggerOn, AUTOMATION_FS, PROJECT_FORMAT,
};
pub use scene::{SceneRuntime, SceneState, SceneSwitch};
pub use session::{ClockSource, PositionInfo, Quantise, Session};
pub use show::{ShowClock, ShowRuntime};
pub use tap_mod::{modulated_value, validate_tap_modulators, TapFeature, TapModulator};
pub use targets::{MotionField, ParamTarget, TargetError};
pub use trigger::{AudioEvent, ControlEvent, Fire, ParamMode, SceneHook, TriggerEngine};

use owb_graph::modules::{check_import, find_import_path, is_file_import_kind};

// --------------------------------------------------------------------- imports (#90)
//
// A `.owb`/`.osc` names its assets the way its author did — `assets/logo.svg`, relative to
// the document — but `owb-graph`'s importers open a node's text relative to the *process
// CWD*. Opened from a launcher (or any other directory) the relative copy therefore
// compiled with empty geometry and rendered a blank beat, silently (issue #90). Resolving
// the node text against the document's own directory before `ProjectEngine::new` makes a
// project portable, and checking the imports turns a missing asset into an error naming
// the node and the path instead of the blank frame.

/// Resolve every file-backed `import-*` node of `project` against `base_dir`.
///
/// `base_dir` is the directory of the `.owb`/`.osc` the project was read from
/// (`path.parent()`; `""` for a document named in the current directory, which leaves the
/// paths as written). Absolute paths, and `import-parametric`'s spec, are untouched — so
/// calling this twice is the same as calling it once, and a document that already stores
/// absolute paths still renders exactly as before.
///
/// The path stored is the file the node *means*: the document-relative one when it exists,
/// otherwise the longest trailing sub-path that does (`owb_graph::modules::find_import_path`)
/// — so a project copied out of its tree next to its `assets/` folder, or one authored
/// against a project root, finds the same files. A path that resolves to nothing stays the
/// document-relative spelling, which is what [`check_imports`] then reports.
///
/// Only the copy the engine compiles should be resolved: a loader that also saves the
/// document must keep its own `Project` as parsed, or the save would make the relative
/// paths absolute and pin the file to one machine.
pub fn resolve_import_paths(project: &mut Project, base_dir: &Path) {
    for osc in &mut project.oscillations {
        for node in &mut osc.graph.nodes {
            if is_file_import_kind(&node.kind) {
                node.text = find_import_path(&node.text, base_dir);
            }
        }
    }
}

/// Read every file-backed `import-*` node of `project` once, and report the first failure.
///
/// `Err` names the oscillation, the node and the path, e.g.
/// `oscillation "badge": import node "logo" failed: import-svg: cannot read
/// "/tmp/show/assets/logo.svg": No such file or directory` — the same string the editor's
/// import node carries in `ImportModule::last_error` (issue #90). An import node that is
/// not drawn by any cue is still checked: a broken asset is a property of the document,
/// not of the beat being rendered.
pub fn check_imports(project: &Project) -> Result<(), String> {
    for osc in &project.oscillations {
        for node in &osc.graph.nodes {
            if !is_file_import_kind(&node.kind) {
                continue;
            }
            check_import(&node.kind, &node.text).map_err(|err| {
                format!(
                    "oscillation {:?}: import node {:?} failed: {err}",
                    osc.name, node.id
                )
            })?;
        }
    }
    Ok(())
}

/// Resolve every file-backed mixer bed path (`OscMix.path`) of `project` against `base_dir`.
///
/// The mixer bed follows the import asset rule ([`resolve_import_paths`]): a relative path
/// resolves against the document's directory (with the trailing sub-path fallback of
/// `owb_graph::modules::find_import_path`), an absolute path is left alone, and a non-`file`
/// source has no path to resolve. Calling it twice is the same as calling it once.
pub fn resolve_mix_paths(project: &mut Project, base_dir: &Path) {
    for osc in &mut project.oscillations {
        let Some(mix) = osc.mix.as_mut() else {
            continue;
        };
        if mix.source != MixSource::File {
            continue;
        }
        let Some(path) = mix.path.as_deref() else {
            continue;
        };
        if path.trim().is_empty() {
            continue;
        }
        mix.path = Some(find_import_path(path, base_dir));
    }
}

/// Check that every file-backed mixer bed (`OscMix.source = file`) of `project` reads as a
/// stereo WAV, and report the first failure naming the oscillation.
///
/// The bed is checked when the document is prepared — the same open-time rule imports
/// follow — so a missing, unreadable or non-stereo bed is a load error instead of a silent
/// channel B. The probe reads the WAV header only ([`owb_audio::music::check_stereo`]): a
/// long bed is decoded once, when a frame actually mixes it, not on every open/save.
pub fn check_mix_beds(project: &Project) -> Result<(), String> {
    for osc in &project.oscillations {
        let Some(mix) = &osc.mix else {
            continue;
        };
        if mix.source != MixSource::File {
            continue;
        }
        let Some(path) = mix.path.as_deref().filter(|path| !path.trim().is_empty()) else {
            return Err(format!(
                "oscillation {:?}: mix.source is \"file\" but mix.path is empty",
                osc.name
            ));
        };
        owb_audio::music::check_stereo(Path::new(path)).map_err(|err| {
            format!(
                "oscillation {:?}: mix file {path:?}: cannot read: {err}",
                osc.name
            )
        })?;
    }
    Ok(())
}

/// [`resolve_import_paths`] then [`check_imports`]: the one call a loader makes on an
/// opened document, so its asset paths resolve against the file and a bad one is an error
/// rather than a blank beat (issue #90).
///
/// The oscillation mixer's file bed follows the same rule ([`resolve_mix_paths`] then
/// [`check_mix_beds`]): a missing or non-stereo bed fails the load naming the oscillation.
///
/// `base_dir` is the document's directory; see [`resolve_import_paths`].
pub fn prepare_project(project: &mut Project, base_dir: &Path) -> Result<(), String> {
    resolve_import_paths(project, base_dir);
    resolve_mix_paths(project, base_dir);
    check_imports(project)?;
    check_mix_beds(project)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A one-oscillation, one-cue project whose only source is `import-svg` on `path`:
    /// `import-svg -> fit -> scan`, 4 beats at 120 bpm.
    fn import_project(name: &str, path: &str) -> String {
        format!(
            r#"{{
            "format": "owb.project/1",
            "name": "{name}",
            "oscillations": [
                {{ "name": "badge", "graph": {{
                    "nodes": [
                        {{"id": "logo", "kind": "import-svg", "params": [], "text": "{path}"}},
                        {{"id": "fit", "kind": "fit", "params": [0.08]}},
                        {{"id": "scan", "kind": "scan", "params": [800]}}
                    ],
                    "edges": [{{"from": [0, 0], "to": [1, 0]}}, {{"from": [1, 0], "to": [2, 0]}}] }} }}
            ],
            "cues": [ {{ "oscillation": "badge", "length_beats": 4.0,
                         "transition": {{ "kind": "cut" }} }} ]
        }}"#
        )
    }

    /// A real (if tiny) SVG: one stroked rect and one path, so the import has geometry.
    const LOGO: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
  <rect x="10" y="10" width="80" height="80" fill="none" stroke="black" stroke-width="2"/>
  <path d="M10 90 L90 10" fill="none" stroke="black"/>
</svg>
"#;

    /// A directory of its own under the system temp dir, removed when the guard drops —
    /// the "project opened from somewhere else" fixture of issue #90.
    struct Dir {
        path: std::path::PathBuf,
    }

    impl Dir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "owb-project-issue90-{}-{seq}-{tag}",
                std::process::id()
            ));
            std::fs::create_dir_all(path.join("assets")).expect("create the scratch directory");
            Self { path }
        }

        /// Write `body` to `rel` inside the directory, creating the parent.
        fn write(&self, rel: &str, body: &str) -> std::path::PathBuf {
            let file = self.path.join(rel);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent).expect("create the asset directory");
            }
            std::fs::write(&file, body).expect("write the scratch file");
            file
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn issue_90_relative_import_paths_resolve_against_the_project_file() {
        // The documented `.owb` style: `assets/logo.svg`, relative to the document. The
        // importers read `Node::text` verbatim, i.e. against the process CWD, so before
        // the fix this compiled with empty geometry whenever the CWD was not the project's
        // directory — the blank badge of issue #90.
        let dir = Dir::new("relative");
        dir.write("assets/logo.svg", LOGO);
        let doc = dir.write(
            "showcase.owb",
            &import_project("relative", "assets/logo.svg"),
        );
        let text = std::fs::read_to_string(&doc).expect("read the project back");

        let mut project = parse_project(&text).expect("the fixture parses");
        assert_eq!(
            project.oscillations[0].graph.nodes[0].text, "assets/logo.svg",
            "the document stores the path relative to itself"
        );

        // Resolved against the document's own directory, not the CWD (which is the crate
        // root here and has no `assets/logo.svg`).
        let base = doc.parent().expect("the document has a directory");
        prepare_project(&mut project, base).expect("the asset resolves and reads");
        let resolved = project.oscillations[0].graph.nodes[0].text.clone();
        assert_eq!(
            resolved,
            base.join("assets/logo.svg").to_string_lossy(),
            "the import path is absolute now"
        );
        assert!(
            prepare_project(&mut project.clone(), base).is_ok(),
            "resolving twice is the same as resolving once"
        );

        // And the engine draws it: the imported rectangle and diagonal leave ink on the
        // frame, which is exactly what the relative copy could not do from another CWD.
        let mut engine = ProjectEngine::new(&project).expect("the project compiles");
        let frame = engine.frame_at(1.0).expect("the engine answers any beat");
        assert!(
            frame.xy.iter().any(|&v| v != 0.0),
            "the badge geometry must reach the frame"
        );
    }

    #[test]
    fn issue_90_missing_asset_is_an_error_naming_node_and_path() {
        // No `assets/logo.svg` beside the document: the project must fail to open, naming
        // the node and the path, instead of compiling to an empty `Geo` and rendering a
        // blank beat with exit 0 (issue #90).
        let dir = Dir::new("missing");
        let doc = dir.write(
            "showcase.owb",
            &import_project("missing", "assets/logo.svg"),
        );
        let text = std::fs::read_to_string(&doc).expect("read the project back");
        let mut project = parse_project(&text).expect("the fixture parses");

        let err = prepare_project(&mut project, doc.parent().unwrap())
            .expect_err("a missing asset must be an error, not a blank beat");
        assert!(err.contains("import node \"logo\""), "{err}");
        assert!(err.contains("oscillation \"badge\""), "{err}");
        assert!(
            err.contains(
                &dir.path
                    .join("assets/logo.svg")
                    .to_string_lossy()
                    .to_string()
            ),
            "the error names the resolved path: {err}"
        );
        assert!(err.contains("cannot read"), "{err}");

        // Absolute paths (a document written by `project_save` after a resolve) and the
        // path-free importer are left alone.
        let mut absolute = project.clone();
        let abs = dir
            .path
            .join("assets/logo.svg")
            .to_string_lossy()
            .to_string();
        absolute.oscillations[0].graph.nodes[0].text = abs.clone();
        resolve_import_paths(&mut absolute, doc.parent().unwrap());
        assert_eq!(absolute.oscillations[0].graph.nodes[0].text, abs);
    }

    #[test]
    fn issue_90_moved_project_finds_its_assets_folder() {
        // `tests/data/showcase/showcase.owb` names `tests/data/showcase/assets/logo.svg` —
        // repo-root-relative, the convention its README documents. Copied next to its own
        // `assets/` folder and opened from an unrelated directory, that path resolves to
        // nothing beside the document, so the trailing `assets/logo.svg` is what the node
        // means (issue #90: the copy in /tmp must render the same badge as the repo root).
        let dir = Dir::new("moved");
        dir.write("assets/logo.svg", LOGO);
        let doc = dir.write(
            "showcase.owb",
            &import_project("moved", "tests/data/showcase/assets/logo.svg"),
        );
        let text = std::fs::read_to_string(&doc).expect("read the project back");
        let mut project = parse_project(&text).expect("the fixture parses");
        let base = doc.parent().expect("the document has a directory");

        prepare_project(&mut project, base).expect("the moved document finds its assets");
        assert_eq!(
            project.oscillations[0].graph.nodes[0].text,
            base.join("assets/logo.svg").to_string_lossy(),
            "the trailing assets/logo.svg beside the document is the file named"
        );
        let mut engine = ProjectEngine::new(&project).expect("the project compiles");
        let frame = engine.frame_at(1.0).expect("the engine answers any beat");
        assert!(
            frame.xy.iter().any(|&v| v != 0.0),
            "the badge geometry must reach the frame"
        );

        // With no such tail beside the document the import stays the spelling the author
        // used, and the error names it rather than a guess.
        let empty = Dir::new("moved-empty");
        let doc = empty.write(
            "showcase.owb",
            &import_project("moved-empty", "tests/data/showcase/assets/logo.svg"),
        );
        let text = std::fs::read_to_string(&doc).expect("read the project back");
        let mut project = parse_project(&text).expect("the fixture parses");
        let err = prepare_project(&mut project, doc.parent().unwrap())
            .expect_err("nothing to find: the import must fail");
        assert!(
            err.contains(
                &empty
                    .path
                    .join("tests/data/showcase/assets/logo.svg")
                    .to_string_lossy()
                    .to_string()
            ),
            "the error names the path as written, under the document: {err}"
        );
    }

    /// Write a minimal 16-bit PCM WAV with `channels` channels and `pairs` sample frames.
    fn write_wav(path: &std::path::Path, channels: u16, rate: u32, pairs: usize) {
        let data_len = pairs * usize::from(channels) * 2;
        let mut out = Vec::with_capacity(44 + data_len);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
        out.extend_from_slice(&(channels * 2).to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data_len as u32).to_le_bytes());
        for i in 0..pairs {
            let v = (((i % 97) as i32) - 48) * 64;
            for channel in 0..usize::from(channels) {
                let sample = if channel == 0 { v } else { -v };
                out.extend_from_slice(&(sample as i16).to_le_bytes());
            }
        }
        std::fs::write(path, out).expect("write the wav");
    }

    /// A one-oscillation project whose oscillation carries `mix`; one cue, 4 beats.
    fn mix_project(mix: Option<OscMix>) -> crate::Project {
        // A minimal text → fit → scan graph, the same shape the import fixtures use.
        let mut graph = owb_graph::Graph::new();
        let t = graph.add_node(owb_graph::Node::new("t", "text").with_text("A"));
        let fit = graph.add_node(owb_graph::Node::new("fit", "fit"));
        let scan = graph.add_node(owb_graph::Node::new("scan", "scan").with_params(vec![128.0]));
        graph.connect((t, 0), (fit, 0));
        graph.connect((fit, 0), (scan, 0));
        let mut osc = crate::Oscillation::new("intro", graph);
        osc.mix = mix;
        let mut project = crate::Project::new("mix");
        project.oscillations = vec![osc];
        project.cues = vec![crate::Cue::new("intro", 4.0, crate::Transition::cut())];
        project
    }

    #[test]
    fn prepare_project_resolves_the_mix_bed_and_checks_it_reads() {
        let dir = Dir::new("mix-bed");
        write_wav(&dir.path.join("bed.wav"), 2, 96_000, 512);
        let mut project = mix_project(Some(OscMix {
            source: MixSource::File,
            path: Some("bed.wav".into()),
            law: crate::MixLaw::Smooth,
            gain_b: -1.9,
            xfade: 0.25,
            ..OscMix::default()
        }));
        prepare_project(&mut project, &dir.path)
            .expect("a stereo bed beside the document resolves and reads");
        let resolved = project.oscillations[0]
            .mix
            .as_ref()
            .and_then(|mix| mix.path.clone())
            .expect("the mix keeps its path");
        assert_eq!(
            resolved,
            dir.path.join("bed.wav").to_string_lossy().to_string(),
            "the relative path resolves against the document directory"
        );
        // Resolving twice is the same as resolving once.
        let mut again = project.clone();
        prepare_project(&mut again, &dir.path).expect("resolve twice");
        assert_eq!(
            again.oscillations[0].mix.as_ref().unwrap().path,
            Some(resolved)
        );

        // A non-file source has no bed to check.
        let mut stream = mix_project(Some(OscMix {
            source: MixSource::Stream,
            device: Some("alsa:hw:1,0".into()),
            ..OscMix::default()
        }));
        prepare_project(&mut stream, &dir.path).expect("a stream mix needs no bed");
        let mut none = mix_project(Some(OscMix::default()));
        prepare_project(&mut none, &dir.path).expect("a default mix needs no bed");
    }

    #[test]
    fn prepare_project_rejects_a_missing_or_non_stereo_mix_bed_naming_the_oscillation() {
        let dir = Dir::new("mix-missing");
        let mut project = mix_project(Some(OscMix {
            source: MixSource::File,
            path: Some("missing.wav".into()),
            ..OscMix::default()
        }));
        let err =
            prepare_project(&mut project, &dir.path).expect_err("a missing bed must fail the load");
        assert!(err.contains("oscillation \"intro\""), "{err}");
        assert!(err.contains("mix file"), "{err}");
        assert!(err.contains("missing.wav"), "{err}");
        assert!(err.contains("cannot read"), "{err}");

        // A mono WAV is not a stereo bed: the load fails naming the oscillation.
        write_wav(&dir.path.join("mono.wav"), 1, 96_000, 128);
        let mut project = mix_project(Some(OscMix {
            source: MixSource::File,
            path: Some("mono.wav".into()),
            ..OscMix::default()
        }));
        let err =
            prepare_project(&mut project, &dir.path).expect_err("a mono bed must fail the load");
        assert!(err.contains("oscillation \"intro\""), "{err}");
        assert!(err.contains("mono.wav"), "{err}");
        assert!(err.contains("2-channel"), "{err}");

        // An empty path is refused rather than reported as an unreadable file.
        let mut project = mix_project(Some(OscMix {
            source: MixSource::File,
            path: Some("   ".into()),
            ..OscMix::default()
        }));
        let err = prepare_project(&mut project, &dir.path).expect_err("an empty path must fail");
        assert!(err.contains("oscillation \"intro\""), "{err}");
        assert!(err.contains("mix.path"), "{err}");
    }
}
