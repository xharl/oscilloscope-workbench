//! The instrument's host parameter set — one field per
//! `owb_params::table::registry().host_params_instrument()` entry, in registry order.
//!
//! **Regenerate from the registry, do not hand-edit.** `tests.rs` pins this list (ids, order,
//! types and numbers) to the registry query `class == Signal && automatable`, so any drift
//! between `owb-params` and this file is a test failure: `host_params_equal_the_registry_query`
//! compares the ids from `InstrumentParams::param_map()` with the registry query, and
//! `no_screen_or_verb_param_is_a_host_param` rejects every `Screen` / `Verb` / non-automatable
//! entry.
//!
//! # Type mapping (`docs/live-design.md` §4)
//!
//! Driven by each [`owb_params::ParamSpec`]'s numbers, never by hand:
//!
//! - `step >= 1.0` (discrete or stepped: the stepped selectors `motion.preset`, `cam.mode`,
//! `inst.pitch_mode`, `warp.axis`, `warp.kind`, `scan.order`, `scan.budget`, and the
//! whole-unit integer controls `xform.rx`/`ry`/`rz`, `hatch.angle_deg`, `select.group`,
//! `scan.samples`, `scan.blank_samples`, `motion.loop`, `cam.yaw`, `cam.pitch`, `cam.fov`,
//! `inst.glide`) → [`IntParam`] with
//! `IntRange::Linear { min: min as i32, max: max as i32 }`, default `default as i32`;
//! - otherwise → [`FloatParam`] with `FloatRange::Linear { min, max }`, default `default as
//! f32`. The registry marks no entry skewed, so every range is linear.
//!
//! `.with_unit(spec.unit)` is applied whenever the registry gives a non-empty unit.
//!
//! Every number (label, min, max, default, unit) is read from the registry at construction
//! time through [`spec`], so only the field name, the `#[id = "…"]` attribute and the
//! Int/Float choice are written out here. The ids keep the registry's dots verbatim
//! (`#[id = "xform.tx"]`): tests compare against registry ids, so an id is never renamed.

use nih_plug::prelude::*;
use owb_params::ParamSpec;

/// Number of host parameters: every `class == Signal && automatable` registry entry.
///
/// That is 34 continuous entries plus 7 automatable stepped selectors (`motion.preset`,
/// `cam.mode`, `inst.pitch_mode`, `warp.axis`, `warp.kind`, `scan.order`, `scan.budget`).
pub const HOST_PARAM_COUNT: usize = 41;

/// The registry spec for a host parameter id.
///
/// The registry is a compile-time constant and `tests.rs` pins every id in this file to
/// `registry().host_params_instrument()`, so a miss is a build-time bug, never user input.
fn spec(id: &str) -> ParamSpec {
    let registry = owb_params::table::registry();
    *registry
        .get(id)
        .expect("every host parameter id is in the parameter registry")
}

/// A continuous host parameter built from its registry spec (`step < 1.0`).
fn float_param(id: &str) -> FloatParam {
    let spec = spec(id);
    let param = FloatParam::new(
        spec.label,
        spec.default as f32,
        FloatRange::Linear {
            min: spec.min as f32,
            max: spec.max as f32,
        },
    );
    if spec.unit.is_empty() {
        param
    } else {
        param.with_unit(spec.unit)
    }
}

/// A stepped / integer host parameter built from its registry spec (`step >= 1.0`).
fn int_param(id: &str) -> IntParam {
    let spec = spec(id);
    let param = IntParam::new(
        spec.label,
        spec.default as i32,
        IntRange::Linear {
            min: spec.min as i32,
            max: spec.max as i32,
        },
    );
    if spec.unit.is_empty() {
        param
    } else {
        param.with_unit(spec.unit)
    }
}

