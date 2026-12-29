//! Scene runtime — resolve a [`Scene`] into render state, and switch scenes with a
//! click-free sample-domain crossfade (`docs/live-design.md` §6.1–6.2, §4, §4.3).
//!
//! A [`Scene`] is pure document data: a name, an optional oscillation, `params` keyed by
//! **registry id** (`owb-params`), and optional `look` / `motion` overrides. [`SceneState`]
//! is that document resolved into the four things a render path needs — the oscillation to
//! draw, its parameters clamped through the registry, the tube look and the beat-driven
//! motion — as plain data, deterministically, with no clock, no device and no cache:
//!
//! ```text
//! Scene { name, oscillation, params, look, motion }
//! │                 │       └──────┬──────┘
//! │        owb_params::resolve    └─ Option: absent = the oscillation's own
//! ▼                 ▼
//! SceneState { name, oscillation, params (clamped), look, motion }
//! ```
//!
//! # Resolving a scene
//!
//! [`SceneState::for_scene`] resolves a [`Scene`] against the project's oscillations and
//! the parameter table; [`SceneState::for_cue`] resolves what a [`Cue`] shows, where the
//! cue may name the oscillation itself and a scene supplies the state on top (§6.1: "a cue
//! without `scene` behaves exactly as today"). Every rule is the document's, and the errors
//! name the scene (or the cue) and the id, like [`Project::validate`](crate::Project::validate).
//!
//! `params` values are pushed through [`owb_params::resolve`]: finite values clamp into the
//! spec's range, a non-finite one reads as the spec default. The resolution never drops an
//! override silently — an id the registry does not know is an error, and a host verb is not
//! a value a scene may set (validation catches both for a `.owb`; a hand-built project gets
//! the same errors here).
//!
//! [`SceneState::apply`] turns a state back into a project: the scene's oscillation with
//! its look and motion written on, and its `params` written into the graph nodes that carry
//! those registry ids (the id ↔ `kind.param` table is `owb_graph::modules::registry_id`,
//! the same one `owb-graph`'s registry-parity test holds the two tables to). Compiling that
//! project with [`ProjectEngine`](crate::ProjectEngine) renders the scene, which is how the
//! params, the look and the motion reach a frame.
//!
//! # The switch
//!
//! A scene change is a hard cut in the document (a `scene` trigger, a cue naming another
//! scene) but never a hard cut in the samples: [`SceneSwitch`] holds the outgoing and the
//! incoming [`SceneState`] plus a **sample-domain** crossfade over `N` samples, and
//! [`SceneSwitch::mix`] turns one frame from each side into the frame to play. Weight `t`
//! walks `1/N, 2/N, …, 1` over the window's samples, so the first window sample is almost
//! entirely the outgoing side, the last window sample is **exactly** the incoming sample
//! (`t = 1`, and `owb_audio::output::crossfade` is exact at its endpoints), and the samples
//! after the window are the incoming frame's byte for byte. The blend itself is
//! [`owb_audio::output::crossfade`] — one call per sample, so the audio crate's own rule
//! (clamping, the `f32 → f64 → f32` round trip, `z` only when both sides carry it) decides
//! every sample.
//!
//! # The bound
//!
//! Write `a` for the outgoing stream and `b` for the incoming one, `n` samples per frame,
//! and `t_k[i] = (k·n + i + 1)/N` for sample `i` of window frame `k`. Between two frames the
//! weight moves by exactly `n/N` at every sample index, so
//!
//! ```text
//! y_k[i] − y_{k−1}[i] = (1 − t_k)(a_k[i] − a_{k−1}[i])
//! + t_k(b_k[i] − b_{k−1}[i])
//! + (n/N)(b_{k−1}[i] − a_{k−1}[i])
//! ```
//!
//! and the largest step from one frame to the next at the same sample index is at most
//!
//! ```text
//! S + (n/N)·D
//! ```
//!
//! where `S` is the larger of the two sides' own frame-to-frame step at that sample (their
//! motion included) and `D = max |b[i] − a[i]|` is how far apart the two scenes are — the
//! step a hard cut would make at the same instant. Within one frame the weight moves by
//! only `1/N` per sample, so the largest sample-to-sample step inside the blended frame is
//! at most `S + D/N`. Both bounds are tighter than a cut (`D`) whenever the window spans
//! more than one frame (`N > n`); a window of `N = n` is one frame of ramp and buys nothing,
//! and `N = 0` reads as a cut.
//!
//! # Local beats
//!
//! A scene starts its own clock: `local_beat(beat) = beat − start_beat` is `0` at the
//! switch ([`SceneSwitch::local_beat`], [`SceneRuntime::local_beat`]), so the scene's
//! [`OscMotion`] — and any beat-driven parameter the scene carries, such as the §4.3
//! `morph.t` sweep — starts at beat 0 when the scene starts, not where the timeline happens
//! to be. That is the same rule the engine already applies per cue side in a transition
//! (`docs/project.md` §3): each side animates at its own local beat.
//!
//! # Out of scope
//!
//! Trigger dispatch (`scene` / `param` actions, quantise) is the trigger engine's
//! (s2-03) and the show runtime's (s2-04); this module is the headless state and the
//! crossfade those drive. Nothing here reads a clock, opens a device or allocates per
//! sample beyond the blend itself.

use std::collections::BTreeMap;

use owb_core::frame::Frame;
use owb_graph::{Graph, Registry};
use owb_params::table::MOTION_PRESETS;

use crate::motion::MotionSpec;
use crate::osc::{OscLook, OscMotion, Oscillation};
use crate::project::{Cue, Project, Scene};
use crate::targets::MotionField;

/// A [`Scene`] resolved into render state.
///
/// Plain data, deterministic: the same project and scene always give an equal state, and
/// the state carries no clock, no cache and no handle. `name` is empty for a state resolved
/// from a cue that names no scene (`for_cue`), which is how "the cue's own oscillation, no
/// scene overrides" is spelled.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneState {
    /// The scene's name; empty when the state came from a cue that names no scene.
    pub name: String,
    /// The embedded [`Oscillation`] this state renders.
    pub oscillation: String,
    /// Parameter overrides keyed by registry id, already clamped through the registry.
    pub params: BTreeMap<String, f64>,
    /// The tube the render plane reads: the oscillation's look, or the scene's override.
    pub look: OscLook,
    /// Beat-driven motion: the scene's override, else the oscillation's own, with the
    /// `motion.amp` / `motion.period_beats` / `motion.phase` entries of `params` applied
    /// (clamped through the registry). `motion.preset` and `motion.loop` have no
    /// [`OscMotion`] field — [`SceneState::motion_spec`] carries the full motion view.
    pub motion: OscMotion,
}

impl SceneState {
    /// Resolve the scene called `name` of `project`.
    ///
    /// Errors name the name that did not resolve: an unknown scene, a scene that names no
    /// oscillation, an unknown oscillation, an unknown parameter id or a host verb.
    pub fn for_name(project: &Project, name: &str) -> Result<Self, String> {
        let scene = project
            .scene(name)
            .ok_or_else(|| format!("scene {name:?}: this project has no scene by that name"))?;
        Self::for_scene(project, scene)
    }

