//! The global parameter table — every registry entry (`docs/live-design.md` §4).
//!
//! [`TABLE`] is the single source of truth the whole stack reads its numeric
//! parameters from; [`registry`] wraps it in a validated [`Registry`].
//!
//! # Where the numbers come from
//!
//! - **Existing graph-module parameters copy their `owb-graph` spec verbatim** (name,
//! `min`, `max`, `default` from the `*_PARAMS` statics in
//! `crates/owb-graph/src/modules.rs`): `text.height` → `source.height`,
//! `fit.margin`, `transform.{tx,ty,rot_deg,sx,sy}` → `xform.{tx,ty,rz,sx,sy}`,
//! `resample.max_step`, `morph.{t,mode}`, `scan.{n,order,allocation,blanking,
//! blank_samples}` → `scan.{samples,order,budget,blanking,blank_samples}`,
//! `warp-*.amount/axis` → `warp.{amount,axis}`, `hatch.{spacing,angle_deg}`,
//! `select-group.group` → `select.group`. Two entries deliberately differ, both
//! because a later decision already changed the value the module will carry:
//! - `xform.sx` / `xform.sy` are the **signed** scale range −8…8 (D22: mirror =
//! negative scale); the 2D `transform` module still says 0.01…8 until S2b-01
//! widens it. Default 1 is unchanged.
//! - `morph.t` defaults to **0** (§4.3: `t = 0` is "no morph", byte-identical to an
//! oscillation without a `morph` block); the graph `morph` node still defaults to
//! 0.5. Range 0…1 is unchanged.
//! - **New parameters** (`xform.tz/rx/ry/sz/sh_*`, `cam.*`, `motion.*`, `morph.t`,
//! `inst.*`, `look.*`, `render.*`, `profile.kind`, `show.*`) use the ranges and
//! defaults written in `docs/live-design.md` §4.2 / §4.2.1 / §4.3 where they are
//! given (rotation ±3600, shear −4…4, `cam.fov` 5…150/50, `cam.yaw` ±360,
//! `cam.pitch` ±89, `look.exposure` 3.6, `look.bloom` 0.35, `look.halo` 0.06,
//! `look.persistence` 0.04, `motion.amp` 0.10, `motion.period_beats` 2, `inst.gain`
//! 0.8, the legacy `exposure` audio gain) and a documented placeholder where the
//! design only says ">0" or names the id (`cam.dist`, `cam.ortho_h`, `inst.glide`,
//! `inst.keytrack`, `inst.deflection`, `motion.loop`, `motion.period_beats` upper
//! bound, `render.preview_fps`, the `render.raster` choices from `app/web`).
//! - **Mixer rows** (`mix.gain_a`, `mix.gain_b`, `mix.xfade`, `mix.law`) are the
//! Rack output stage's parameters (`docs/rack-mixer.md` §1): gains in dB with −60
//! the off detent, fader 0…1, law a discrete selector (default `smooth`).
//! - `step` did not exist on the old graph `ParamSpec`; the value here is the UI
//! increment (angles in whole degrees, `scan.samples` in 1, sliders in 0.01 unless
//! the app used something finer).
//!
//! # Classes (`docs/live-design.md` §4.1)
//!
//! - **Signal ∧ automatable** — the instrument's host parameters, including the stepped
//! selectors (`motion.preset` is explicitly host-automatable; `warp.kind` / `warp.axis`
//! / `cam.mode` are "every row signal-class, automatable" per §4.2).
//! - **Signal, not automatable** — graph/Scene-state parameters: `source.height`
//! (source content is Scene state) and `morph.mode` (§4.3: structural, changes the
//! compiled plan).
//! - **Screen** — display-only (`look.*`, `render.*`, `profile.kind`, `scan.blanking`);
//! never a host parameter of the instrument.
//! - **Verb** — the `owb-show` host-verb ids (`show.scene` + the momentary verbs),
//! returned only by [`Registry::host_params_show`].
//!
//! # ABI rules
//!
//! Every `discrete` list is append-only in order: `motion.preset[0] == "off"`,
//! `cam.mode[0] == "ortho"`, `inst.pitch_mode[0] == "free"`, `profile.kind[0] ==
//! "ideal-dc"`, `render.raster[3] == "512"`. `profile.kind` is the design's bare
//! `profile` entry under a dotted id (the id grammar requires `<group>.<name>`);
//! `show.scene` is a stepped selector over 16 scene slots (index labels `"0"`…`"15"`,
//! default slot 0) until S5 fills the real scene list.