/// Everything the host can automate: `registry().host_params_instrument()`, in registry order.
///
/// `tests.rs` pins this list to the registry query so drift is a test failure.
#[derive(Params)]
pub struct InstrumentParams {
    /// `fit.margin` — "Fit margin", Float, 0.0…0.5, default 0.08.
    #[id = "fit.margin"]
    pub fit_margin: FloatParam,
    /// `xform.tx` — "Translate X", Float, -8…8, default 0.
    #[id = "xform.tx"]
    pub xform_tx: FloatParam,
    /// `xform.ty` — "Translate Y", Float, -8…8, default 0.
    #[id = "xform.ty"]
    pub xform_ty: FloatParam,
    /// `xform.tz` — "Translate Z", Float, -8…8, default 0.
    #[id = "xform.tz"]
    pub xform_tz: FloatParam,
    /// `xform.rx` — "Rotate X", Int (step 1), deg, -3600…3600, default 0.
    #[id = "xform.rx"]
    pub xform_rx: IntParam,
    /// `xform.ry` — "Rotate Y", Int (step 1), deg, -3600…3600, default 0.
    #[id = "xform.ry"]
    pub xform_ry: IntParam,
    /// `xform.rz` — "Rotate Z", Int (step 1), deg, -3600…3600, default 0.
    #[id = "xform.rz"]
    pub xform_rz: IntParam,
    /// `xform.sx` — "Scale X", Float, -8…8, default 1 (signed: negative = mirror).
    #[id = "xform.sx"]
    pub xform_sx: FloatParam,
    /// `xform.sy` — "Scale Y", Float, -8…8, default 1 (signed: negative = mirror).
    #[id = "xform.sy"]
    pub xform_sy: FloatParam,
    /// `xform.sz` — "Scale Z", Float, -8…8, default 1 (signed: negative = mirror).
    #[id = "xform.sz"]
    pub xform_sz: FloatParam,
    /// `xform.sh_xy` — "Shear XY", Float, -4…4, default 0.
    #[id = "xform.sh_xy"]
    pub xform_sh_xy: FloatParam,
    /// `xform.sh_xz` — "Shear XZ", Float, -4…4, default 0.
    #[id = "xform.sh_xz"]
    pub xform_sh_xz: FloatParam,
    /// `xform.sh_yz` — "Shear YZ", Float, -4…4, default 0.
    #[id = "xform.sh_yz"]
    pub xform_sh_yz: FloatParam,
    /// `warp.amount` — "Warp amount", Float, -4…4, default 0.
    #[id = "warp.amount"]
    pub warp_amount: FloatParam,
    /// `resample.max_step` — "Max step", Float, 1e-4…8, default 0.01.
    #[id = "resample.max_step"]
    pub resample_max_step: FloatParam,
    /// `hatch.spacing` — "Hatch spacing", Float, 1e-4…8, default 0.05.
    #[id = "hatch.spacing"]
    pub hatch_spacing: FloatParam,
    /// `hatch.angle_deg` — "Hatch angle", Int (step 1), deg, -180…180, default 0.
    #[id = "hatch.angle_deg"]
    pub hatch_angle_deg: IntParam,
    /// `select.group` — "Group", Int (step 1), 0…65535, default 0.
    #[id = "select.group"]
    pub select_group: IntParam,
    /// `scan.samples` — "Samples", Int (step 1), smp, 0…65536, default 0.
    #[id = "scan.samples"]
    pub scan_samples: IntParam,
    /// `scan.blank_samples` — "Blank samples", Int (step 1), smp, 0…64, default 2.
    #[id = "scan.blank_samples"]
    pub scan_blank_samples: IntParam,
    /// `motion.amp` — "Amount", Float, 0…1, default 0.10.
    #[id = "motion.amp"]
    pub motion_amp: FloatParam,
    /// `motion.period_beats` — "Period", Float, beats, 0.05…64, default 2.
    #[id = "motion.period_beats"]
    pub motion_period_beats: FloatParam,
    /// `motion.phase` — "Phase", Float, 0…1, default 0.
    #[id = "motion.phase"]
    pub motion_phase: FloatParam,
    /// `motion.loop` — "Loop", Int (step 1), fr, 1…1000, default 120.
    #[id = "motion.loop"]
    pub motion_loop: IntParam,
    /// `morph.t` — "Morph", Float, 0…1, default 0 (0 is "no morph").
    #[id = "morph.t"]
    pub morph_t: FloatParam,
    /// `cam.yaw` — "Yaw", Int (step 1), deg, -360…360, default 0.
    #[id = "cam.yaw"]
    pub cam_yaw: IntParam,
    /// `cam.pitch` — "Pitch", Int (step 1), deg, -89…89, default 0.
    #[id = "cam.pitch"]
    pub cam_pitch: IntParam,
    /// `cam.dist` — "Distance", Float, 0.01…100, default 5.
    #[id = "cam.dist"]
    pub cam_dist: FloatParam,
    /// `cam.fov` — "FOV", Int (step 1), deg, 5…150, default 50.
    #[id = "cam.fov"]
    pub cam_fov: IntParam,
    /// `cam.ortho_h` — "Ortho height", Float, 0.01…8, default 1.
    #[id = "cam.ortho_h"]
    pub cam_ortho_h: FloatParam,
    /// `inst.gain` — "Gain", Float, 0…1, default 0.8.
    #[id = "inst.gain"]
    pub inst_gain: FloatParam,
    /// `inst.glide` — "Glide", Int (step 1), ms, 0…2000, default 0.
    #[id = "inst.glide"]
    pub inst_glide: IntParam,
    /// `inst.keytrack` — "Keytrack", Float, 0…1, default 1.
    #[id = "inst.keytrack"]
    pub inst_keytrack: FloatParam,
    /// `inst.deflection` — "Deflection", Float, 0…2, default 1.
    #[id = "inst.deflection"]
    pub inst_deflection: FloatParam,
    /// `motion.preset` — "Motion", stepped Int, 0…13 = [`owb_params::table::MOTION_PRESETS`]
    /// (`[0] = "off"` is the default).
    #[id = "motion.preset"]
    pub motion_preset: IntParam,
    /// `cam.mode` — "Camera mode", stepped Int, 0…1 = [`owb_params::table::CAM_MODES`]
    /// (`[0] = "ortho"` is the default).
    #[id = "cam.mode"]
    pub cam_mode: IntParam,
    /// `inst.pitch_mode` — "Pitch mode", stepped Int, 0…1 =
    /// [`owb_params::table::PITCH_MODES`] (`[0] = "free"` is the default).
    #[id = "inst.pitch_mode"]
    pub inst_pitch_mode: IntParam,
    /// `warp.axis` — "Warp axis", stepped Int, 0…2 = [`owb_params::table::WARP_AXES`]
    /// (`[0] = "x"` is the default).
    #[id = "warp.axis"]
    pub warp_axis: IntParam,
    /// `warp.kind` — "Warp shape", stepped Int, 0…3 = [`owb_params::table::WARP_KINDS`]
    /// (`[0] = "bend"` is the default).
    #[id = "warp.kind"]
    pub warp_kind: IntParam,
    /// `scan.order` — "Order", stepped Int, 0…1 = [`owb_params::table::SCAN_ORDERS`]
    /// (`[0] = "solve"` is the default).
    #[id = "scan.order"]
    pub scan_order: IntParam,
    /// `scan.budget` — "Budget", stepped Int, 0…2 = [`owb_params::table::SCAN_BUDGETS`]
    /// (`[0] = "length"` is the default).
    #[id = "scan.budget"]
    pub scan_budget: IntParam,
}

