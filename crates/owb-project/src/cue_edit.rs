//! Validated cue and scene edits on a [`Project`].
//!
//! Every operation builds a candidate copy of the project, runs [`Project::validate`] on
//! it and only then replaces `self` — an invalid edit changes nothing and returns the
//! validation error, which names the offending cue, scene or id with the same wording a
//! `.owb` load reports. Cues are contiguous by construction: cue *i* starts at
//! [`Project::cue_start_beats`]`(i)` and the project ends at [`Project::total_beats`], both
//! derived from the cue vector, so inserting, moving, resizing or removing a cue keeps the
//! timeline consistent without stored start beats.
//!
//! The document model has no cue-name field: a [`Cue`] is labelled by its oscillation or
//! its scene. A [`Scene`] has a unique non-empty name; [`Project::ensure_scene`] is
//! idempotent and [`Project::unique_scene_name`] derives a free one, so the edit surface
//! cannot create duplicate scene names. A cue may show the same oscillation as another cue.

use std::collections::BTreeMap;

use crate::motion::MotionSpec;
use crate::osc::{OscLook, Oscillation};
use crate::project::{Cue, Ease, Project, Scene, Transition, TransitionKind, TriggerAction};

/// The index of the scene called `name`, or an error naming the scene.
fn scene_index(project: &Project, name: &str) -> Result<usize, String> {
    project
        .scenes
        .iter()
        .position(|scene| scene.name == name)
        .ok_or_else(|| format!("scene {name:?}: this project has no scene by that name"))
}

/// Refuse a cue index the project does not hold, naming the index.
fn check_cue_index(project: &Project, index: usize) -> Result<(), String> {
    if index < project.cues.len() {
        Ok(())
    } else {
        Err(format!(
            "cue {index}: no such cue (project has {} cues)",
            project.cues.len()
        ))
    }
}

/// Validate `candidate` through [`Project::validate`] and swap it in; an error leaves
/// `project` untouched.
///
/// A project with **no cue yet** is the workbench's untitled draft (`project_new`): the
/// steps that build its first cue — add the oscillation (`add_oscillation`), then the cue
/// that plays it (`add_cue(None, …)`) — validate under [`Project::validate_draft`], whose
/// only difference is that an empty cue list is not an error (every cue a candidate does
/// hold is still checked in full). Once a cue exists every edit is the strict document
/// rule again.
fn commit(project: &mut Project, candidate: Project) -> Result<(), String> {
    if project.cues.is_empty() {
        candidate.validate_draft()?;
    } else {
        candidate.validate()?;
    }
    *project = candidate;
    Ok(())
}

impl Project {
    // ------------------------------------------------------------------------ cues

    /// Insert `cue` after cue `after` (`None` appends at the end) and return its index.
    ///
    /// The inserted cue is validated with the rest of the project (its oscillation or
    /// scene must resolve, its `length_beats` and transition must satisfy the document
    /// rules and any trigger that names a cue must still resolve); a refused insert leaves
    /// the project untouched.
    pub fn add_cue(&mut self, after: Option<usize>, cue: Cue) -> Result<usize, String> {
        let position = match after {
            Some(index) => {
                check_cue_index(self, index)?;
                index + 1
            }
            None => self.cues.len(),
        };
        let mut next = self.clone();
        next.cues.insert(position, cue);
        commit(self, next)?;
        Ok(position)
    }

    /// Remove cue `index` and return it; the project must keep at least one cue.
    ///
    /// Removing the last cue is refused with an error naming it. A removal that would
    /// leave a trigger dangling (a `goto` index past the end, a `goto` name no cue carries
    /// any more) is refused by validation and nothing changes.
    pub fn remove_cue(&mut self, index: usize) -> Result<Cue, String> {
        check_cue_index(self, index)?;
        if self.cues.len() == 1 {
            let cue = &self.cues[index];
            return Err(format!(
                "cue {index} ({:?}): cannot remove the last cue; a project needs at least one cue",
                cue.label()
            ));
        }
        let mut next = self.clone();
        let removed = next.cues.remove(index);
        commit(self, next)?;
        Ok(removed)
    }

    /// Move the cue at `from` to position `to` (both are indices in the cue list).
    ///
    /// The cue at `to` and the ones between shift by one; `from == to` is a no-op. Start
    /// beats follow the new order because they are derived from the cue lengths. A
    /// `goto` trigger naming a cue by index refers to the index, not the cue, so
    /// reordering changes which cue such a trigger reaches — the document's existing rule.
    pub fn move_cue(&mut self, from: usize, to: usize) -> Result<(), String> {
        check_cue_index(self, from)?;
        check_cue_index(self, to)?;
        if from == to {
            return Ok(());
        }
        let mut next = self.clone();
        let cue = next.cues.remove(from);
        next.cues.insert(to, cue);
        commit(self, next)
    }