use crate::{ParamClass, ParamSpec, Registry};

// ------------------------------------------------------------ discrete value lists

/// `motion.preset` values — **order is ABI** (`[0] = "off"` is the default).
pub static MOTION_PRESETS: [&str; 14] = [
    "off", "sway", "spin_x", "spin_y", "spin_z", "tumble", "orbit", "bob", "pulse", "roll",
    "flip_x", "flip_y", "wobble", "custom",
];

/// `cam.mode` values (`[0]` = ortho is the identity default).
pub static CAM_MODES: [&str; 2] = ["ortho", "persp"];

/// `inst.pitch_mode` values (D1: free-rate default).
pub static PITCH_MODES: [&str; 2] = ["free", "frame_locked"];

/// `warp.axis` values (matches the graph warp nodes' 0/1/2 = x/y/z).
pub static WARP_AXES: [&str; 3] = ["x", "y", "z"];

/// `warp.kind` values (the four registered graph warp nodes, in module order).
pub static WARP_KINDS: [&str; 4] = ["bend", "twist", "taper", "spherize"];

/// `scan.order` values (matches the graph scan node: 0 solve, 1 preserve).
pub static SCAN_ORDERS: [&str; 2] = ["solve", "preserve"];

/// `scan.budget` values (the graph scan node's `allocation`: 0/1/2).
pub static SCAN_BUDGETS: [&str; 3] = ["length", "time_weight", "uniform"];

/// `morph.mode` values (the graph morph node's `mode`: 0 pair, 1 auto, 2 single).
pub static MORPH_MODES: [&str; 3] = ["pair", "auto", "single"];

/// `mix.law` values — the mixer's crossfade laws, in the order the backend parses them.
pub static MIX_LAWS: [&str; 3] = ["linear", "equal_power", "smooth"];

/// `look.kind` values (the two `owb-sim` looks).
pub static LOOK_KINDS: [&str; 2] = ["scope", "oracle"];

/// `scan.blanking` values (matches the graph scan node: 0 hard jump, 1 z-blank).
pub static BLANKINGS: [&str; 2] = ["hard_jump", "z_blank"];

/// `profile.kind` values — the `ScopeProfile::presets()` names, in preset order.
pub static PROFILES: [&str; 5] = [
    "ideal-dc",
    "ac-soundcard-15.9hz",
    "tek-2205-like",
    "vectrex-like",
    "dso-xy-like",
];

/// `render.raster` values — the raster choices the app exposes, `[3] = "512"`.
pub static RASTERS: [&str; 6] = ["256", "384", "448", "512", "640", "768"];

/// `show.scene` values — 16 scene slots (index labels) until S5 fills the list.
static SHOW_SCENES: [&str; 16] = [
    "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14", "15",
];

// ------------------------------------------------------------------------ table