    /// Resolve `scene` against the project's oscillations and the parameter table.
    ///
    /// The scene must name an oscillation (a bare scene is a parameter / look state that
    /// only a cue's own oscillation can complete — see [`SceneState::for_cue`]).
    pub fn for_scene(project: &Project, scene: &Scene) -> Result<Self, String> {
        let who = format!("scene {:?}", scene.name);
        let oscillation = scene
            .oscillation
            .as_deref()
            .ok_or_else(|| format!("{who}: names no oscillation"))?;
        let osc = project
            .oscillation(oscillation)
            .ok_or_else(|| format!("{who}: unknown oscillation {oscillation:?}"))?;
        let params = resolve_params(&who, &scene.params)?;
        let motion = refine_motion(scene.motion.unwrap_or(osc.motion), &params);
        Ok(Self {
            name: scene.name.clone(),
            oscillation: oscillation.to_string(),
            params,
            look: scene.look.unwrap_or(osc.look),
            motion,
        })
    }

    /// Resolve the state `cue` shows: its own oscillation (or the one its scene supplies)
    /// with the scene's `params` / `look` / `motion` on top.
    ///
    /// A cue naming no scene resolves to its oscillation's own settings with an empty
    /// `params` map and an empty `name` — exactly the pre-scene behaviour (§6.1).
    pub fn for_cue(project: &Project, cue: &Cue) -> Result<Self, String> {
        let scene = match cue.scene.as_deref() {
            Some(name) => Some(
                project
                    .scene(name)
                    .ok_or_else(|| format!("cue: unknown scene {name:?}"))?,
            ),
            None => None,
        };
        let oscillation = if cue.oscillation.is_empty() {
            match scene.and_then(|scene| scene.oscillation.clone()) {
                Some(name) => name,
                None => {
                    return Err(match &cue.scene {
                        Some(name) => format!(
                            "cue: scene {name:?} names no oscillation and the cue names none \
                             either"
                        ),
                        None => "cue: names no oscillation and no scene".to_string(),
                    })
                }
            }
        } else {
            cue.oscillation.clone()
        };
        let osc = project
            .oscillation(&oscillation)
            .ok_or_else(|| format!("cue: unknown oscillation {oscillation:?}"))?;
        let who = match scene {
            Some(scene) => format!("scene {:?}", scene.name),
            None => format!("cue's oscillation {oscillation:?}"),
        };
        let params = match scene {
            Some(scene) => resolve_params(&who, &scene.params)?,
            None => BTreeMap::new(),
        };
        let base_motion = scene.and_then(|scene| scene.motion).unwrap_or(osc.motion);
        let motion = refine_motion(base_motion, &params);
        Ok(Self {
            name: scene.map_or_else(String::new, |scene| scene.name.clone()),
            oscillation,
            params,
            look: scene.and_then(|scene| scene.look).unwrap_or(osc.look),
            motion,
        })
    }

    /// The full beat-driven motion this state renders, as the engine's [`MotionSpec`].
    ///
    /// Starts from [`SceneState::motion`] (the scene's `motion` override, else the
    /// oscillation's own, with `motion.amp` / `motion.period_beats` / `motion.phase`
    /// applied) and applies the remaining `motion.*` entries of [`SceneState::params`]:
    /// `motion.preset` selects the `MOTION_PRESETS` entry by its rounded index, so a scene
    /// can start a preset bundle such as `spin_x` or `sway`; `motion.loop` is accepted as
    /// scene data but is a preview loop length (frames), not a frame-motion field, so it
    /// leaves the spec alone. Values are already clamped through the registry.
    pub fn motion_spec(&self) -> MotionSpec {
        let mut spec = MotionSpec::from_legacy(self.motion);
        for (id, &value) in &self.params {
            match MotionField::from_registry_id(id) {
                Some(MotionField::Amp) => spec.amp = value,
                Some(MotionField::PeriodBeats) => spec.period_beats = value,
                Some(MotionField::Phase) => spec.phase = value,
                Some(MotionField::Preset) => {
                    let last = MOTION_PRESETS.len() - 1;
                    let index = if value.is_finite() {
                        value.round().clamp(0.0, last as f64) as usize
                    } else {
                        0
                    };
                    spec.preset = crate::rack::preset_for(MOTION_PRESETS[index]);
                }
                // `motion.loop` is a preview loop length, not a frame parameter; an id
                // outside `motion.*` is not a motion field.
                Some(MotionField::Loop) | None => {}
            }
        }
        spec
    }

    /// The resolved value of one registry parameter, when this state sets it.
    pub fn param(&self, id: &str) -> Option<f64> {
        self.params.get(id).copied()
    }

    /// The oscillation this state renders, with its look and motion written on.
    pub fn oscillation(&self, project: &Project) -> Result<Oscillation, String> {
        let mut osc = project
            .oscillation(&self.oscillation)
            .ok_or_else(|| format!("{}: unknown oscillation {:?}", self.who(), self.oscillation))?
            .clone();
        osc.look = self.look;
        osc.motion = self.motion;
        Ok(osc)
    }

    /// The project with this state applied — the scene's oscillation carries its look,
    /// motion and `params`, so compiling it renders the scene.
    pub fn apply(&self, project: &Project) -> Result<Project, String> {
        self.apply_with(project, &Registry::builtin())
    }

    /// [`SceneState::apply`] against a host-supplied module catalogue; `registry` decides
    /// which node parameters a registry id can name.
    pub fn apply_with(&self, project: &Project, registry: &Registry) -> Result<Project, String> {
        let mut scened = self.oscillation(project)?;
        self.apply_params(&mut scened.graph, registry);
        let mut out = project.clone();
        match out
            .oscillations
            .iter_mut()
            .find(|osc| osc.name == self.oscillation)
        {
            Some(slot) => *slot = scened,
            // `oscillation()` already found it in the same project, so this only guards a
            // caller that mutated the project in between.
            None => {
                return Err(format!(
                    "{}: unknown oscillation {:?}",
                    self.who(),
                    self.oscillation
                ))
            }
        }
        Ok(out)
    }

    /// Write this state's registry parameters into `graph`'s node parameters; returns how
    /// many were written.
    ///
    /// An id is tied to a node parameter through [`owb_graph::modules::registry_id`] — the
    /// table `owb-graph`'s parity test holds the module specs and the registry to — so
    /// `xform.tx` lands on the `transform` node's first parameter and `warp.amount` on
    /// every `warp-*` node's `amount`. A node listing fewer parameters than its module
    /// describes (the document may omit trailing ones) is padded with that module's
    /// defaults first, so writing one parameter never shifts the meaning of another. An id
    /// no node of this graph carries (a tube or instrument parameter, or a knob this
    /// oscillation has no node for) is left alone, not an error.
    pub fn apply_params(&self, graph: &mut Graph, registry: &Registry) -> usize {
        let mut written = 0usize;
        for node in &mut graph.nodes {
            let Some(desc) = registry.describe(&node.kind) else {
                continue;
            };
            for (index, spec) in desc.params.iter().enumerate() {
                let Some(id) = owb_graph::modules::registry_id(&node.kind, spec.name) else {
                    continue;
                };
                let Some(&value) = self.params.get(id) else {
                    continue;
                };
                while node.params.len() <= index {
                    let fill = desc
                        .params
                        .get(node.params.len())
                        .map_or(0.0, |spec| spec.default);
                    node.params.push(fill);
                }
                node.params[index] = value;
                written += 1;
            }
        }
        written
    }

    /// `scene "intro"`, or `oscillation "logo"` for a state without a scene name.
    fn who(&self) -> String {
        if self.name.is_empty() {
            format!("oscillation {:?}", self.oscillation)
        } else {
            format!("scene {:?}", self.name)
        }
    }
}