    /// Set cue `index`'s length in beats (finite and `> 0`; a transition longer than the
    /// new length is refused).
    pub fn set_cue_length(&mut self, index: usize, beats: f64) -> Result<(), String> {
        check_cue_index(self, index)?;
        let mut next = self.clone();
        next.cues[index].length_beats = beats;
        commit(self, next)
    }

    /// Set cue `index`'s transition to `kind` over `beats` with `ease`.
    ///
    /// The stored values are kept as given (a `cut` still stores its `beats` and must keep
    /// `beats <= length_beats`, the existing document rule); nothing is normalised.
    pub fn set_cue_transition(
        &mut self,
        index: usize,
        kind: TransitionKind,
        beats: f64,
        ease: Ease,
    ) -> Result<(), String> {
        check_cue_index(self, index)?;
        let mut next = self.clone();
        next.cues[index].transition = Transition { kind, beats, ease };
        commit(self, next)
    }

    /// Set cue `index`'s own oscillation (empty clears it; the cue's scene must then name
    /// one), validating that the named oscillation is embedded in the project.
    pub fn set_cue_oscillation(&mut self, index: usize, name: &str) -> Result<(), String> {
        check_cue_index(self, index)?;
        let mut next = self.clone();
        next.cues[index].oscillation = name.to_string();
        commit(self, next)
    }

    /// Set (or clear, with `None`) cue `index`'s scene reference.
    ///
    /// A scene name the project does not hold is refused naming the cue and the scene; a
    /// cue left with neither an oscillation nor a resolving scene is refused too.
    pub fn set_cue_scene(&mut self, index: usize, scene: Option<&str>) -> Result<(), String> {
        check_cue_index(self, index)?;
        let mut next = self.clone();
        next.cues[index].scene = scene.map(str::to_string);
        commit(self, next)
    }

    // ----------------------------------------------------------------- oscillations

    /// A name derived from `base` that the project does not use yet for an oscillation.
    ///
    /// Returns the trimmed `base` itself when it is free (`"osc"` when `base` is blank),
    /// otherwise `base-2`, `base-3`, … until a free name is found.
    pub fn unique_oscillation_name(&self, base: &str) -> String {
        let base = base.trim();
        let base = if base.is_empty() { "osc" } else { base };
        if self.oscillation(base).is_none() {
            return base.to_string();
        }
        let mut n = 2usize;
        loop {
            let candidate = format!("{base}-{n}");
            if self.oscillation(&candidate).is_none() {
                return candidate;
            }
            n += 1;
        }
    }

    /// Add `oscillation` to the project's table (the SEQ `+ OSC` / `IMPORT .osc`) and
    /// return its index.
    ///
    /// The whole document is re-validated: a name the project already uses, a blank
    /// name, an unknown profile, an invalid look/motion/mix or a morph target naming an
    /// oscillation the project does not hold is refused and nothing changes. A cue may
    /// name the new oscillation from the next edit on.
    pub fn add_oscillation(&mut self, oscillation: Oscillation) -> Result<usize, String> {
        if self.oscillation(&oscillation.name).is_some() {
            return Err(format!(
                "oscillation {:?}: this project already has an oscillation by that name",
                oscillation.name
            ));
        }
        let mut next = self.clone();
        next.oscillations.push(oscillation);
        commit(self, next)?;
        Ok(self.oscillations.len() - 1)
    }

    /// Replace the oscillation named `oscillation.name` in place (SEQ → Rack → SEQ: the
    /// Rack's edits written back into the cue's oscillation) and return its index.
    ///
    /// Same rules as [`Project::add_oscillation`] — the whole document is re-validated
    /// and nothing changes on error — except that the name must already exist: an
    /// unknown name is refused (use `add_oscillation` for a new one), and the slot,
    /// the cues pointing at it and any scene that names it keep pointing at it.
    pub fn set_oscillation(&mut self, oscillation: Oscillation) -> Result<usize, String> {
        let Some(index) = self
            .oscillations
            .iter()
            .position(|o| o.name == oscillation.name)
        else {
            return Err(format!(
                "oscillation {:?}: this project has no oscillation by that name",
                oscillation.name
            ));
        };
        let mut next = self.clone();
        next.oscillations[index] = oscillation;
        commit(self, next)?;
        Ok(index)
    }