/// Index of `"free"` in `owb_params::table::PITCH_MODES` (the D1 default).
const PITCH_MODE_FREE_STEP: i32 = 0;
/// Index of `"frame_locked"` in `owb_params::table::PITCH_MODES`.
const PITCH_MODE_FRAME_LOCKED_STEP: i32 = 1;

/// `inst.pitch_mode` step index → D1 `sync_to_display`.
///
/// The registry's [`owb_params::table::PITCH_MODES`] labels are exactly
/// `["free", "frame_locked"]` (two steps, default index 0):
///
/// - `0 = "free"` → `false` (free rate, the D1 default);
/// - `1 = "frame_locked"` → `true` (frame-locked "sync to display").
///
/// Any out-of-range step falls back to the free-rate default.
pub fn pitch_mode_syncs_to_display(step: i32) -> bool {
    match step {
        PITCH_MODE_FRAME_LOCKED_STEP => true,
        PITCH_MODE_FREE_STEP => false,
        _ => false,
    }
}

/// Clamp a host parameter value into `[min, max]`, falling back to `fallback` when
/// non-finite so `process` never sees a NaN.
fn finite_clamped(value: f64, min: f64, max: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        fallback
    }
}

impl InstrumentParams {
    /// `inst.gain` as a linear output amplitude multiplier.
    ///
    /// The registry spec is unit `""` (unitless), range `0..=1`, default `0.8` — so the
    /// host value *is* the linear gain (no `10^(db/20)` conversion; it is not a dB value).
    pub fn gain_linear(&self) -> f64 {
        finite_clamped(self.inst_gain.value() as f64, 0.0, 1.0, 0.8)
    }