/// Resolve `params` (registry ids) through the parameter table.
///
/// Finite values clamp into their spec's range and a non-finite one reads as the spec
/// default ([`owb_params::resolve`]); the map stays a [`BTreeMap`], so iteration order is
/// the same on every call.
fn resolve_params(
    who: &str,
    params: &BTreeMap<String, f64>,
) -> Result<BTreeMap<String, f64>, String> {
    let registry = owb_params::table::registry();
    let mut resolved = BTreeMap::new();
    for (id, value) in params {
        let spec = registry
            .get(id)
            .ok_or_else(|| format!("{who}: unknown parameter id {id:?}"))?;
        if spec.class == owb_params::ParamClass::Verb {
            return Err(format!(
                "{who}: parameter {id:?} is a host verb, not a value parameter"
            ));
        }
        resolved.insert(id.clone(), owb_params::resolve(spec, *value));
    }
    Ok(resolved)
}

/// Apply the `OscMotion`-field `motion.*` entries of resolved `params` onto `motion`.
///
/// `motion.preset` and `motion.loop` have no [`OscMotion`] field; [`SceneState::motion_spec`]
/// carries the preset bundle and accepts `motion.loop` as inert scene data.
fn refine_motion(motion: OscMotion, params: &BTreeMap<String, f64>) -> OscMotion {
    let mut out = motion;
    for (id, &value) in params {
        match MotionField::from_registry_id(id) {
            Some(MotionField::Amp) => out.amp = value,
            Some(MotionField::PeriodBeats) => out.period_beats = value,
            Some(MotionField::Phase) => out.phase = value,
            Some(MotionField::Preset) | Some(MotionField::Loop) | None => {}
        }
    }
    out
}

/// One scene switch in progress: the state being left, the state being entered, the
/// generation it belongs to, and a sample-domain crossfade over `samples` samples.
///
/// The window is measured in **samples**, not frames: an `N`-sample switch spans
/// `ceil(N / n)` frames of an `n`-sample project. Its size is the caller's, and the module
/// docs state the bound the resulting seam satisfies (`S + (n/N)·D` frame to frame,
/// `S + D/N` within a frame).
#[derive(Debug, Clone, PartialEq)]
pub struct SceneSwitch {
    outgoing: SceneState,
    incoming: SceneState,
    generation: u64,
    samples: u32,
    position: u32,
    start_beat: f64,
}

impl SceneSwitch {
    /// A switch from `outgoing` to `incoming`, belonging to `generation` of its runtime and
    /// launched at timeline beat `start_beat`, spread over `samples` samples.
    ///
    /// A zero-length window reads as one sample (a cut); a non-finite `start_beat` reads as
    /// `0`, so the local-beat rule stays total.
    pub fn new(
        outgoing: SceneState,
        incoming: SceneState,
        generation: u64,
        start_beat: f64,
        samples: u32,
    ) -> Self {
        Self {
            outgoing,
            incoming,
            generation,
            samples: samples.max(1),
            position: 0,
            start_beat: if start_beat.is_finite() {
                start_beat
            } else {
                0.0
            },
        }
    }

    /// The state being faded out.
    pub fn outgoing(&self) -> &SceneState {
        &self.outgoing
    }

    /// The state being faded in.
    pub fn incoming(&self) -> &SceneState {
        &self.incoming
    }

    /// The generation this switch belongs to (`SceneRuntime::generation` when it started).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Length of the crossfade window in samples (`> 0`).
    pub fn samples(&self) -> u32 {
        self.samples
    }

    /// Samples emitted since the switch started.
    pub fn position(&self) -> u32 {
        self.position
    }

    /// Timeline beat the switch landed on; the incoming scene's beat 0.
    pub fn start_beat(&self) -> f64 {
        self.start_beat
    }

    /// Progress through the window, `0..=1` (`1` once it is done).
    pub fn amount(&self) -> f64 {
        f64::from(self.position.min(self.samples)) / f64::from(self.samples)
    }

    /// `true` once the window's samples have all been emitted.
    pub fn is_done(&self) -> bool {
        self.position >= self.samples
    }

    /// The incoming scene's own beat at `timeline_beat` — `0` at the switch.
    pub fn local_beat(&self, timeline_beat: f64) -> f64 {
        if timeline_beat.is_finite() {
            timeline_beat - self.start_beat
        } else {
            0.0
        }
    }

    /// Cross-fade one frame pair into the frame to play.
    ///
    /// `outgoing` is the outgoing scene's frame at **its own** beat (it keeps animating
    /// through the window) and `incoming` the incoming scene's frame at the incoming local
    /// beat. The result carries the incoming side's `index` and `generation` — the project
    /// frame belongs to the scene being entered — and `z` only when both sides carry one,
    /// which is `owb_audio::output::crossfade`'s own rule. Samples past the window (in this
    /// frame or in every later one) are the incoming frame's, byte for byte. Frames of
    /// different lengths cannot be blended, so that is an error naming both.
    pub fn mix(&mut self, outgoing: &Frame, incoming: &Frame) -> Result<Frame, String> {
        if outgoing.n != incoming.n {
            return Err(format!(
                "scene switch: frames differ in length ({} vs {} samples)",
                outgoing.n, incoming.n
            ));
        }
        let n = incoming.n as usize;
        if outgoing.xy.len() != 2 * n || incoming.xy.len() != 2 * n {
            return Err(format!(
                "scene switch: frame buffers do not hold 2 x {n} samples ({} and {})",
                outgoing.xy.len(),
                incoming.xy.len()
            ));
        }
        let mut mixed = incoming.clone();
        let total = u64::from(self.samples);
        let start = u64::from(self.position);
        if start >= total {
            return Ok(mixed);
        }
        // `z` rides along only when both sides carry one (`owb_audio::output::crossfade`'s
        // rule); a frame that loses it loses it for the whole window, not per sample.
        let z_side = match (&outgoing.z, &incoming.z) {
            (Some(a), Some(b)) if a.len() >= n && b.len() >= n => Some((a, b)),
            _ => None,
        };
        if z_side.is_none() {
            mixed.z = None;
        }
        // One-sample probes, reused: the blend is the audio crate's, called per sample.
        let mut a = Frame::from_xy(0, 1, vec![0.0, 0.0]);
        let mut b = Frame::from_xy(0, 1, vec![0.0, 0.0]);
        if z_side.is_some() {
            a.z = Some(vec![0.0]);
            b.z = Some(vec![0.0]);
        }
        for j in 0..n {
            let sample = start + j as u64;
            if sample >= total {
                break;
            }
            // `t` is 1-based: the window's first sample already leans `1/N` to the incoming
            // side and its last one is exactly `1`, i.e. the incoming sample.
            let t = (sample + 1) as f64 / total as f64;
            a.xy[0] = outgoing.xy[2 * j];
            a.xy[1] = outgoing.xy[2 * j + 1];
            b.xy[0] = incoming.xy[2 * j];
            b.xy[1] = incoming.xy[2 * j + 1];
            if let (Some((za, zb)), Some(az), Some(bz)) = (z_side, a.z.as_mut(), b.z.as_mut()) {
                az[0] = za[j];
                bz[0] = zb[j];
            }
            let one = owb_audio::output::crossfade(&a, &b, t);
            mixed.xy[2 * j] = one.xy[0];
            mixed.xy[2 * j + 1] = one.xy[1];
            if let (Some(mz), Some(oz)) = (mixed.z.as_mut(), one.z.as_ref()) {
                mz[j] = oz[0];
            }
        }
        self.position = self
            .position
            .saturating_add(u32::try_from(n).unwrap_or(u32::MAX));
        Ok(mixed)
    }
}