/// The built-in parameter registry (`docs/live-design.md` §4).
pub static TABLE: [ParamSpec; 62] = [
    // ------------------------------------------------------ signal, continuous
    ParamSpec::new(
        "source.height",
        "Height",
        "",
        0.01,
        64.0,
        1.0,
        0.05,
        ParamClass::Signal,
        false,
    ),
    ParamSpec::new(
        "fit.margin",
        "Fit margin",
        "",
        0.0,
        0.5,
        0.08,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "xform.tx",
        "Translate X",
        "",
        -8.0,
        8.0,
        0.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "xform.ty",
        "Translate Y",
        "",
        -8.0,
        8.0,
        0.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "xform.tz",
        "Translate Z",
        "",
        -8.0,
        8.0,
        0.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "xform.rx",
        "Rotate X",
        "deg",
        -3600.0,
        3600.0,
        0.0,
        1.0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "xform.ry",
        "Rotate Y",
        "deg",
        -3600.0,
        3600.0,
        0.0,
        1.0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "xform.rz",
        "Rotate Z",
        "deg",
        -3600.0,
        3600.0,
        0.0,
        1.0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "xform.sx",
        "Scale X",
        "",
        -8.0,
        8.0,
        1.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "xform.sy",
        "Scale Y",
        "",
        -8.0,
        8.0,
        1.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "xform.sz",
        "Scale Z",
        "",
        -8.0,
        8.0,
        1.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "xform.sh_xy",
        "Shear XY",
        "",
        -4.0,
        4.0,
        0.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "xform.sh_xz",
        "Shear XZ",
        "",
        -4.0,
        4.0,
        0.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "xform.sh_yz",
        "Shear YZ",
        "",
        -4.0,
        4.0,
        0.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "warp.amount",
        "Warp amount",
        "",
        -4.0,
        4.0,
        0.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "resample.max_step",
        "Max step",
        "",
        1e-4,
        8.0,
        0.01,
        0.001,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "hatch.spacing",
        "Hatch spacing",
        "",
        1e-4,
        8.0,
        0.05,
        0.001,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "hatch.angle_deg",
        "Hatch angle",
        "deg",
        -180.0,
        180.0,
        0.0,
        1.0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "select.group",
        "Group",
        "",
        0.0,
        65_535.0,
        0.0,
        1.0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "scan.samples",
        "Samples",
        "smp",
        0.0,
        65_536.0,
        0.0,
        1.0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "scan.blank_samples",
        "Blank samples",
        "smp",
        0.0,
        64.0,
        2.0,
        1.0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "motion.amp",
        "Amount",
        "",
        0.0,
        1.0,
        0.10,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "motion.period_beats",
        "Period",
        "beats",
        0.05,
        64.0,
        2.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "motion.phase",
        "Phase",
        "",
        0.0,
        1.0,
        0.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "motion.loop",
        "Loop",
        "fr",
        1.0,
        1000.0,
        120.0,
        1.0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "morph.t",
        "Morph",
        "",
        0.0,
        1.0,
        0.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "cam.yaw",
        "Yaw",
        "deg",
        -360.0,
        360.0,
        0.0,
        1.0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "cam.pitch",
        "Pitch",
        "deg",
        -89.0,
        89.0,
        0.0,
        1.0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "cam.dist",
        "Distance",
        "",
        0.01,
        100.0,
        5.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "cam.fov",
        "FOV",
        "deg",
        5.0,
        150.0,
        50.0,
        1.0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "cam.ortho_h",
        "Ortho height",
        "",
        0.01,
        8.0,
        1.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "inst.gain",
        "Gain",
        "",
        0.0,
        1.0,
        0.8,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "inst.glide",
        "Glide",
        "ms",
        0.0,
        2000.0,
        0.0,
        1.0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "inst.keytrack",
        "Keytrack",
        "",
        0.0,
        1.0,
        1.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "inst.deflection",
        "Deflection",
        "",
        0.0,
        2.0,
        1.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "mix.gain_a",
        "A gain",
        "dB",
        -60.0,
        12.0,
        0.0,
        0.1,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "mix.gain_b",
        "B gain",
        "dB",
        -60.0,
        12.0,
        0.0,
        0.1,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::new(
        "mix.xfade",
        "Crossfade",
        "",
        0.0,
        1.0,
        0.0,
        0.01,
        ParamClass::Signal,
        true,
    ),
    // -------------------------------------------------------- signal, stepped
    ParamSpec::stepped(
        "motion.preset",
        "Motion",
        "",
        &MOTION_PRESETS,
        0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::stepped(
        "cam.mode",
        "Camera mode",
        "",
        &CAM_MODES,
        0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::stepped(
        "inst.pitch_mode",
        "Pitch mode",
        "",
        &PITCH_MODES,
        0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::stepped(
        "warp.axis",
        "Warp axis",
        "",
        &WARP_AXES,
        0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::stepped(
        "warp.kind",
        "Warp shape",
        "",
        &WARP_KINDS,
        0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::stepped(
        "scan.order",
        "Order",
        "",
        &SCAN_ORDERS,
        0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::stepped(
        "scan.budget",
        "Budget",
        "",
        &SCAN_BUDGETS,
        0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::stepped(
        "morph.mode",
        "Morph mode",
        "",
        &MORPH_MODES,
        1,
        ParamClass::Signal,
        false,
    ),
    ParamSpec::stepped(
        "mix.law",
        "Crossfade law",
        "",
        &MIX_LAWS,
        2,
        ParamClass::Signal,
        true,
    ),
    // ------------------------------------------------------ screen, continuous
    ParamSpec::new(
        "look.exposure",
        "Exposure",
        "",
        0.5,
        6.0,
        3.6,
        0.05,
        ParamClass::Screen,
        false,
    ),
    ParamSpec::new(
        "look.bloom",
        "Bloom",
        "",
        0.0,
        0.8,
        0.35,
        0.01,
        ParamClass::Screen,
        false,
    ),
    ParamSpec::new(
        "look.halo",
        "Halation",
        "",
        0.0,
        0.3,
        0.06,
        0.005,
        ParamClass::Screen,
        false,
    ),
    ParamSpec::new(
        "look.persistence",
        "Persistence",
        "",
        0.0,
        0.25,
        0.04,
        0.005,
        ParamClass::Screen,
        false,
    ),
    ParamSpec::new(
        "render.preview_fps",
        "Preview fps",
        "fps",
        1.0,
        60.0,
        10.0,
        1.0,
        ParamClass::Screen,
        false,
    ),
    // --------------------------------------------------------- screen, stepped
    ParamSpec::stepped(
        "look.kind",
        "Look",
        "",
        &LOOK_KINDS,
        0,
        ParamClass::Screen,
        false,
    ),
    ParamSpec::stepped(
        "scan.blanking",
        "Blanking",
        "",
        &BLANKINGS,
        0,
        ParamClass::Screen,
        false,
    ),
    ParamSpec::stepped(
        "profile.kind",
        "Profile",
        "",
        &PROFILES,
        0,
        ParamClass::Screen,
        false,
    ),
    ParamSpec::stepped(
        "render.raster",
        "Raster",
        "",
        &RASTERS,
        3,
        ParamClass::Screen,
        false,
    ),
    // ------------------------------------------------------- host verbs (show)
    ParamSpec::stepped(
        "show.scene",
        "Scene",
        "",
        &SHOW_SCENES,
        0,
        ParamClass::Verb,
        false,
    ),
    ParamSpec::new(
        "show.next",
        "Next",
        "",
        0.0,
        1.0,
        0.0,
        1.0,
        ParamClass::Verb,
        false,
    ),
    ParamSpec::new(
        "show.prev",
        "Prev",
        "",
        0.0,
        1.0,
        0.0,
        1.0,
        ParamClass::Verb,
        false,
    ),
    ParamSpec::new(
        "show.go",
        "Go",
        "",
        0.0,
        1.0,
        0.0,
        1.0,
        ParamClass::Verb,
        false,
    ),
    ParamSpec::new(
        "show.hold",
        "Hold",
        "",
        0.0,
        1.0,
        0.0,
        1.0,
        ParamClass::Verb,
        false,
    ),
    ParamSpec::new(
        "show.resume",
        "Resume",
        "",
        0.0,
        1.0,
        0.0,
        1.0,
        ParamClass::Verb,
        false,
    ),
];

/// The built-in table wrapped in a validated [`Registry`].
///
/// Validation is cheap (62 entries, linear) and the table is a compile-time constant,
/// so this cannot fail — the `expect` is guarded by the unit tests and would be a
/// build-time bug, not user input.
pub fn registry() -> Registry {
    Registry::new(&TABLE).expect("the built-in parameter table must validate")
}