    // ---------------------------------------------------------------------- scenes

    /// A scene name derived from `base` that the project does not use yet.
    ///
    /// Returns the trimmed `base` itself when it is free (`"scene"` when `base` is blank),
    /// otherwise `base-2`, `base-3`, … until a free name is found.
    pub fn unique_scene_name(&self, base: &str) -> String {
        let base = base.trim();
        let base = if base.is_empty() { "scene" } else { base };
        if self.scene(base).is_none() {
            return base.to_string();
        }
        let mut n = 2usize;
        loop {
            let candidate = format!("{base}-{n}");
            if self.scene(&candidate).is_none() {
                return candidate;
            }
            n += 1;
        }
    }

    /// Ensure a scene called `name` exists, creating it with `oscillation` when missing.
    ///
    /// An existing scene is left unchanged (idempotent; the call still validates the
    /// project). A new scene starts with no params, look or motion overrides. `oscillation`
    /// names the embedded oscillation the scene shows; `None` creates a bare scene that
    /// only a cue's own oscillation can complete. Errors name the scene: an empty/blank
    /// name or an oscillation the project does not embed is refused before the insert.
    pub fn ensure_scene(&mut self, name: &str, oscillation: Option<&str>) -> Result<(), String> {
        if name.trim().is_empty() {
            return Err(format!("scene {name:?}: name must not be empty"));
        }
        if self.scene(name).is_some() {
            return self.validate();
        }
        if let Some(osc) = oscillation {
            if self.oscillation(osc).is_none() {
                return Err(format!("scene {name:?}: unknown oscillation {osc:?}"));
            }
        }
        let mut scene = Scene::new(name);
        scene.oscillation = oscillation.map(str::to_string);
        let mut next = self.clone();
        next.scenes.push(scene);
        commit(self, next)
    }

    /// Replace the `params` map of the scene called `name`.
    ///
    /// Every id must be a registry value parameter (never a host verb), finite, and every
    /// value is kept as given (the document rule; consumers clamp through the registry
    /// when the scene is resolved). Errors name the scene and the offending id.
    pub fn set_scene_params(
        &mut self,
        name: &str,
        params: BTreeMap<String, f64>,
    ) -> Result<(), String> {
        let index = scene_index(self, name)?;
        let mut next = self.clone();
        next.scenes[index].params = params;
        commit(self, next)
    }

    /// Set one registry parameter of the scene called `name` (inserting or replacing the
    /// entry), validating the id and the finite value.
    pub fn set_scene_param(&mut self, name: &str, id: &str, value: f64) -> Result<(), String> {
        let index = scene_index(self, name)?;
        let mut next = self.clone();
        next.scenes[index].params.insert(id.to_string(), value);
        commit(self, next)
    }

    /// Set (or clear, with `None`) the scene called `name`'s motion override.
    pub fn set_scene_motion(
        &mut self,
        name: &str,
        motion: Option<MotionSpec>,
    ) -> Result<(), String> {
        let index = scene_index(self, name)?;
        let mut next = self.clone();
        next.scenes[index].motion = motion;
        commit(self, next)
    }

    /// Set (or clear, with `None`) the scene called `name`'s look override.
    pub fn set_scene_look(&mut self, name: &str, look: Option<OscLook>) -> Result<(), String> {
        let index = scene_index(self, name)?;
        let mut next = self.clone();
        next.scenes[index].look = look;
        commit(self, next)
    }