/// The scene a show is playing, plus the switch it is in the middle of.
///
/// The runtime owns the two pieces of state a switch cannot keep on its own: the
/// **generation** counter (monotonic, `0` for the scene it started on, `+1` per switch) and
/// the length of every window it starts. It holds no clock and no engine — the caller
/// renders the incoming scene's frames (at the scene's own local beat) and hands them to
/// [`SceneRuntime::mix`], so the runtime stays pure data like the state it drives.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneRuntime {
    current: SceneState,
    generation: u64,
    samples: u32,
    /// Beat the current scene started at; `local_beat` is measured from here.
    start_beat: f64,
    window: Option<SceneSwitch>,
}

impl SceneRuntime {
    /// A runtime playing `state`, whose switches each span `samples` samples (`0` reads as
    /// `1`). The scene starts at beat `0`; [`SceneRuntime::switch_to`] moves the origin.
    pub fn new(state: SceneState, samples: u32) -> Self {
        Self {
            current: state,
            generation: 0,
            samples: samples.max(1),
            start_beat: 0.0,
            window: None,
        }
    }

    /// The scene playing now (the incoming one once a window is done).
    pub fn current(&self) -> &SceneState {
        &self.current
    }

    /// Switch counter: `0` for the scene the runtime started on, `+1` per
    /// [`SceneRuntime::switch_to`].
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Length in samples of every window this runtime starts.
    pub fn samples(&self) -> u32 {
        self.samples
    }

    /// Beat the current scene started at.
    pub fn start_beat(&self) -> f64 {
        self.start_beat
    }

    /// `true` while a crossfade window is still emitting blended samples.
    pub fn is_fading(&self) -> bool {
        self.window.is_some()
    }

    /// The switch in progress, if any.
    pub fn switching(&self) -> Option<&SceneSwitch> {
        self.window.as_ref()
    }

    /// The current scene's own beat at `timeline_beat` — `0` when it started.
    pub fn local_beat(&self, timeline_beat: f64) -> f64 {
        if timeline_beat.is_finite() {
            timeline_beat - self.start_beat
        } else {
            0.0
        }
    }

    /// Switch to `incoming` at timeline beat `start_beat`; returns the new generation.
    ///
    /// A switch that arrives while a window is still running takes that window's
    /// **incoming** state as its outgoing one, so the output never jumps back to a scene the
    /// ear (and the beam) has already left — two presses in a row still give one ramp, not a
    /// snap back.
    pub fn switch_to(&mut self, incoming: SceneState, start_beat: f64) -> u64 {
        self.generation = self.generation.saturating_add(1);
        let outgoing = match self.window.take() {
            Some(window) => window.incoming,
            None => self.current.clone(),
        };
        let start_beat = if start_beat.is_finite() {
            start_beat
        } else {
            0.0
        };
        self.start_beat = start_beat;
        self.window = Some(SceneSwitch::new(
            outgoing,
            incoming,
            self.generation,
            start_beat,
            self.samples,
        ));
        self.generation
    }