    /// `inst.glide` in milliseconds (registry unit `"ms"`, range `0..=2000`, default `0`).
    pub fn glide_ms(&self) -> f64 {
        let value = self.inst_glide.value() as f64;
        if value.is_finite() {
            value.max(0.0)
        } else {
            0.0
        }
    }

    /// `inst.keytrack` velocity → gain keytrack scale (range `0..=1`, default `1`).
    pub fn keytrack(&self) -> f64 {
        finite_clamped(self.inst_keytrack.value() as f64, 0.0, 1.0, 1.0)
    }

    /// `inst.deflection` deflection scale (range `0..=2`, default `1`).
    pub fn deflection_scale(&self) -> f64 {
        finite_clamped(self.inst_deflection.value() as f64, 0.0, 2.0, 1.0)
    }

    /// D1 `sync_to_display` switch from the `inst.pitch_mode` step index
    /// (`0 = "free"` → `false`, `1 = "frame_locked"` → `true`).
    pub fn sync_to_display(&self) -> bool {
        pitch_mode_syncs_to_display(self.inst_pitch_mode.value())
    }
}

impl Default for InstrumentParams {
    fn default() -> Self {
        Self {
            fit_margin: float_param("fit.margin"),
            xform_tx: float_param("xform.tx"),
            xform_ty: float_param("xform.ty"),
            xform_tz: float_param("xform.tz"),
            xform_rx: int_param("xform.rx"),
            xform_ry: int_param("xform.ry"),
            xform_rz: int_param("xform.rz"),
            xform_sx: float_param("xform.sx"),
            xform_sy: float_param("xform.sy"),
            xform_sz: float_param("xform.sz"),
            xform_sh_xy: float_param("xform.sh_xy"),
            xform_sh_xz: float_param("xform.sh_xz"),
            xform_sh_yz: float_param("xform.sh_yz"),
            warp_amount: float_param("warp.amount"),
            resample_max_step: float_param("resample.max_step"),
            hatch_spacing: float_param("hatch.spacing"),
            hatch_angle_deg: int_param("hatch.angle_deg"),
            select_group: int_param("select.group"),
            scan_samples: int_param("scan.samples"),
            scan_blank_samples: int_param("scan.blank_samples"),
            motion_amp: float_param("motion.amp"),
            motion_period_beats: float_param("motion.period_beats"),
            motion_phase: float_param("motion.phase"),
            motion_loop: int_param("motion.loop"),
            morph_t: float_param("morph.t"),
            cam_yaw: int_param("cam.yaw"),
            cam_pitch: int_param("cam.pitch"),
            cam_dist: float_param("cam.dist"),
            cam_fov: int_param("cam.fov"),
            cam_ortho_h: float_param("cam.ortho_h"),
            inst_gain: float_param("inst.gain"),
            inst_glide: int_param("inst.glide"),
            inst_keytrack: float_param("inst.keytrack"),
            inst_deflection: float_param("inst.deflection"),
            motion_preset: int_param("motion.preset"),
            cam_mode: int_param("cam.mode"),
            inst_pitch_mode: int_param("inst.pitch_mode"),
            warp_axis: int_param("warp.axis"),
            warp_kind: int_param("warp.kind"),
            scan_order: int_param("scan.order"),
            scan_budget: int_param("scan.budget"),
        }
    }
}