    /// Remove the scene called `name` and return it.
    ///
    /// Refused while a cue references it or a `scene` trigger switches to it (the error
    /// names the scene and the cue/trigger; clear the reference first). A missing scene is
    /// an error naming the scene.
    pub fn remove_scene(&mut self, name: &str) -> Result<Scene, String> {
        let index = scene_index(self, name)?;
        if let Some(cue_index) = self
            .cues
            .iter()
            .position(|cue| cue.scene.as_deref() == Some(name))
        {
            return Err(format!(
                "scene {name:?}: cue {cue_index} ({:?}) uses it; clear the cue's scene first",
                self.cues[cue_index].label()
            ));
        }
        if let Some(trigger_index) = self.triggers.iter().position(
            |trigger| matches!(&trigger.action, TriggerAction::Scene(scene) if scene == name),
        ) {
            return Err(format!(
                "scene {name:?}: trigger {trigger_index} switches to it; update the trigger first"
            ));
        }
        let mut next = self.clone();
        let removed = next.scenes.remove(index);
        commit(self, next)?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osc::OscMotion;
    use crate::osc::{MotionMode, OscMix, Oscillation};
    use crate::project::{
        parse_project, to_project_json, ParamAction, ProjectSettings, Trigger, TriggerOn,
        PROJECT_FORMAT,
    };
    use owb_graph::{Graph, Node};

    fn graph(text: &str) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![128.0]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));
        g
    }

    fn osc(name: &str, text: &str) -> Oscillation {
        Oscillation::new(name, graph(text))
    }

    fn cut() -> Transition {
        Transition::cut()
    }

    fn blend(beats: f64) -> Transition {
        Transition {
            kind: TransitionKind::Blend,
            beats,
            ease: Ease::Linear,
        }
    }

    /// Three embedded oscillations (`a`, `b`, `c`), two cues (4 and 8 beats), a scene and
    /// a couple of triggers — enough surface to check what an edit must leave alone.
    fn demo() -> Project {
        let mut p = Project::new("set-1");
        p.bpm = 128.0;
        p.looping = true;
        p.settings = ProjectSettings {
            resolution: 256,
            preview_resolution: 128,
        };
        p.oscillations = vec![osc("a", "A"), osc("b", "B"), osc("c", "C")];
        let mut intro = Scene::new("intro");
        intro.oscillation = Some("a".into());
        intro.params.insert("fit.margin".into(), 0.2);
        p.scenes = vec![intro];
        p.cues = vec![
            Cue::new("a", 4.0, cut()),
            Cue::new("b", 8.0, blend(2.0)).with_scene("intro"),
        ];
        p.triggers = vec![
            Trigger::new(TriggerOn::Note(60), TriggerAction::Next),
            Trigger::new(
                TriggerOn::Cc(21),
                TriggerAction::Goto(crate::project::CueRef::Index(0)),
            ),
            Trigger::new(
                TriggerOn::Note(61),
                TriggerAction::Param(ParamAction::new("warp.amount")),
            ),
        ];
        p
    }

    #[test]
    fn cue_edits_keep_order_starts_and_total_consistent() {
        let mut p = demo();
        let triggers = p.triggers.clone();
        let settings = p.settings;
        let oscillations = p.oscillations.clone();

        // Append at the end.
        let end = p.add_cue(None, Cue::new("c", 2.0, cut())).expect("append");
        assert_eq!(end, 2);
        assert_eq!(
            p.cues
                .iter()
                .map(|cue| cue.oscillation.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(p.cue_start_beats(0), 0.0);
        assert_eq!(p.cue_start_beats(1), 4.0);
        assert_eq!(p.cue_start_beats(2), 12.0);
        assert_eq!(p.cue_start_beats(3), 14.0);
        assert_eq!(p.total_beats(), 14.0);

        // Insert after index 0.
        let mid = p
            .add_cue(Some(0), Cue::new("c", 1.0, cut()))
            .expect("insert after 0");
        assert_eq!(mid, 1);
        assert_eq!(
            p.cues
                .iter()
                .map(|cue| cue.oscillation.as_str())
                .collect::<Vec<_>>(),
            ["a", "c", "b", "c"]
        );
        assert_eq!(p.cue_start_beats(1), 4.0);
        assert_eq!(p.cue_start_beats(2), 5.0);
        assert_eq!(p.cue_start_beats(3), 13.0);
        assert_eq!(p.total_beats(), 15.0);

        // Insert after the last cue is the same as an append.
        let last = p
            .add_cue(Some(3), Cue::new("c", 0.5, cut()))
            .expect("after last");
        assert_eq!(last, 4);
        assert_eq!(p.total_beats(), 15.5);

        // Reorder: move the appended `c` (index 4) to the front.
        p.move_cue(4, 0).expect("move to front");
        assert_eq!(
            p.cues
                .iter()
                .map(|cue| cue.oscillation.as_str())
                .collect::<Vec<_>>(),
            ["c", "a", "c", "b", "c"]
        );
        assert_eq!(p.cue_start_beats(0), 0.0);
        assert_eq!(p.cue_start_beats(1), 0.5);
        assert_eq!(p.cue_start_beats(2), 4.5);
        assert_eq!(p.cue_start_beats(3), 5.5);
        assert_eq!(p.cue_start_beats(4), 13.5);
        assert_eq!(p.total_beats(), 15.5);

        // Moving to the same index is a no-op.
        let before = p.clone();
        p.move_cue(2, 2).expect("identity move");
        assert_eq!(p, before);

        // Resize moves every following start beat and the total.
        p.set_cue_length(1, 6.0).expect("resize cue 1");
        assert_eq!(p.cue_start_beats(2), 6.5);
        assert_eq!(p.total_beats(), 17.5);

        // Remove returns the cue and closes the gap.
        let removed = p.remove_cue(0).expect("remove first");
        assert_eq!(removed.oscillation, "c");
        assert_eq!(
            p.cues
                .iter()
                .map(|cue| cue.oscillation.as_str())
                .collect::<Vec<_>>(),
            ["a", "c", "b", "c"]
        );
        assert_eq!(p.cue_start_beats(0), 0.0);
        assert_eq!(p.total_beats(), 17.0);

        // Untouched fields are exactly what they were.
        assert_eq!(p.triggers, triggers);
        assert_eq!(p.settings, settings);
        assert_eq!(p.oscillations, oscillations);
        assert_eq!(p.scenes.len(), 1);
        assert!(p.validate().is_ok());
    }

    #[test]
    fn cue_edits_refuse_bad_values_naming_the_cue_and_change_nothing() {
        let mut p = demo();
        let before = p.clone();

        // Out-of-range indices.
        let err = p.add_cue(Some(9), Cue::new("a", 1.0, cut())).unwrap_err();
        assert!(
            err.contains("cue 9") && err.contains("no such cue"),
            "{err}"
        );
        for op in [
            p.set_cue_length(2, 1.0),
            p.set_cue_transition(2, TransitionKind::Blend, 1.0, Ease::Linear),
            p.set_cue_oscillation(2, "a"),
            p.set_cue_scene(2, None),
        ] {
            let err = op.unwrap_err();
            assert!(
                err.contains("cue 2") && err.contains("no such cue"),
                "{err}"
            );
        }
        let err = p.remove_cue(2).unwrap_err();
        assert!(
            err.contains("cue 2") && err.contains("no such cue"),
            "{err}"
        );
        let err = p.move_cue(0, 2).unwrap_err();
        assert!(
            err.contains("cue 2") && err.contains("no such cue"),
            "{err}"
        );
        let err = p.move_cue(2, 0).unwrap_err();
        assert!(
            err.contains("cue 2") && err.contains("no such cue"),
            "{err}"
        );
        assert_eq!(p, before);

        // Length: zero, negative, non-finite are refused by validation, naming the cue.
        for bad in [0.0, -1.0, f64::NAN] {
            let err = p.set_cue_length(1, bad).unwrap_err();
            assert!(
                err.contains("cue 1") && err.contains("length_beats"),
                "{bad}: {err}"
            );
            assert_eq!(p, before);
        }
        // A length shorter than the 2-beat transition is refused.
        let err = p.set_cue_length(1, 1.0).unwrap_err();
        assert!(err.contains("cue 1") && err.contains("exceed"), "{err}");
        assert_eq!(p, before);

        // Transition beats: negative, non-finite, longer than the cue are refused.
        for (kind, beats, ease, needle) in [
            (TransitionKind::Blend, -1.0, Ease::Linear, "beats"),
            (TransitionKind::Morph, f64::INFINITY, Ease::InOut, "beats"),
            (TransitionKind::Blend, 9.0, Ease::Out, "exceed"),
        ] {
            let err = p.set_cue_transition(1, kind, beats, ease).unwrap_err();
            assert!(err.contains("cue 1") && err.contains(needle), "{err}");
            assert_eq!(p, before);
        }

        // Unknown oscillation / unknown scene are refused naming the cue and the name.
        let err = p.set_cue_oscillation(0, "ghost").unwrap_err();
        assert!(err.contains("cue 0") && err.contains("ghost"), "{err}");
        let err = p.set_cue_scene(0, Some("ghost")).unwrap_err();
        assert!(err.contains("cue 0") && err.contains("ghost"), "{err}");
        assert_eq!(p, before);

        // A cue with no oscillation and no scene is refused.
        let err = p.set_cue_oscillation(0, "").unwrap_err();
        assert!(
            err.contains("cue 0") && err.contains("no oscillation"),
            "{err}"
        );
        assert_eq!(p, before);

        // A valid transition edit lands exactly as given.
        p.set_cue_transition(1, TransitionKind::Morph, 1.5, Ease::InOut)
            .expect("a valid transition");
        assert_eq!(p.cues[1].transition.kind, TransitionKind::Morph);
        assert_eq!(p.cues[1].transition.beats, 1.5);
        assert_eq!(p.cues[1].transition.ease, Ease::InOut);

        // A cue that names only a scene resolves through the scene's oscillation.
        p.set_cue_scene(0, Some("intro"))
            .expect("cue 0 shows the scene");
        p.set_cue_oscillation(0, "")
            .expect("still valid through its scene");
        assert!(p.cues[0].oscillation.is_empty());
        assert_eq!(p.cues[0].scene.as_deref(), Some("intro"));
        assert!(p.validate().is_ok());
        // Clearing the scene then leaves nothing to draw and is refused.
        let err = p.set_cue_scene(0, None).unwrap_err();
        assert!(err.contains("cue 0"), "{err}");
        assert_eq!(p.cues[0].scene.as_deref(), Some("intro"));
    }

    #[test]
    fn cue_edit_refuses_to_remove_the_last_cue_or_break_a_trigger() {
        // The last cue cannot be removed.
        let mut p = demo();
        p.cues.truncate(1);
        p.cues[0].scene = None;
        p.triggers.retain(|trigger| {
            !matches!(
                &trigger.action,
                TriggerAction::Goto(crate::project::CueRef::Index(1))
            )
        });
        let before = p.clone();
        let err = p.remove_cue(0).unwrap_err();
        assert!(err.contains("cue 0") && err.contains("last cue"), "{err}");
        assert_eq!(p, before);

        // A `goto` index that would fall past the end blocks the removal...
        let mut p = demo();
        p.triggers.push(Trigger::new(
            TriggerOn::Note(62),
            TriggerAction::Goto(crate::project::CueRef::Index(1)),
        ));
        let before = p.clone();
        let err = p.remove_cue(1).unwrap_err();
        assert!(err.contains("trigger 3") && err.contains("cue 1"), "{err}");
        assert_eq!(p, before);

        // ...and so does a `goto` by name that only the removed cue carries.
        let mut p = demo();
        p.cues[1].scene = None;
        p.triggers.push(Trigger::new(
            TriggerOn::Note(63),
            TriggerAction::Goto(crate::project::CueRef::Name("b".into())),
        ));
        let before = p.clone();
        let err = p.remove_cue(1).unwrap_err();
        assert!(err.contains("trigger 3") && err.contains("b"), "{err}");
        assert_eq!(p, before);

        // Without such a trigger the removal works; a remaining `goto` index stays valid.
        let mut p = demo();
        p.cues[1].scene = None;
        let removed = p.remove_cue(1).expect("no trigger names the removed cue");
        assert_eq!(removed.oscillation, "b");
        assert_eq!(p.cues.len(), 1);
        assert!(p.validate().is_ok());
    }

    #[test]
    fn scene_edits_create_validate_clamp_and_refuse_duplicates() {
        let mut p = demo();
        let before = p.clone();

        // ensure_scene on an existing name is idempotent and does not overwrite it.
        p.ensure_scene("intro", Some("b"))
            .expect("existing scene stays");
        assert_eq!(p.scenes.len(), 1);
        assert_eq!(p.scenes[0].oscillation.as_deref(), Some("a"));
        assert_eq!(p.scenes[0].params.get("fit.margin"), Some(&0.2));

        // ensure_scene creates a new scene with no overrides, optionally bare.
        p.ensure_scene("warm", Some("b")).expect("create a scene");
        assert_eq!(p.scenes.len(), 2);
        assert_eq!(p.scenes[1], {
            let mut scene = Scene::new("warm");
            scene.oscillation = Some("b".into());
            scene
        });
        p.ensure_scene("bare", None).expect("create a bare scene");
        assert_eq!(p.scenes.len(), 3);
        assert_eq!(p.scenes[2].oscillation, None);

        // A blank name and an unknown oscillation are refused naming the scene.
        let err = p.ensure_scene("  ", Some("a")).unwrap_err();
        assert!(err.contains("scene") && err.contains("name"), "{err}");
        let err = p.ensure_scene("ghost", Some("nope")).unwrap_err();
        assert!(err.contains("ghost") && err.contains("nope"), "{err}");
        assert_eq!(p.scenes.len(), 3);

        // A free name generator never collides.
        assert_eq!(p.unique_scene_name("intro"), "intro-2");
        assert_eq!(p.unique_scene_name("fresh"), "fresh");
        assert_eq!(p.unique_scene_name("   "), "scene");
        p.ensure_scene("intro-2", Some("a")).unwrap();
        assert_eq!(p.unique_scene_name("intro"), "intro-3");

        // Duplicate names cannot be introduced by the API; a hand-built duplicate is a
        // document error naming both.
        let mut duplicate = demo();
        duplicate.scenes.push(Scene::new("intro"));
        let err = duplicate.validate().unwrap_err();
        assert!(
            err.contains("duplicate name") && err.contains("intro"),
            "{err}"
        );

        // set_scene_param validates the id, the verb rule and finiteness, naming scene+id.
        let err = p.set_scene_param("warm", "nope.id", 1.0).unwrap_err();
        assert!(err.contains("warm") && err.contains("nope.id"), "{err}");
        let err = p.set_scene_param("warm", "show.next", 1.0).unwrap_err();
        assert!(
            err.contains("warm") && err.contains("show.next") && err.contains("verb"),
            "{err}"
        );
        let err = p
            .set_scene_param("warm", "fit.margin", f64::NAN)
            .unwrap_err();
        assert!(
            err.contains("warm") && err.contains("fit.margin") && err.contains("finite"),
            "{err}"
        );
        assert_eq!(p.scenes[1].params.len(), 0);
        let err = p.set_scene_param("nope", "fit.margin", 0.1).unwrap_err();
        assert!(err.contains("scene \"nope\""), "{err}");

        // Values are stored as given (consumers clamp through the registry).
        p.set_scene_param("warm", "fit.margin", 9.0)
            .expect("set a param");
        assert_eq!(p.scenes[1].params.get("fit.margin"), Some(&9.0));
        p.set_scene_param("warm", "motion.amp", 0.3)
            .expect("motion.* ids are scene params");
        assert_eq!(p.scenes[1].params.get("motion.amp"), Some(&0.3));

        // set_scene_params replaces the map.
        let mut params = BTreeMap::new();
        params.insert("warp.amount".to_string(), 0.4);
        p.set_scene_params("warm", params.clone()).unwrap();
        assert_eq!(p.scenes[1].params, params);
        assert_eq!(p.scenes[1].params.get("fit.margin"), None);

        // Motion and look overrides set and clear; invalid values are refused naming the
        // scene and the field, leaving the scene unchanged.
        let sway = MotionSpec::from_legacy(OscMotion {
            mode: MotionMode::Sway,
            period_beats: 3.0,
            amp: 0.2,
            phase: 0.0,
        });
        p.set_scene_motion("warm", Some(sway.clone())).unwrap();
        assert_eq!(p.scenes[1].motion, Some(sway.clone()));
        let mut bad = sway.clone();
        bad.period_beats = 0.0;
        let err = p.set_scene_motion("warm", Some(bad)).unwrap_err();
        assert!(
            err.contains("warm") && err.contains("period_beats"),
            "{err}"
        );
        assert_eq!(p.scenes[1].motion, Some(sway.clone()));
        p.set_scene_motion("warm", None).unwrap();
        assert_eq!(p.scenes[1].motion, None);

        let look = OscLook {
            exposure: 2.0,
            ..OscLook::default()
        };
        p.set_scene_look("warm", Some(look)).unwrap();
        assert_eq!(p.scenes[1].look, Some(look));
        let bad = OscLook {
            exposure: -1.0,
            ..OscLook::default()
        };
        let err = p.set_scene_look("warm", Some(bad)).unwrap_err();
        assert!(
            err.contains("warm") && err.contains("look.exposure"),
            "{err}"
        );
        assert_eq!(p.scenes[1].look, Some(look));
        p.set_scene_look("warm", None).unwrap();
        assert_eq!(p.scenes[1].look, None);

        // remove_scene refuses while a cue or a scene trigger uses it.
        let mut p = demo();
        let err = p.remove_scene("intro").unwrap_err();
        assert!(
            err.contains("scene \"intro\"") && err.contains("cue 1"),
            "{err}"
        );
        assert_eq!(p.scenes.len(), 1);
        p.triggers.push(Trigger::new(
            TriggerOn::Note(64),
            TriggerAction::Scene("intro".into()),
        ));
        p.set_cue_scene(1, None).unwrap();
        let err = p.remove_scene("intro").unwrap_err();
        assert!(
            err.contains("scene \"intro\"") && err.contains("trigger 3"),
            "{err}"
        );
        assert_eq!(p.scenes.len(), 1);
        p.triggers.pop();
        let removed = p.remove_scene("intro").expect("nothing uses it now");
        assert_eq!(removed.name, "intro");
        assert!(p.scenes.is_empty());
        let err = p.remove_scene("intro").unwrap_err();
        assert!(err.contains("scene \"intro\""), "{err}");
        assert_ne!(p, before);
    }

    #[test]
    fn cue_edits_leave_untouched_fields_byte_identical_round_trip() {
        let mut p = demo();
        p.oscillations[0].mix = Some(OscMix {
            source: crate::MixSource::File,
            path: Some("bed.wav".into()),
            ..OscMix::default()
        });
        p.triggers.push(Trigger::new(
            TriggerOn::Cc(22),
            TriggerAction::Scene("intro".into()),
        ));
        p.triggers.push(
            Trigger::new(TriggerOn::Note(65), TriggerAction::Next)
                .with_quantise(crate::session::Quantise::NextBar),
        );

        let untouched_triggers = p.triggers.clone();
        let untouched_settings = p.settings;
        let untouched_oscillations = p.oscillations.clone();

        p.add_cue(None, Cue::new("c", 2.0, cut())).unwrap();
        p.move_cue(2, 0).unwrap();
        p.set_cue_length(1, 6.0).unwrap();
        p.set_cue_transition(1, TransitionKind::Morph, 1.0, Ease::Out)
            .unwrap();
        p.set_scene_param("intro", "warp.amount", 0.3).unwrap();
        p.set_scene_look(
            "intro",
            Some(OscLook {
                exposure: 4.2,
                ..OscLook::default()
            }),
        )
        .unwrap();
        p.set_scene_motion(
            "intro",
            Some(MotionSpec::from_legacy(OscMotion {
                mode: MotionMode::Pulse,
                period_beats: 2.0,
                amp: 0.15,
                phase: 0.0,
            })),
        )
        .unwrap();
        p.ensure_scene("outro", Some("c")).unwrap();

        assert_eq!(p.triggers, untouched_triggers);
        assert_eq!(p.settings, untouched_settings);
        assert_eq!(p.oscillations, untouched_oscillations);

        let json = to_project_json(&p).expect("the edited project saves");
        assert!(json.contains(PROJECT_FORMAT), "{json}");
        let back = parse_project(&json).expect("the saved document loads");
        assert_eq!(back, p);
        assert_eq!(to_project_json(&back).unwrap(), json);
        assert_eq!(back.triggers, untouched_triggers);
        assert_eq!(back.settings, untouched_settings);
        assert_eq!(back.oscillations, untouched_oscillations);
        assert!(json.contains("\"mix\""), "the mixer block survives: {json}");
        assert!(
            json.contains("\"quantise\": \"next_bar\""),
            "the trigger quantise survives: {json}"
        );
    }

    #[test]
    fn add_oscillation_refuses_duplicates_and_keeps_the_table_on_error() {
        let mut p = demo();
        let before = p.clone();

        // A fresh name lands at the end; every other field of the document is untouched.
        let d = osc("d", "D");
        let at = p.add_oscillation(d.clone()).expect("add a new oscillation");
        assert_eq!(at, 3);
        assert_eq!(p.oscillations[3], d);
        assert_eq!(p.cues, before.cues);
        assert_eq!(p.scenes, before.scenes);
        assert_eq!(p.triggers, before.triggers);
        assert!(p.validate().is_ok());

        // A duplicate name is refused naming the oscillation; a blank one too.
        let err = p.add_oscillation(osc("a", "X")).unwrap_err();
        assert!(
            err.contains("oscillation \"a\"") && err.contains("already has"),
            "{err}"
        );
        let err = p.add_oscillation(osc("   ", "X")).unwrap_err();
        assert!(err.contains("name") && err.contains("empty"), "{err}");

        // Document rules still apply: an unknown profile and a bad look are refused.
        let mut bad = osc("e", "E");
        bad.profile = "nope".into();
        let err = p.add_oscillation(bad).unwrap_err();
        assert!(err.contains("unknown profile"), "{err}");
        let mut bad = osc("f", "F");
        bad.look.exposure = -1.0;
        let err = p.add_oscillation(bad).unwrap_err();
        assert!(err.contains("look.exposure"), "{err}");
        assert_eq!(p.oscillations.len(), 4);

        // Unique names follow the scene rule: base, base-2, base-3…
        assert_eq!(p.unique_oscillation_name("a"), "a-2");
        assert_eq!(p.unique_oscillation_name("fresh"), "fresh");
        assert_eq!(p.unique_oscillation_name("  "), "osc");
        p.add_oscillation(osc("a-2", "Z")).unwrap();
        assert_eq!(p.unique_oscillation_name("a"), "a-3");
    }
}