    /// Cross-fade one frame pair through the running window, or hand back the incoming frame
    /// untouched when no window is running (the scene is settled).
    pub fn mix(&mut self, outgoing: &Frame, incoming: &Frame) -> Result<Frame, String> {
        let Some(window) = self.window.as_mut() else {
            return Ok(incoming.clone());
        };
        let mixed = window.mix(outgoing, incoming)?;
        if window.is_done() {
            let window = self.window.take().expect("a window was mixed above");
            self.current = window.incoming;
        }
        Ok(mixed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ProjectEngine;
    use crate::osc::{MotionMode, Oscillation};
    use crate::project::{ProjectSettings, Transition};
    use owb_graph::Node;

    /// The frame budget every fixture oscillation scans to.
    const N: f64 = 128.0;

    /// `text → fit(0.08) → transform(tx, …) → scan(N)`, the engine's usual shape.
    fn graph(text: &str, tx: f64) -> Graph {
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text(text));
        let fit = g.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let xform =
            g.add_node(Node::new("xform", "transform").with_params(vec![tx, 0.0, 0.0, 1.0, 1.0]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![N]));
        g.connect((src, 0), (fit, 0));
        g.connect((fit, 0), (xform, 0));
        g.connect((xform, 0), (scan, 0));
        g
    }

    fn osc(name: &str, text: &str, tx: f64) -> Oscillation {
        Oscillation::new(name, graph(text, tx))
    }

    fn sway(period_beats: f64, amp: f64, phase: f64) -> OscMotion {
        OscMotion {
            mode: MotionMode::Sway,
            period_beats,
            amp,
            phase,
        }
    }

    /// Two oscillations (`a`: `A` at tx 0, `b`: `B` at tx 0.3), one cue each (8 beats, cut),
    /// and two scenes: `alpha` renders `a` with a look override, two registry params and a
    /// sway; `beta` renders `b` with its own sway and one param.
    fn project() -> Project {
        let mut alpha = Scene::new("alpha");
        alpha.oscillation = Some("a".into());
        alpha.params.insert("look.exposure".into(), 4.5);
        alpha.params.insert("xform.tx".into(), 0.25);
        alpha.look = Some(OscLook {
            exposure: 2.0,
            ..OscLook::default()
        });
        alpha.motion = Some(sway(3.0, 0.20, 0.0));

        let mut beta = Scene::new("beta");
        beta.oscillation = Some("b".into());
        beta.params.insert("xform.tx".into(), -0.20);
        beta.motion = Some(sway(2.5, 0.15, 0.125));

        Project {
            name: "scene-test".into(),
            bpm: 120.0,
            meter: [4, 4],
            clock: "internal".into(),
            looping: false,
            settings: ProjectSettings::default(),
            oscillations: vec![osc("a", "A", 0.0), osc("b", "B", 0.3)],
            scenes: vec![alpha, beta],
            cues: vec![
                Cue::new("a", 8.0, Transition::cut()),
                Cue::new("b", 8.0, Transition::cut()),
            ],
            triggers: Vec::new(),
            automation: Vec::new(),
            tap_modulators: Vec::new(),
        }
    }

    /// Largest difference between two frames at the same sample.
    fn frame_step(a: &Frame, b: &Frame) -> f64 {
        assert_eq!(a.n, b.n, "frame lengths differ");
        let mut worst = 0.0f64;
        for (x, y) in a.xy.iter().zip(&b.xy) {
            worst = worst.max((f64::from(*x) - f64::from(*y)).abs());
        }
        worst
    }

    /// Largest step between consecutive samples (per axis) inside one frame.
    fn within_step(frame: &Frame) -> f64 {
        let n = frame.n as usize;
        let mut worst = 0.0f64;
        for i in 1..n {
            for axis in 0..2 {
                let step = (f64::from(frame.xy[2 * i + axis])
                    - f64::from(frame.xy[2 * (i - 1) + axis]))
                .abs();
                worst = worst.max(step);
            }
        }
        worst
    }

    // ------------------------------------------------------------- resolving a scene

    #[test]
    fn scene_state_resolves_oscillation_params_look_and_motion() {
        let p = project();
        let alpha = SceneState::for_name(&p, "alpha").expect("alpha resolves");
        assert_eq!(alpha.name, "alpha");
        assert_eq!(alpha.oscillation, "a");
        assert_eq!(alpha.param("xform.tx"), Some(0.25));
        assert_eq!(alpha.param("look.exposure"), Some(4.5));
        assert_eq!(alpha.look.exposure, 2.0, "the scene overrides the tube");
        assert_eq!(
            alpha.look.bloom,
            OscLook::default().bloom,
            "and only what it sets"
        );
        assert_eq!(alpha.motion, sway(3.0, 0.20, 0.0));
        assert_eq!(alpha.param("nope.id"), None);

        // A scene with no overrides takes the oscillation's own look and motion.
        let beta = SceneState::for_name(&p, "beta").expect("beta resolves");
        assert_eq!(beta.look, p.oscillations[1].look);
        assert_eq!(beta.motion, sway(2.5, 0.15, 0.125));

        // Determinism: the same document resolves to an equal state, in any order.
        assert_eq!(
            SceneState::for_name(&p, "alpha").expect("alpha resolves"),
            alpha
        );

        // A cue with no scene is its oscillation, untouched — the pre-scene behaviour.
        let plain = SceneState::for_cue(&p, &p.cues[0]).expect("cue 0 resolves");
        assert_eq!(plain.name, "");
        assert_eq!(plain.oscillation, "a");
        assert!(plain.params.is_empty());
        assert_eq!(plain.look, p.oscillations[0].look);
        assert_eq!(plain.motion, p.oscillations[0].motion);

        // A cue that names a scene *and* its own oscillation keeps the cue's oscillation and
        // takes the scene's state (the cue wins on what to draw, the scene on how).
        let both = Cue::new("b", 8.0, Transition::cut()).with_scene("alpha");
        let state = SceneState::for_cue(&p, &both).expect("the cue resolves");
        assert_eq!(state.oscillation, "b");
        assert_eq!(state.name, "alpha");
        assert_eq!(state.look.exposure, 2.0);
        assert_eq!(state.motion, sway(3.0, 0.20, 0.0));
        assert_eq!(state.param("xform.tx"), Some(0.25));

        // A cue with no oscillation borrows the scene's (the s2-01 rule).
        let borrowed = Cue::new("", 8.0, Transition::cut()).with_scene("beta");
        assert_eq!(
            SceneState::for_cue(&p, &borrowed)
                .expect("the scene supplies the oscillation")
                .oscillation,
            "b"
        );
    }

    #[test]
    fn scene_state_params_clamp_through_the_registry() {
        let mut p = project();
        // Registry ranges: `look.exposure` 0.5..6.0 (default 3.6), `xform.tx` -8..8.
        p.scenes[0].params.insert("look.exposure".into(), 99.0);
        p.scenes[0].params.insert("xform.tx".into(), -99.0);
        p.scenes[0].params.insert("motion.amp".into(), f64::NAN);
        let state = SceneState::for_name(&p, "alpha").expect("the scene resolves");
        let registry = owb_params::table::registry();
        assert_eq!(
            state.param("look.exposure"),
            Some(registry.get("look.exposure").unwrap().max)
        );
        assert_eq!(
            state.param("xform.tx"),
            Some(registry.get("xform.tx").unwrap().min)
        );
        assert_eq!(
            state.param("motion.amp"),
            Some(registry.get("motion.amp").unwrap().default),
            "a non-finite override reads as the spec default"
        );
        // The document itself rejects these, so this is the total path for a hand-built
        // project only — it clamps rather than dropping the override.
        assert!(p.validate().is_err());
    }

    #[test]
    fn scene_state_errors_name_the_scene_and_the_id() {
        let p = project();
        let err = SceneState::for_name(&p, "nope").expect_err("no such scene");
        assert!(err.contains("nope"), "{err}");

        let mut bare = project();
        bare.scenes.push(Scene::new("bare"));
        let err = SceneState::for_name(&bare, "bare").expect_err("it names no oscillation");
        assert!(
            err.contains("bare") && err.contains("names no oscillation"),
            "{err}"
        );

        let mut unknown = project();
        unknown.scenes[0].oscillation = Some("ghost".into());
        let err = SceneState::for_name(&unknown, "alpha").expect_err("no such oscillation");
        assert!(err.contains("alpha") && err.contains("ghost"), "{err}");

        // A hand-built scene may carry an id the registry does not know, or a host verb.
        let mut bad_id = project();
        bad_id.scenes[0].params.insert("nope.id".into(), 1.0);
        let err = SceneState::for_name(&bad_id, "alpha").expect_err("unknown id");
        assert!(err.contains("alpha") && err.contains("nope.id"), "{err}");

        let mut verb = project();
        verb.scenes[0].params.insert("show.next".into(), 1.0);
        let err = SceneState::for_name(&verb, "alpha").expect_err("a verb is not a value");
        assert!(err.contains("show.next") && err.contains("verb"), "{err}");

        // Cues: an unknown scene, a scene with no oscillation and no own, and nothing at all.
        let mut cue_project = project();
        let mut lost = Cue::new("", 8.0, Transition::cut());
        lost.scene = Some("nope".into());
        let err = SceneState::for_cue(&cue_project, &lost).expect_err("no such scene");
        assert!(err.contains("nope"), "{err}");

        cue_project.scenes.push(Scene::new("bare"));
        let silent = Cue::new("", 8.0, Transition::cut()).with_scene("bare");
        let err = SceneState::for_cue(&cue_project, &silent).expect_err("nothing to draw");
        assert!(
            err.contains("bare") && err.contains("names no oscillation"),
            "{err}"
        );

        let nothing = Cue::new("", 8.0, Transition::cut());
        let err = SceneState::for_cue(&cue_project, &nothing).expect_err("nothing to draw");
        assert!(
            err.contains("no oscillation") && err.contains("no scene"),
            "{err}"
        );
    }

    /// The scene's params, look and motion reach the engine's frame: `apply` writes them
    /// onto the oscillation (look, motion), into its graph nodes (`params`, through
    /// `owb_graph::modules::registry_id`) and the compiled frame reflects all three.
    #[test]
    fn scene_params_look_and_motion_reach_the_engine_frame() {
        let p = project();

        // Baseline: the cue's oscillation as written, no scene applied.
        let mut plain = ProjectEngine::new(&p).expect("the project loads");
        let before = plain.frame_at(0.5).expect("the frame renders");

        // `beta` shows oscillation `b`; apply the scene and compile it.
        let beta = SceneState::for_name(&p, "beta").expect("beta resolves");
        let scened_project = beta.apply(&p).expect("beta applies");
        let scened_osc = scened_project.oscillation("b").expect("b exists").clone();
        assert_eq!(
            scened_osc.look, beta.look,
            "the look rides on the oscillation"
        );
        assert_eq!(scened_osc.motion, beta.motion, "and so does the motion");
        // `xform.tx` reached the transform node through the graph's own id table.
        let xform = scened_project.oscillations[1]
            .graph
            .node_index("xform")
            .expect("the fixture has a transform node");
        assert_eq!(
            scened_project.oscillations[1].graph.nodes[xform].params[0],
            beta.param("xform.tx").expect("beta sets xform.tx"),
            "the resolved registry value is the node's parameter"
        );

        // The motion alone moves the frame of `b` (cue 1 starts at beat 8).
        let mut engine = ProjectEngine::new(&scened_project).expect("the scene compiles");
        let moving = engine.frame_at(8.3).expect("the frame renders");
        assert_ne!(moving.xy, before.xy);
        let mut still = p.clone();
        still.oscillations[1].motion = OscMotion::off();
        let mut still_engine = ProjectEngine::new(&still).expect("the plain project loads");
        assert_ne!(
            moving,
            still_engine.frame_at(8.3).expect("the frame renders"),
            "the scene's motion must reach the frame"
        );
        // Two beats of the sway later the geometry has moved: the motion is beat-driven.
        assert_ne!(
            moving.xy,
            engine.frame_at(9.3).expect("the frame renders").xy,
            "the scene's motion must animate"
        );

        // And the parameter is what moves it: the same project without `xform.tx` written
        // into the node is a different frame.
        let mut without_param = scened_project.clone();
        without_param.oscillations[1].graph.nodes[xform].params[0] = 0.3;
        let mut without_engine = ProjectEngine::new(&without_param).expect("it loads");
        assert_ne!(
            moving,
            without_engine.frame_at(8.3).expect("the frame renders"),
            "the scene's param must reach the frame"
        );

        // `look` is the render plane's, not the scan's: it rides on the oscillation the
        // engine compiled, which is where the tube reads it. `alpha` sets 2.0 over the
        // default 3.6, so this is the override and not the oscillation's own value.
        let alpha = SceneState::for_name(&p, "alpha").expect("alpha resolves");
        assert_ne!(alpha.look.exposure, p.oscillations[0].look.exposure);
        let scened_alpha = alpha.apply(&p).expect("alpha applies");
        assert_eq!(
            scened_alpha
                .oscillation("a")
                .expect("a exists")
                .look
                .exposure,
            alpha.look.exposure,
            "the scene's look override reaches the oscillation the plane reads"
        );

        // A scene name no oscillation answers to is an error, not a panic.
        let lost = SceneState {
            name: "lost".into(),
            oscillation: "ghost".into(),
            params: BTreeMap::new(),
            look: OscLook::default(),
            motion: OscMotion::off(),
        };
        let err = lost.apply(&p).expect_err("no such oscillation");
        assert!(err.contains("lost") && err.contains("ghost"), "{err}");
    }

    /// `apply_params` writes only the ids a node's module carries, and pads a short node
    /// parameter list with the module's defaults instead of shifting the ones after it.
    #[test]
    fn scene_apply_params_matches_ids_to_nodes() {
        let p = project();
        let beta = SceneState::for_name(&p, "beta").expect("beta resolves");
        let registry = Registry::builtin();

        // A transform node carrying only `tx` gets `tx` and the module's defaults after it.
        let mut g = Graph::new();
        let src = g.add_node(Node::new("src", "text").with_text("X"));
        let xform = g.add_node(Node::new("xform", "transform").with_params(vec![0.0]));
        let scan = g.add_node(Node::new("scan", "scan").with_params(vec![N]));
        g.connect((src, 0), (xform, 0));
        g.connect((xform, 0), (scan, 0));
        let written = beta.apply_params(&mut g, &registry);
        assert_eq!(written, 1, "only `xform.tx` names a parameter here");
        assert_eq!(
            g.nodes[xform].params[0],
            beta.param("xform.tx").expect("beta sets xform.tx")
        );
        assert_eq!(
            g.nodes[xform].params.len(),
            1,
            "writing a parameter the node already lists does not lengthen it"
        );

        // An id for a parameter the node omits (the document may list a prefix only) pads
        // the list with that module's defaults, so writing one never shifts another. The
        // transform module's order is tx, ty, rot_deg, sx, sy, … .
        let mut sparse = Scene::new("shaped");
        sparse.oscillation = Some("a".into());
        sparse.params.insert("xform.sx".into(), 2.0);
        sparse.params.insert("xform.sy".into(), 0.5);
        let shaped = SceneState::for_scene(&p, &sparse).expect("it resolves");
        let mut short = Graph::new();
        let text = short.add_node(Node::new("src", "text").with_text("X"));
        let bare = short.add_node(Node::new("xform", "transform"));
        let out = short.add_node(Node::new("scan", "scan").with_params(vec![N]));
        short.connect((text, 0), (bare, 0));
        short.connect((bare, 0), (out, 0));
        assert_eq!(shaped.apply_params(&mut short, &registry), 2);
        assert_eq!(
            short.nodes[bare].params,
            vec![0.0, 0.0, 0.0, 2.0, 0.5],
            "the gap is the module's defaults, not zeros by accident"
        );

        // An id no node carries is left alone, and an empty params map writes nothing.
        let mut scene = Scene::new("tube");
        scene.oscillation = Some("a".into());
        scene.params.insert("look.exposure".into(), 4.0);
        let tube = SceneState::for_scene(&p, &scene).expect("it resolves");
        let mut plain = p.oscillations[0].graph.clone();
        let before = plain.nodes.clone();
        assert_eq!(tube.apply_params(&mut plain, &registry), 0);
        assert_eq!(plain.nodes, before, "a tube id touches no node");
    }

    // ------------------------------------------------------------------ the switch

    /// The switch spreads the seam over its window: every frame-to-frame and
    /// sample-to-sample step stays inside the bound the module docs state, and a cut at the
    /// same instant would be far larger.
    #[test]
    fn scene_switch_seam_step_is_bounded_by_the_documented_formula() {
        let p = project();
        let alpha = SceneState::for_name(&p, "alpha").expect("alpha resolves");
        let beta = SceneState::for_name(&p, "beta").expect("beta resolves");
        let left = alpha.apply(&p).expect("alpha applies");
        let right = beta.apply(&p).expect("beta applies");
        let mut out_engine = ProjectEngine::new(&left).expect("the outgoing project loads");
        let mut in_engine = ProjectEngine::new(&right).expect("the incoming project loads");

        let n = out_engine.samples_per_frame() as usize;
        assert_eq!(n, N as usize);
        let window = 4 * n as u32; // four frames of ramp
        let frames = (window as usize).div_ceil(n);
        assert_eq!(frames, 4);

        // The outgoing side's last frame before the switch, then both streams: the outgoing
        // one keeps animating at its own beats, the incoming one starts at its own beat 0
        // (beat 8 is cue 1's start, so its cue-local beat is the scene-local beat).
        let before = out_engine.frame_at(0.5).expect("the frame renders");
        let mut outgoing = Vec::new();
        let mut incoming = Vec::new();
        for step in 1..=frames {
            let out_beat = 0.5 + 0.25 * step as f64;
            let in_beat = 8.0 + 0.25 * (step - 1) as f64;
            outgoing.push(out_engine.frame_at(out_beat).expect("the frame renders"));
            incoming.push(in_engine.frame_at(in_beat).expect("the frame renders"));
        }

        // The sides' own movement and how far the two scenes are apart, measured on the very
        // frames the window consumes.
        let mut s_frame = frame_step(&before, &outgoing[0]);
        let mut s_within = within_step(&before).max(within_step(&outgoing[0]));
        let mut d = 0.0f64;
        for (out, inc) in outgoing.iter().zip(&incoming) {
            s_within = s_within.max(within_step(out)).max(within_step(inc));
            d = d.max(frame_step(out, inc));
        }
        for (a, b) in outgoing.windows(2).zip(incoming.windows(2)) {
            s_frame = s_frame.max(frame_step(&a[0], &a[1]));
            s_frame = s_frame.max(frame_step(&b[0], &b[1]));
        }
        assert!(
            d > 1e-3,
            "the two scenes must differ for the bound to mean anything: {d}"
        );

        let mut switch = SceneSwitch::new(alpha.clone(), beta.clone(), 1, 8.0, window);
        assert_eq!(switch.generation(), 1);
        assert_eq!(switch.local_beat(8.0), 0.0);
        let mut mixed = Vec::new();
        for (out, inc) in outgoing.iter().zip(&incoming) {
            mixed.push(switch.mix(out, inc).expect("the switch blends"));
        }
        assert!(switch.is_done(), "four frames fill a four-frame window");
        assert_eq!(switch.amount(), 1.0);
        assert_eq!(switch.position(), window);

        // Frame to frame at the same sample: at most the sides' own step + (n/N)·D.
        let frame_bound = s_frame + (n as f64 / f64::from(window)) * d;
        let mut worst_frame = frame_step(&before, &mixed[0]);
        for pair in mixed.windows(2) {
            worst_frame = worst_frame.max(frame_step(&pair[0], &pair[1]));
        }
        assert!(
            worst_frame <= frame_bound + 1e-6,
            "frame-to-frame step {worst_frame} exceeds the bound {frame_bound} \
             (S {s_frame}, D {d})"
        );
        // Inside one frame: at most the sides' own step + D/n… more precisely D/N.
        let within_bound = s_within + d / f64::from(window);
        let worst_within = mixed.iter().map(within_step).fold(0.0f64, f64::max);
        assert!(
            worst_within <= within_bound + 1e-6,
            "sample step {worst_within} exceeds the bound {within_bound} (S {s_within}, D {d})"
        );

        // The ramp is real: a cut at the same instant would jump by `d`, the crossfade
        // spreads it over four frames.
        assert!(
            worst_frame < d,
            "the crossfade must be gentler than the cut it replaces ({worst_frame} vs {d})"
        );

        // Past the window the output is the incoming frame, byte for byte.
        let settled = switch
            .mix(&outgoing[frames - 1], &incoming[frames - 1])
            .expect("a finished window still mixes");
        assert_eq!(settled, incoming[frames - 1]);

        // The window's last sample is exactly the incoming sample (`t = 1`), and the window
        // really is blended a frame earlier.
        assert_eq!(
            mixed[frames - 1].xy[2 * n - 2..],
            incoming[frames - 1].xy[2 * n - 2..],
            "the last window sample is the incoming sample"
        );
        assert_ne!(
            mixed[frames - 1].xy,
            incoming[frames - 1].xy,
            "the frame before the window's end is still blended"
        );
    }

    #[test]
    fn scene_switch_is_deterministic() {
        let p = project();
        let alpha = SceneState::for_name(&p, "alpha").expect("alpha resolves");
        let beta = SceneState::for_name(&p, "beta").expect("beta resolves");
        let left = alpha.apply(&p).expect("alpha applies");
        let right = beta.apply(&p).expect("beta applies");

        // The same inputs, through two independent runtimes, give identical samples.
        let run = |window: u32| {
            let mut out_engine = ProjectEngine::new(&left).expect("loads");
            let mut in_engine = ProjectEngine::new(&right).expect("loads");
            let mut runtime = SceneRuntime::new(alpha.clone(), window);
            runtime.switch_to(beta.clone(), 8.0);
            let mut frames = Vec::new();
            for k in 0..6 {
                let out = out_engine
                    .frame_at(0.5 + 0.25 * (k + 1) as f64)
                    .expect("renders");
                let inc = in_engine.frame_at(8.0 + 0.25 * k as f64).expect("renders");
                frames.push(runtime.mix(&out, &inc).expect("blends"));
            }
            frames
        };
        let first = run(N as u32);
        let second = run(N as u32);
        assert_eq!(first.len(), second.len());
        for (a, b) in first.iter().zip(&second) {
            assert_eq!(a.xy, b.xy, "the same inputs must give the same samples");
            assert_eq!(a.index, b.index);
            assert_eq!(a.generation, b.generation);
        }
        // Repeating one frame's blend with a fresh switch gives the same first frame.
        let mut fresh = SceneSwitch::new(alpha.clone(), beta.clone(), 1, 8.0, N as u32);
        let mut out_engine = ProjectEngine::new(&left).expect("loads");
        let mut in_engine = ProjectEngine::new(&right).expect("loads");
        let again = fresh
            .mix(
                &out_engine.frame_at(0.75).expect("renders"),
                &in_engine.frame_at(8.0).expect("renders"),
            )
            .expect("blends");
        assert_eq!(
            again.xy, first[0].xy,
            "the blend is a pure function of its inputs"
        );

        // Resolution is deterministic too.
        assert_eq!(
            SceneState::for_name(&p, "beta").expect("resolves"),
            SceneState::for_name(&p, "beta").expect("resolves")
        );
    }

    /// Every scene starts its own clock: beat 0 at the switch, so the incoming scene's
    /// motion (and any beat-driven parameter such as `morph.t`) starts at 0, not at the
    /// timeline beat the switch happened on.
    #[test]
    fn scene_switch_local_beats_start_at_zero() {
        let p = project();
        let alpha = SceneState::for_name(&p, "alpha").expect("alpha resolves");
        let beta = SceneState::for_name(&p, "beta").expect("beta resolves");

        // A `scene` trigger lands mid-beat: 7.5, not the cue's start.
        let switch = SceneSwitch::new(alpha.clone(), beta.clone(), 3, 7.5, 64);
        assert_eq!(switch.local_beat(7.5), 0.0);
        assert_eq!(switch.local_beat(8.0), 0.5);
        assert_eq!(
            switch.local_beat(f64::NAN),
            0.0,
            "a garbage beat reads as the start"
        );

        // The state's motion at the switch is its motion at its own beat 0.
        let base = [0.0, 0.0, 0.0, 1.0, 1.0];
        assert_eq!(
            beta.motion.transform_params(&base, switch.local_beat(7.5)),
            beta.motion.transform_params(&base, 0.0)
        );
        assert_ne!(
            beta.motion.transform_params(&base, 0.5),
            beta.motion.transform_params(&base, 0.0),
            "the fixture's motion must actually move with the beat"
        );

        // A frame rendered at the scene's own beat 0 is the cue's first frame — a scene
        // launched a quarter beat late shows that, not the pose the timeline's 8.25 has.
        let right = beta.apply(&p).expect("beta applies");
        let mut engine = ProjectEngine::new(&right).expect("loads");
        let late = SceneSwitch::new(alpha.clone(), beta.clone(), 3, 8.25, 64);
        assert_eq!(late.local_beat(8.25), 0.0);
        let scene_start = engine
            .frame_at(8.0 + late.local_beat(8.25))
            .expect("renders");
        assert_eq!(scene_start, engine.frame_at(8.0).expect("renders"));
        assert_ne!(
            scene_start,
            engine.frame_at(8.25).expect("renders"),
            "the scene must not start at the timeline's phase"
        );

        // The runtime keeps the origin too, and moves it on every switch.
        let mut runtime = SceneRuntime::new(alpha, 64);
        assert_eq!(
            runtime.local_beat(2.0),
            2.0,
            "the first scene starts at beat 0"
        );
        assert_eq!(runtime.switch_to(beta, 7.5), 1);
        assert_eq!(runtime.start_beat(), 7.5);
        assert_eq!(runtime.local_beat(7.5), 0.0);
        assert_eq!(runtime.local_beat(9.0), 1.5);
    }

    #[test]
    fn scene_runtime_counts_generations_and_finishes_the_window() {
        let p = project();
        let alpha = SceneState::for_name(&p, "alpha").expect("alpha resolves");
        let beta = SceneState::for_name(&p, "beta").expect("beta resolves");
        let left = alpha.apply(&p).expect("alpha applies");
        let right = beta.apply(&p).expect("beta applies");
        let mut out_engine = ProjectEngine::new(&left).expect("loads");
        let mut in_engine = ProjectEngine::new(&right).expect("loads");

        let mut runtime = SceneRuntime::new(alpha.clone(), 64);
        assert_eq!(
            runtime.generation(),
            0,
            "the starting scene is generation 0"
        );
        assert_eq!(runtime.current(), &alpha);
        assert!(!runtime.is_fading());
        assert!(runtime.switching().is_none());

        // No window running: the incoming frame passes through untouched.
        let out = out_engine.frame_at(0.5).expect("renders");
        let inc = in_engine.frame_at(8.0).expect("renders");
        assert_eq!(runtime.mix(&out, &inc).expect("mixes"), inc);

        // A switch is generation 1 and fades for one frame (N = 64 of n = 128).
        assert_eq!(runtime.switch_to(beta.clone(), 8.0), 1);
        assert!(runtime.is_fading());
        assert_eq!(runtime.switching().expect("a window").generation(), 1);
        assert_eq!(
            runtime.current(),
            &alpha,
            "the current scene changes when it is done"
        );
        let blended = runtime.mix(&out, &inc).expect("blends");
        assert_ne!(blended.xy, inc.xy, "the first frame is still blended");
        assert!(
            !runtime.is_fading(),
            "one 128-sample frame fills a 64-sample window"
        );
        assert_eq!(runtime.current(), &beta);
        assert!(runtime.switching().is_none());

        // Once settled, the frame is the incoming one bit for bit.
        let next = in_engine.frame_at(8.25).expect("renders");
        assert_eq!(runtime.mix(&out, &next).expect("mixes"), next);

        // A second switch is generation 2, and a switch that arrives mid-window takes the
        // in-flight incoming state as its outgoing one — the output never snaps back.
        assert_eq!(runtime.switch_to(alpha.clone(), 16.0), 2);
        let window = runtime.switching().expect("a window");
        assert_eq!(window.outgoing(), &beta);
        assert_eq!(window.incoming(), &alpha);
        assert_eq!(window.start_beat(), 16.0);
        assert_eq!(window.samples(), 64);
        assert_eq!(runtime.switch_to(beta.clone(), 16.5), 3);
        assert_eq!(
            runtime.switching().expect("a window").outgoing(),
            &alpha,
            "the window being left becomes the outgoing side"
        );

        // The blend keeps the incoming side's metadata: the frame belongs to the scene
        // being entered. A mismatched frame is an error, not a silently shortened frame,
        // and it does not consume the window.
        assert_eq!(
            runtime
                .mix(&out, &Frame::new(0, 32))
                .expect_err("frames of different lengths cannot be blended"),
            "scene switch: frames differ in length (128 vs 32 samples)"
        );
        assert!(
            runtime.is_fading(),
            "a failed blend must leave the window running"
        );
        let mixed = runtime.mix(&out, &inc).expect("blends");
        assert_eq!(mixed.index, inc.index);
        assert_eq!(mixed.generation, inc.generation);
    }

    /// `motion.amp` / `motion.period_beats` / `motion.phase` in a scene's `params` refine
    /// its motion; `motion.preset` selects a preset bundle and `motion.loop` is inert.
    #[test]
    fn scene_state_motion_params_refine_the_motion_and_its_spec() {
        use crate::motion::{transform_params, MotionPreset};

        let mut p = project();
        // `alpha`: sway(3.0, 0.20, 0.0) with motion.* params on top.
        p.scenes[0].params.insert("motion.amp".into(), 0.5);
        p.scenes[0].params.insert("motion.period_beats".into(), 4.0);
        p.scenes[0].params.insert("motion.phase".into(), 0.25);
        p.scenes[0].params.insert("motion.loop".into(), 90.0);
        let state = SceneState::for_name(&p, "alpha").expect("alpha resolves");
        assert_eq!(
            state.motion,
            sway(4.0, 0.5, 0.25),
            "the three numbers refine OscMotion"
        );
        assert_eq!(state.param("motion.amp"), Some(0.5));

        // Without motion.preset the spec is the legacy mode's preset with the refined
        // numbers, bit-identical to the legacy formulas.
        let spec = state.motion_spec();
        assert_eq!(spec.preset, MotionPreset::Sway);
        assert_eq!((spec.period_beats, spec.amp, spec.phase), (4.0, 0.5, 0.25));
        let base = [0.0, 0.0, 0.0, 1.0, 1.0];
        for beat in [0.0, 0.5, 1.7] {
            let legacy = state.motion.transform_params(&base, beat);
            let routed = transform_params(&spec, &base, beat);
            for (i, (a, b)) in legacy.iter().zip(&routed).enumerate() {
                assert_eq!(a.to_bits(), b.to_bits(), "beat {beat} slot {i}");
            }
        }

        // motion.loop is accepted but leaves the motion and the spec unchanged.
        let mut without_loop = p.clone();
        without_loop.scenes[0].params.remove("motion.loop");
        let plain = SceneState::for_name(&without_loop, "alpha").expect("resolves");
        assert_eq!(state.motion_spec(), plain.motion_spec());
        assert_eq!(state.motion, plain.motion);

        // motion.preset selects the MOTION_PRESETS entry by its rounded index: 2 = spin_x.
        p.scenes[0].params.insert("motion.preset".into(), 2.0);
        let spun = SceneState::for_name(&p, "alpha").expect("resolves");
        let spec = spun.motion_spec();
        assert_eq!(spec.preset, MotionPreset::SpinX);
        assert_eq!((spec.period_beats, spec.amp, spec.phase), (4.0, 0.5, 0.25));
        assert_ne!(
            transform_params(&spec, &base, 0.5),
            transform_params(&plain.motion_spec(), &base, 0.5),
            "the preset bundle must change the transform"
        );
        // A fractional index rounds; out-of-range clamps through the registry; a
        // non-finite value resolves to the default (0 = off).
        p.scenes[0].params.insert("motion.preset".into(), 4.4);
        assert_eq!(
            SceneState::for_name(&p, "alpha")
                .unwrap()
                .motion_spec()
                .preset,
            MotionPreset::SpinZ
        );
        p.scenes[0].params.insert("motion.preset".into(), 99.0);
        assert_eq!(
            SceneState::for_name(&p, "alpha")
                .unwrap()
                .motion_spec()
                .preset,
            MotionPreset::Custom,
            "clamped to the last MOTION_PRESETS entry"
        );
        p.scenes[0].params.insert("motion.preset".into(), f64::NAN);
        assert!(
            SceneState::for_name(&p, "alpha")
                .unwrap()
                .motion_spec()
                .is_off(),
            "a non-finite preset reads as the default (off)"
        );

        // `apply` writes the refined oscillation motion as well.
        p.scenes[0].params.insert("motion.preset".into(), 1.0);
        let state = SceneState::for_name(&p, "alpha").expect("resolves");
        let applied = state.apply(&p).expect("applies");
        let applied_osc = applied.oscillation("a").expect("a exists");
        assert_eq!(applied_osc.motion, sway(4.0, 0.5, 0.25));
        assert_eq!(state.motion_spec().preset, MotionPreset::Sway);
    }
}
