//! The module registry and the built-in module wrappers (architecture §5 catalogue).
//!
//! Every module here is a thin, total wrapper around an implemented op — the graph layer
//! reimplements nothing. Params arrive resolved and clamped (see [`ParamSpec::resolve`]),
//! so a module can index its parameter list blindly; unusable input yields
//! [`Value::empty`] instead of a panic.
//!
//! | kind | ports | output | params |
//! |---|---|---|---|
//! | `text` | — | Geo | `height` |
//! | `fit` | Geo `geo` | Geo | `margin` |
//! | `transform` | Geo `geo` | Geo | `tx`, `ty`, `rot_deg`, `sx`, `sy`, `tz`, `rx`, `ry`, `sz`, `sh_xy`, `sh_xz`, `sh_yz` |
//! | `project` | Geo `geo` | Geo | `mode`, `ortho_h`, `fov`, `yaw`, `pitch`, `dist`, `target_x`, `target_y`, `target_z`, `use_raw`, `eye_x`, `eye_y`, `eye_z`, `up_x`, `up_y`, `up_z` |
//! | `resample` | Geo `geo` | Geo | `max_step` |
//! | `merge` | Geo `a`, Geo `b` | Geo | — |
//! | `morph` | Geo `a`, Geo `b` | Geo | `t`, `mode` |
//! | `scan` | Geo `geo` | Frame | `n`, `order`, `allocation`, `blanking`, `blank_samples` |
//! | `import-svg` / `-dxf` / `-gcode` / `-mesh` / `-raster` / `-csv` | — | Geo | — |
//! | `import-parametric` | — | Geo | — (`text` holds the curve spec) |
//! | `warp-bend` | Geo `geo` | Geo | `amount`, `axis` |
//! | `warp-twist` | Geo `geo` | Geo | `amount`, `axis` |
//! | `warp-taper` | Geo `geo` | Geo | `amount`, `axis` |
//! | `warp-spherize` | Geo `geo` | Geo | `amount` |
//! | `hatch` | Geo `geo` | Geo | `spacing`, `angle_deg` |
//! | `select-group` | Geo `geo` | Geo | `group` |
//! | `reflect` | Geo `geo` | Geo | — |
//!
//! The import nodes carry the file path on [`Node::text`] and read it **once, at
//! construction**: `eval` never touches the filesystem, so a missing or broken file costs
//! an empty `Geo` (see [`ImportModule::last_error`]) instead of a panic or a per-frame read.
//!
//! `import-parametric` is the same shape but path-free: the file *is* a curve, so the spec
//! travels on `Node::text` (`lissajous a=2 b=3 phase=0 n=720`) and is parsed once, at
//! construction, with the grammar documented in `owb_import::parametric::from_spec` and
//! `docs/contracts.md`. A malformed spec is a stored message plus an empty `Geo`
//! (see [`ParametricModule::last_error`]), never a panic.

use std::fs;

use owb_core::geo::{Geo, StrokeId};
use owb_geom::fit::fit;
use owb_geom::hatch::hatch;
use owb_geom::morph::{MorphMode, MorphPlan};
use owb_geom::project::{project, Camera};
use owb_geom::resample::arc_length;
use owb_geom::select::by_group;
use owb_geom::transform::{apply, mul, rotate_axis, scale, shear, translate};
use owb_geom::warp::{bend, spherize, taper, twist, Axis};
use owb_import::text::hershey;
use owb_import::{importer_for, ImportOptions};
use owb_params::ParamClass;
use owb_scan::{scan_plan, scan_with_plan, Allocation, Blanking, OrderMode, ScanParams, ScanPlan};

use crate::graph::{Graph, Node};
use crate::{fnv_u64, FrameCtx, Module, ParamSpec, PortSpec, PortType, Value, FNV_OFFSET};

// --------------------------------------------------------------------- registry

/// Builds a module instance for one node (the node carries the string channel and the
/// kind). A plain `fn` pointer, so the registry itself stays trivially cloneable-free.
pub type Factory = fn(&Node) -> Box<dyn Module>;

/// What a module looks like from the outside: enough for a UI to draw the node and for
/// `compile` to check a graph without instantiating anything it keeps.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleDesc {
    pub kind: String,
    pub ports: Vec<PortSpec>,
    pub params: Vec<ParamSpec>,
    pub output: PortType,
    pub frame_dependent: bool,
}

/// Kind -> factory map. Built-in catalogue by default; [`Registry::empty`] for a host that
/// wants to opt in to each module.
#[derive(Clone)]
pub struct Registry {
    factories: Vec<(&'static str, Factory)>,
}

impl Default for Registry {
    /// The built-in v1 catalogue.
    fn default() -> Self {
        Self::builtin()
    }
}

impl Registry {
    /// No modules at all.
    pub fn empty() -> Self {
        Self {
            factories: Vec::new(),
        }
    }

    /// The v1 catalogue: `text`, `fit`, `transform`, `project`, `resample`, `merge`,
    /// `morph`, `scan`, the seven `import-*` readers, the four `warp-*` ops, `hatch`,
    /// `select-group` and `reflect`.
    pub fn builtin() -> Self {
        let mut registry = Self::empty();
        registry.register("text", |node| Box::new(TextModule::new(node.text.clone())));
        registry.register("fit", |_node| Box::new(FitModule));
        registry.register("transform", |_node| Box::new(TransformModule));
        // The camera: the last pre-scan step of the 3D signal stack (§4.2).
        registry.register("project", |_node| Box::new(ProjectModule));
        registry.register("resample", |_node| Box::new(ResampleModule));
        registry.register("merge", |_node| Box::new(MergeModule));
        registry.register("morph", |_node| Box::new(MorphModule::new()));
        registry.register("scan", |_node| Box::new(ScanModule::default()));
        // Importers: the path travels on the node's text channel, like `text`'s string.
        registry.register("import-svg", |node| {
            Box::new(ImportModule::new("import-svg", node.text.clone()))
        });
        registry.register("import-dxf", |node| {
            Box::new(ImportModule::new("import-dxf", node.text.clone()))
        });
        registry.register("import-gcode", |node| {
            Box::new(ImportModule::new("import-gcode", node.text.clone()))
        });
        registry.register("import-mesh", |node| {
            Box::new(ImportModule::new("import-mesh", node.text.clone()))
        });
        registry.register("import-raster", |node| {
            Box::new(ImportModule::new("import-raster", node.text.clone()))
        });
        registry.register("import-csv", |node| {
            Box::new(ImportModule::new("import-csv", node.text.clone()))
        });
        // Path-free importer: the curve spec is the node text (see `ParametricModule`).
        registry.register("import-parametric", |node| {
            Box::new(ParametricModule::new(node.text.clone()))
        });
        registry.register("warp-bend", |_node| Box::new(WarpBendModule));
        registry.register("warp-twist", |_node| Box::new(WarpTwistModule));
        registry.register("warp-taper", |_node| Box::new(WarpTaperModule));
        registry.register("warp-spherize", |_node| Box::new(WarpSpherizeModule));
        registry.register("hatch", |_node| Box::new(HatchModule));
        registry.register("select-group", |_node| Box::new(SelectGroupModule));
        registry.register("reflect", |_node| Box::new(ReflectModule));
        registry
    }

    /// Add (or replace — the last registration wins, so a host can override a built-in).
    pub fn register(&mut self, kind: &'static str, factory: Factory) {
        if let Some(slot) = self.factories.iter_mut().find(|(k, _)| *k == kind) {
            slot.1 = factory;
        } else {
            self.factories.push((kind, factory));
        }
    }

    /// Registered kinds, in registration order (deterministic).
    pub fn kinds(&self) -> Vec<&'static str> {
        self.factories.iter().map(|(kind, _)| *kind).collect()
    }

    /// Instantiate the module for `node`, or `None` when its kind is not registered.
    pub fn build(&self, node: &Node) -> Option<Box<dyn Module>> {
        self.factories
            .iter()
            .find(|(kind, _)| *kind == node.kind)
            .map(|(_, factory)| factory(node))
    }

    /// Shape of a kind, probed with a parameter-less node.
    pub fn describe(&self, kind: &str) -> Option<ModuleDesc> {
        let (kind, factory) = self.factories.iter().find(|(k, _)| *k == kind)?;
        let module = factory(&Node::new("", *kind));
        Some(ModuleDesc {
            kind: (*kind).to_string(),
            ports: module.ports().to_vec(),
            params: module.params().to_vec(),
            output: module.output_type(),
            frame_dependent: module.frame_dependent(),
        })
    }
}

/// `params[i]`, or the spec default when the node lists fewer params. Never panics.
fn param(specs: &[ParamSpec], params: &[f64], i: usize) -> f64 {
    params
        .get(i)
        .copied()
        .unwrap_or_else(|| specs.get(i).map_or(0.0, |spec| spec.default))
}

// ------------------------------------------------- registry id mapping

/// The `owb-params` registry id of every module parameter that has one: `(kind, param,
/// registry id)`.
///
/// A module's parameter names are positional and local to its kind (`scan.n`,
/// `transform.rot_deg`), while the registry's ids are global (`scan.samples`, `xform.rz`):
/// this table is the one place the two names are tied together, so a module parameter
/// cannot exist without a registry entry and the pair cannot drift apart silently — the
/// `modules_every_param_matches_its_registry_entry` test walks every built-in kind's
/// params through it and fails with `kind.param` when a row is missing or the numbers or
/// class disagree. Kinds with no parameters (`merge`, `reflect`, the `import-*` readers)
/// need no entries.
///
/// The `project` node's raw view vectors (`target_*`, `use_raw`, `eye_*`, `up_*`) are
/// node/Advanced only (D16: raw `eye`/`target`/`up` live in the graph node, never in the
/// registry), so they have no row here — the parity test names them in its documented
/// node-only skip list, which also has to stay complete.
pub static PARAM_REGISTRY_IDS: &[(&str, &str, &str)] = &[
    ("text", "height", "source.height"),
    ("fit", "margin", "fit.margin"),
    ("transform", "tx", "xform.tx"),
    ("transform", "ty", "xform.ty"),
    ("transform", "rot_deg", "xform.rz"),
    ("transform", "sx", "xform.sx"),
    ("transform", "sy", "xform.sy"),
    ("transform", "tz", "xform.tz"),
    ("transform", "rx", "xform.rx"),
    ("transform", "ry", "xform.ry"),
    ("transform", "sz", "xform.sz"),
    ("transform", "sh_xy", "xform.sh_xy"),
    ("transform", "sh_xz", "xform.sh_xz"),
    ("transform", "sh_yz", "xform.sh_yz"),
    // The camera: the orbit half of §4.2's registry row (`cam.*`). The raw view vectors
    // below `dist` in the node carry no id (see the table's doc).
    ("project", "mode", "cam.mode"),
    ("project", "ortho_h", "cam.ortho_h"),
    ("project", "fov", "cam.fov"),
    ("project", "yaw", "cam.yaw"),
    ("project", "pitch", "cam.pitch"),
    ("project", "dist", "cam.dist"),
    ("resample", "max_step", "resample.max_step"),
    ("morph", "t", "morph.t"),
    ("morph", "mode", "morph.mode"),
    ("scan", "n", "scan.samples"),
    ("scan", "order", "scan.order"),
    ("scan", "allocation", "scan.budget"),
    ("scan", "blanking", "scan.blanking"),
    ("scan", "blank_samples", "scan.blank_samples"),
    ("warp-bend", "amount", "warp.amount"),
    ("warp-bend", "axis", "warp.axis"),
    ("warp-twist", "amount", "warp.amount"),
    ("warp-twist", "axis", "warp.axis"),
    ("warp-taper", "amount", "warp.amount"),
    ("warp-taper", "axis", "warp.axis"),
    ("warp-spherize", "amount", "warp.amount"),
    ("hatch", "spacing", "hatch.spacing"),
    ("hatch", "angle_deg", "hatch.angle_deg"),
    ("select-group", "group", "select.group"),
];

/// The `owb-params` registry id `kind`'s parameter `param` maps to, from
/// [`PARAM_REGISTRY_IDS`]; `None` when the pair has no row (the parity test's failure).
pub fn registry_id(kind: &str, param: &str) -> Option<&'static str> {
    PARAM_REGISTRY_IDS
        .iter()
        .find(|(k, p, _)| *k == kind && *p == param)
        .map(|(_, _, id)| *id)
}

// ------------------------------------------------------------------------- text

// `height` -> `source.height` (the source content is Scene state, §4.1).
static TEXT_PARAMS: [ParamSpec; 1] = [ParamSpec::new(
    "height",
    0.01,
    64.0,
    1.0,
    ParamClass::Signal,
)];

/// Hershey single-stroke text -> Geo. The string lives on the node (see the crate docs).
pub struct TextModule {
    text: String,
}

impl TextModule {
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }
}

impl Module for TextModule {
    fn name(&self) -> &str {
        "text"
    }

    fn ports(&self) -> &[PortSpec] {
        &[]
    }

    fn params(&self) -> &[ParamSpec] {
        &TEXT_PARAMS
    }

    fn eval(&mut self, _ctx: &FrameCtx, _inputs: &[Value], params: &[f64]) -> Vec<Value> {
        let opts = ImportOptions {
            height: param(&TEXT_PARAMS, params, 0),
            ..ImportOptions::default()
        };
        // The height is clamped by `ParamSpec::resolve`, so this cannot fail; if it ever
        // does, empty geometry keeps the graph total.
        let geo = hershey(&self.text, &opts).unwrap_or_else(|_| Geo::new());
        vec![Value::Geo(geo)]
    }
}

// -------------------------------------------------------------------------- fit

static FIT_PORTS: [PortSpec; 1] = [PortSpec::new("geo", PortType::Geo)];
static FIT_PARAMS: [ParamSpec; 1] = [ParamSpec::new("margin", 0.0, 0.5, 0.08, ParamClass::Signal)];

/// `geom::fit` — normalise into the scope frame `[-1, 1]²`.
pub struct FitModule;

impl Module for FitModule {
    fn name(&self) -> &str {
        "fit"
    }

    fn ports(&self) -> &[PortSpec] {
        &FIT_PORTS
    }

    fn params(&self) -> &[ParamSpec] {
        &FIT_PARAMS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], params: &[f64]) -> Vec<Value> {
        let margin = param(&FIT_PARAMS, params, 0);
        match inputs.first().and_then(Value::as_geo) {
            Some(geo) => vec![Value::Geo(fit(geo, margin))],
            None => vec![Value::Geo(Geo::new())],
        }
    }
}

// -------------------------------------------------------------------- transform

static TRANSFORM_PORTS: [PortSpec; 1] = [PortSpec::new("geo", PortType::Geo)];
// The module-local names predate the registry: `tx` -> `xform.tx`, `ty` -> `xform.ty`,
// `rot_deg` -> `xform.rz` (`PARAM_REGISTRY_IDS` carries the mapping). The first five keep
// their legacy 2D indices; S2b-01 appends the 3D set after them, so an old five-parameter
// node resolves the remaining seven from these defaults and keeps rendering byte-identically.
static TRANSFORM_PARAMS: [ParamSpec; 12] = [
    ParamSpec::new("tx", -8.0, 8.0, 0.0, ParamClass::Signal),
    ParamSpec::new("ty", -8.0, 8.0, 0.0, ParamClass::Signal),
    ParamSpec::new("rot_deg", -3600.0, 3600.0, 0.0, ParamClass::Signal),
    // Signed scale (D22): a negative `sx` mirrors about the model's y axis and animating
    // through 0 is the honest edge-on collapse. The registry `xform.sx/sy/sz` agree.
    ParamSpec::new("sx", -8.0, 8.0, 1.0, ParamClass::Signal),
    ParamSpec::new("sy", -8.0, 8.0, 1.0, ParamClass::Signal),
    ParamSpec::new("tz", -8.0, 8.0, 0.0, ParamClass::Signal),
    ParamSpec::new("rx", -3600.0, 3600.0, 0.0, ParamClass::Signal),
    ParamSpec::new("ry", -3600.0, 3600.0, 0.0, ParamClass::Signal),
    ParamSpec::new("sz", -8.0, 8.0, 1.0, ParamClass::Signal),
    ParamSpec::new("sh_xy", -4.0, 4.0, 0.0, ParamClass::Signal),
    ParamSpec::new("sh_xz", -4.0, 4.0, 0.0, ParamClass::Signal),
    ParamSpec::new("sh_yz", -4.0, 4.0, 0.0, ParamClass::Signal),
];

/// `geom::transform::apply` with the 3D stack `T · Rz · Ry · Rx · Sh · S`
/// (column-vector convention, `geom::transform`).
///
/// `Sh` shears xy/xz/yz, `S` scales per axis (signed = mirror) and the Euler rotation is
/// X first, then Y, then Z, all in degrees. A node carrying only the legacy five params
/// resolves `tz = 0`, `rx = ry = 0`, `sz = 1`, zero shears: every extra factor is the exact
/// identity, so its matrix is the old 2D `T · Rz · S` bit for bit (golden test).
pub struct TransformModule;

impl Module for TransformModule {
    fn name(&self) -> &str {
        "transform"
    }

    fn ports(&self) -> &[PortSpec] {
        &TRANSFORM_PORTS
    }

    fn params(&self) -> &[ParamSpec] {
        &TRANSFORM_PARAMS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], params: &[f64]) -> Vec<Value> {
        let tx = param(&TRANSFORM_PARAMS, params, 0);
        let ty = param(&TRANSFORM_PARAMS, params, 1);
        let rot = param(&TRANSFORM_PARAMS, params, 2);
        let sx = param(&TRANSFORM_PARAMS, params, 3);
        let sy = param(&TRANSFORM_PARAMS, params, 4);
        let tz = param(&TRANSFORM_PARAMS, params, 5);
        let rx = param(&TRANSFORM_PARAMS, params, 6);
        let ry = param(&TRANSFORM_PARAMS, params, 7);
        let sz = param(&TRANSFORM_PARAMS, params, 8);
        let sh_xy = param(&TRANSFORM_PARAMS, params, 9);
        let sh_xz = param(&TRANSFORM_PARAMS, params, 10);
        let sh_yz = param(&TRANSFORM_PARAMS, params, 11);

        // T · Rz · Ry · Rx · Sh · S: points scale, shear, rotate about X, then Y, then Z,
        // then translate. At the 3D defaults the extra factors are the exact identity.
        let linear = mul(
            &mul(
                &mul(
                    &rotate_axis([0.0, 0.0, 1.0], rot.to_radians()),
                    &rotate_axis([0.0, 1.0, 0.0], ry.to_radians()),
                ),
                &rotate_axis([1.0, 0.0, 0.0], rx.to_radians()),
            ),
            &mul(&shear(sh_xy, sh_xz, sh_yz), &scale([sx, sy, sz])),
        );
        let m = mul(&translate([tx, ty, tz]), &linear);
        match inputs.first().and_then(Value::as_geo) {
            Some(geo) => vec![Value::Geo(apply(geo, &m))],
            None => vec![Value::Geo(Geo::new())],
        }
    }
}

// ---------------------------------------------------------------------- project

static PROJECT_PORTS: [PortSpec; 1] = [PortSpec::new("geo", PortType::Geo)];

/// The camera (`docs/live-design.md` §4.2). The first six rows are the registry's orbit
/// row (`cam.mode/ortho_h/fov/yaw/pitch/dist`) — the numbers the Rack and host automation
/// write — and the rest are node/Advanced only: D16 keeps raw `eye`/`target`/`up` in the
/// graph node, so they carry no registry id (the parity test skips them by name).
static PROJECT_PARAMS: [ParamSpec; 16] = [
    // 0 => ortho, 1 => persp. `mode` -> `cam.mode` (a stepped registry entry).
    ParamSpec::new("mode", 0.0, 1.0, 0.0, ParamClass::Signal),
    // View half-height, orthographic; 1 is the identity view. -> `cam.ortho_h`.
    ParamSpec::new("ortho_h", 0.01, 8.0, 1.0, ParamClass::Signal),
    // Vertical field of view, degrees (perspective only). -> `cam.fov`.
    ParamSpec::new("fov", 5.0, 150.0, 50.0, ParamClass::Signal),
    // Orbit angles, degrees; ±89 on pitch keeps `up` off the view direction. -> `cam.yaw`.
    ParamSpec::new("yaw", -360.0, 360.0, 0.0, ParamClass::Signal),
    // -> `cam.pitch`.
    ParamSpec::new("pitch", -89.0, 89.0, 0.0, ParamClass::Signal),
    // Orbit radius; 5 with yaw = pitch = 0 is `Camera::ortho_default`'s eye. -> `cam.dist`.
    ParamSpec::new("dist", 0.01, 100.0, 5.0, ParamClass::Signal),
    // The orbit centre (fit-space units); the raw view's target too. Node-only.
    ParamSpec::new("target_x", -100.0, 100.0, 0.0, ParamClass::Signal),
    ParamSpec::new("target_y", -100.0, 100.0, 0.0, ParamClass::Signal),
    ParamSpec::new("target_z", -100.0, 100.0, 0.0, ParamClass::Signal),
    // 1 => take `eye_*` / `up_*` verbatim (the Advanced block), 0 => orbit. Node-only.
    ParamSpec::new("use_raw", 0.0, 1.0, 0.0, ParamClass::Signal),
    // The raw view vector; defaults are the identity view's eye, `[0, 0, 5]`. Node-only.
    ParamSpec::new("eye_x", -100.0, 100.0, 0.0, ParamClass::Signal),
    ParamSpec::new("eye_y", -100.0, 100.0, 0.0, ParamClass::Signal),
    ParamSpec::new("eye_z", -100.0, 100.0, 5.0, ParamClass::Signal),
    // The raw up vector (`[0, 1, 0]`: +y, as `Camera::ortho_default`). Node-only.
    ParamSpec::new("up_x", -1.0, 1.0, 0.0, ParamClass::Signal),
    ParamSpec::new("up_y", -1.0, 1.0, 1.0, ParamClass::Signal),
    ParamSpec::new("up_z", -1.0, 1.0, 0.0, ParamClass::Signal),
];

/// The eye an orbit camera puts at `(target, yaw, pitch, dist)`:
///
/// ```text
/// eye = target + dist · [sin(yaw)·cos(pitch), sin(pitch), cos(yaw)·cos(pitch)]
/// ```
///
/// with the angles in degrees — the §4.2 orbit the registry's `cam.yaw/pitch/dist` drive.
/// At `yaw = pitch = 0`, `dist = 5` and a zero target this is exactly
/// [`Camera::ortho_default`]'s eye `[0, 0, 5]` bit for bit (`sin 0 = 0`, `cos 0 = 1`), so
/// the node's defaults render the identity view. Public because a host's Advanced block
/// shows the eye the orbit resolves to.
pub fn orbit_eye(target: [f64; 3], yaw_deg: f64, pitch_deg: f64, dist: f64) -> [f64; 3] {
    let yaw = yaw_deg.to_radians();
    let pitch = pitch_deg.to_radians();
    let cos_pitch = pitch.cos();
    let dir = [yaw.sin() * cos_pitch, pitch.sin(), yaw.cos() * cos_pitch];
    [
        target[0] + dist * dir[0],
        target[1] + dist * dir[1],
        target[2] + dist * dir[2],
    ]
}

/// The [`Camera`] a node's resolved params describe: orbit (`yaw`/`pitch`/`dist` about
/// `target`) unless `use_raw = 1`, which takes `eye_*` / `up_*` verbatim.
///
/// `mode < 0.5` (rounded) is orthographic — `cam.mode` index 0 is `ortho`, the identity
/// default. `fov` only matters in perspective mode, and `ortho_h` only in orthographic, so
/// a node can carry both without either disturbing the other view.
pub fn camera_for(params: &[f64]) -> Camera {
    let target = [
        param(&PROJECT_PARAMS, params, 6),
        param(&PROJECT_PARAMS, params, 7),
        param(&PROJECT_PARAMS, params, 8),
    ];
    let (eye, up) = if param(&PROJECT_PARAMS, params, 9).round() >= 1.0 {
        (
            [
                param(&PROJECT_PARAMS, params, 10),
                param(&PROJECT_PARAMS, params, 11),
                param(&PROJECT_PARAMS, params, 12),
            ],
            [
                param(&PROJECT_PARAMS, params, 13),
                param(&PROJECT_PARAMS, params, 14),
                param(&PROJECT_PARAMS, params, 15),
            ],
        )
    } else {
        (
            orbit_eye(
                target,
                param(&PROJECT_PARAMS, params, 3),
                param(&PROJECT_PARAMS, params, 4),
                param(&PROJECT_PARAMS, params, 5),
            ),
            [0.0, 1.0, 0.0],
        )
    };
    Camera {
        eye,
        target,
        up,
        fov_deg: param(&PROJECT_PARAMS, params, 2),
        half_height: param(&PROJECT_PARAMS, params, 1),
        ortho: param(&PROJECT_PARAMS, params, 0).round() < 1.0,
    }
}

/// `geom::project::project` — the camera, the last step before the scan (§4.2).
///
/// Output lands on the XY plane (`z = 0`); the near plane drops points whose view-space
/// `Z <= 1e-6` (at or behind the eye), so a dropped point is an absent sample, never a
/// clip — the surviving points keep their order (the rule is `geom::project`'s). Every
/// parameter is signal class: the camera is pre-scan geometry, so it changes the audio.
///
/// The identity view (`mode = ortho`, `ortho_h = 1`, the remaining defaults) leaves a flat
/// `z = 0` drawing **bit-identical** to the same graph without this node: the view basis is
/// `r = +x`, `u = +y`, the scale is exactly 1, and `x * 1.0 == x`. Only `version` moves
/// (one bump, like every op). A 3D drawing is flattened onto `z = 0` even by the identity
/// view — that is the projection's job, not a deviation.
pub struct ProjectModule;

impl Module for ProjectModule {
    fn name(&self) -> &str {
        "project"
    }

    fn ports(&self) -> &[PortSpec] {
        &PROJECT_PORTS
    }

    fn params(&self) -> &[ParamSpec] {
        &PROJECT_PARAMS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], params: &[f64]) -> Vec<Value> {
        let Some(geo) = geo_in(inputs) else {
            return vec![Value::Geo(Geo::new())];
        };
        // A degenerate camera (NaN vector, eye == target, `up` on the view axis, a zero
        // half-height) yields `geom::project`'s empty geometry — total, never a panic.
        vec![Value::Geo(project(geo, &camera_for(params)))]
    }
}

// --------------------------------------------------------------------- resample

static RESAMPLE_PORTS: [PortSpec; 1] = [PortSpec::new("geo", PortType::Geo)];
static RESAMPLE_PARAMS: [ParamSpec; 1] = [ParamSpec::new(
    "max_step",
    1e-4,
    8.0,
    0.01,
    ParamClass::Signal,
)];

/// `geom::resample::arc_length` — uniform spacing = constant beam speed.
pub struct ResampleModule;

impl Module for ResampleModule {
    fn name(&self) -> &str {
        "resample"
    }

    fn ports(&self) -> &[PortSpec] {
        &RESAMPLE_PORTS
    }

    fn params(&self) -> &[ParamSpec] {
        &RESAMPLE_PARAMS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], params: &[f64]) -> Vec<Value> {
        let max_step = param(&RESAMPLE_PARAMS, params, 0);
        match inputs.first().and_then(Value::as_geo) {
            Some(geo) => vec![Value::Geo(arc_length(geo, max_step))],
            None => vec![Value::Geo(Geo::new())],
        }
    }
}

// ------------------------------------------------------------------------ merge

static MERGE_PORTS: [PortSpec; 2] = [
    PortSpec::new("a", PortType::Geo),
    PortSpec::new("b", PortType::Geo),
];

/// Merge two stroke sets into one (architecture §5: composite nodes merge, then the
/// scanner orders and allocates one shared budget). Stroke ids of `b` are offset past
/// `a`'s so ids stay unique inside the result.
pub struct MergeModule;

impl Module for MergeModule {
    fn name(&self) -> &str {
        "merge"
    }

    fn ports(&self) -> &[PortSpec] {
        &MERGE_PORTS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], _params: &[f64]) -> Vec<Value> {
        let a = inputs.first().and_then(Value::as_geo);
        let b = inputs.get(1).and_then(Value::as_geo);
        match (a, b) {
            (Some(a), Some(b)) => vec![Value::Geo(merge_geo(a, b))],
            (Some(a), None) => vec![Value::Geo(a.clone())],
            (None, Some(b)) => vec![Value::Geo(b.clone())],
            (None, None) => vec![Value::Geo(Geo::new())],
        }
    }
}

/// Append `b`'s strokes to `a`, renumbering `b`'s ids; bumps the version once.
fn merge_geo(a: &Geo, b: &Geo) -> Geo {
    let mut out = a.clone();
    let base = out.next_id().0;
    out.strokes.reserve(b.strokes.len());
    for stroke in &b.strokes {
        let mut stroke = stroke.clone();
        stroke.id = StrokeId(base.saturating_add(stroke.id.0));
        out.strokes.push(stroke);
    }
    out.bump();
    out
}

// ------------------------------------------------------------------------ morph

static MORPH_PORTS: [PortSpec; 2] = [
    PortSpec::new("a", PortType::Geo),
    PortSpec::new("b", PortType::Geo),
];
static MORPH_PARAMS: [ParamSpec; 2] = [
    // `t` -> `morph.t`: the registry default is 0 (§4.3, "no morph"); this node still
    // defaults to 0.5 until S2b-06 (a documented parity exception).
    ParamSpec::new("t", 0.0, 1.0, 0.5, ParamClass::Signal),
    // 0 pair, 1 auto, 2 single — the discretes are documented here, not in the UI.
    // `mode` -> `morph.mode` (stepped in the registry; the numbers still agree).
    ParamSpec::new("mode", 0.0, 2.0, 1.0, ParamClass::Signal),
];

/// `geom::morph` — the correspondence plan is built once and reused while both inputs
/// keep their signature (architecture §9.3: the plan is tied to both input versions).
pub struct MorphModule {
    cache: Option<CachedMorph>,
}

struct CachedMorph {
    a: u64,
    b: u64,
    mode: MorphMode,
    plan: MorphPlan,
}

impl MorphModule {
    pub fn new() -> Self {
        Self { cache: None }
    }
}

impl Default for MorphModule {
    fn default() -> Self {
        Self::new()
    }
}

impl Module for MorphModule {
    fn name(&self) -> &str {
        "morph"
    }

    fn ports(&self) -> &[PortSpec] {
        &MORPH_PORTS
    }

    fn params(&self) -> &[ParamSpec] {
        &MORPH_PARAMS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], params: &[f64]) -> Vec<Value> {
        let t = param(&MORPH_PARAMS, params, 0);
        let mode = match param(&MORPH_PARAMS, params, 1).round() as i64 {
            0 => MorphMode::Pair,
            2 => MorphMode::Single,
            _ => MorphMode::Auto,
        };
        let (Some(a), Some(b)) = (
            inputs.first().and_then(Value::as_geo),
            inputs.get(1).and_then(Value::as_geo),
        ) else {
            return vec![Value::Geo(Geo::new())];
        };

        let (a_sig, b_sig) = (geo_sig(a), geo_sig(b));
        let stale = match &self.cache {
            Some(cache) => cache.a != a_sig || cache.b != b_sig || cache.mode != mode,
            None => true,
        };
        if stale {
            self.cache = Some(CachedMorph {
                a: a_sig,
                b: b_sig,
                mode,
                plan: MorphPlan::build(a, b, mode),
            });
        }
        match &self.cache {
            Some(cache) => vec![Value::Geo(cache.plan.eval(t))],
            None => vec![Value::Geo(Geo::new())],
        }
    }
}

/// Fingerprint of a geometry's **content**: the version, the stroke count, and every
/// stroke's id, group, weight, closed flag and every point.
///
/// Hashing the whole point set is deliberate (issue #18). `MorphPlan::eval` stamps
/// `a.version + 1` whatever `t` is, so the version cannot tell two frames of the same morph
/// apart, and sampling only the endpoints misses an edit that moves an interior vertex: a
/// morph downstream of an edited morph then saw "no change" and kept drawing the
/// correspondence plan it had built from the old input. The cost is O(points), which is
/// what rebuilding the plan this key guards would cost anyway.
fn geo_sig(geo: &Geo) -> u64 {
    let mut h = FNV_OFFSET;
    h = fnv_u64(h, geo.version);
    h = fnv_u64(h, geo.strokes.len() as u64);
    for stroke in &geo.strokes {
        h = fnv_u64(h, u64::from(stroke.id.0));
        h = fnv_u64(h, u64::from(stroke.group));
        h = fnv_u64(h, u64::from(stroke.closed));
        h = fnv_u64(h, u64::from(stroke.weight.to_bits()));
        h = fnv_u64(h, stroke.pts.len() as u64);
        for point in &stroke.pts {
            for value in point {
                h = fnv_u64(h, value.to_bits());
            }
        }
    }
    h
}

// ------------------------------------------------------------------------- scan

static SCAN_PORTS: [PortSpec; 1] = [PortSpec::new("geo", PortType::Geo)];
static SCAN_PARAMS: [ParamSpec; 5] = [
    // 0 => take the budget from the frame context (the normal case).
    // `n` -> `scan.samples`.
    ParamSpec::new("n", 0.0, 65_536.0, 0.0, ParamClass::Signal),
    // 0 solve (TSP), 1 preserve (import order).
    ParamSpec::new("order", 0.0, 1.0, 0.0, ParamClass::Signal),
    // 0 length, 1 time-weight, 2 uniform. `allocation` -> `scan.budget`.
    ParamSpec::new("allocation", 0.0, 2.0, 0.0, ParamClass::Signal),
    // 0 hard jump, 1 z-blank — display-only: Z is never written to the audio (§4.1).
    ParamSpec::new("blanking", 0.0, 1.0, 0.0, ParamClass::Screen),
    // Minimum samples per transition: above the floor the gap is sized by the jump
    // distance (`ScanPlan::gaps`, issue #38).
    ParamSpec::new("blank_samples", 0.0, 64.0, 2.0, ParamClass::Signal),
];

/// The per-frame sample ceiling a host that draws **one frame at a time** documents
/// (`docs/gui.md`: "samples (1..=8192)") — the workbench's preview, pause composite and
/// export are sized for this count, and the replay loop multiplies it by the frames it
/// rewinds.
///
/// The scan node's own parameter table ([`ScanModule::params`]) deliberately allows a
/// graph to pin `n` up to 65 536 so an offline pipeline (`owb run`, `owb project render`)
/// can scan a longer frame; the ceiling is therefore the host's to enforce, through
/// [`clamp_scan_samples`], rather than a second copy of the number kept next to the GUI's
/// frame budget (issue #74).
pub const GUI_MAX_SAMPLES: u32 = 8192;

/// Clamp every `scan` node's resolved `n` in `graph` to at most `max` samples, in place.
///
/// `ParamSpec::resolve` bounds a scan node's `n` at 65 536, but a host that composites one
/// frame at a time has a documented per-frame ceiling ([`GUI_MAX_SAMPLES`] for the
/// workbench); before this, a graph pinning `n = 65 536` made one frame scan eight times
/// the count the host documented (issue #74). Call it on the copy the host compiles,
/// before [`Graph::compile`], so the plan scans what the host promised the user.
///
/// Only an out-of-ceiling `n` is rewritten, so a graph already inside the bound keeps its
/// parameters — and its frame bytes — untouched: `0` stays "take the budget from the frame
/// context", and a resolved `n` of 1600 stays 1600. Returns how many nodes it clamped
/// (diagnostics; every graph the GUI ships clamps none).
pub fn clamp_scan_samples(graph: &mut Graph, max: u32) -> usize {
    // Same spec `ScanModule::eval` resolves through, so "resolved n" means one thing.
    let spec = SCAN_PARAMS[0];
    let ceiling = f64::from(max.max(1));
    let mut clamped = 0;
    for node in &mut graph.nodes {
        if node.kind != "scan" || spec.resolve(node.params.first().copied()) <= ceiling {
            continue;
        }
        if let Some(slot) = node.params.first_mut() {
            *slot = ceiling;
        } else {
            node.params.push(ceiling);
        }
        clamped += 1;
    }
    clamped
}

/// `scan::scan_frame` — the only frame-rate module: it reads the context (index, budget,
/// sample rate), so it is re-evaluated every frame.
///
/// The **plan** (visit order, gap, per-stroke counts) is not frame-dependent, so it is
/// memoised on the instance: the geometry content + the plan-relevant params are
/// fingerprinted per frame and the plan is rebuilt only when that fingerprint changes
/// (issue #50). Each compiled cue owns its module instances, so the entry lives as long as
/// the cue — a steady cue builds one plan and reuses it for every frame.
pub struct ScanModule {
    /// Last plan and the fingerprint it was built from.
    cache: Option<ScanCache>,
    /// Plans built since the module was created (tests / diagnostics).
    plan_builds: u64,
}

/// One memoised scan plan with the fingerprint that produced it.
struct ScanCache {
    sig: u64,
    plan: ScanPlan,
}

impl Default for ScanModule {
    fn default() -> Self {
        Self {
            cache: None,
            plan_builds: 0,
        }
    }
}

impl ScanModule {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many scan plans this instance has built (`0` before the first `eval`). A steady
    /// cue builds exactly one for its whole render.
    pub fn plan_builds(&self) -> u64 {
        self.plan_builds
    }

    /// The plan for `(geo, params)`: the cached one when the fingerprint matches,
    /// otherwise a fresh build.
    fn plan_for(&mut self, geo: &Geo, p: &ScanParams) -> &ScanPlan {
        let sig = scan_plan_sig(geo, p);
        if self.cache.as_ref().is_none_or(|cache| cache.sig != sig) {
            self.cache = Some(ScanCache {
                sig,
                plan: scan_plan(geo, p),
            });
            self.plan_builds += 1;
        }
        &self.cache.as_ref().expect("the cache was just filled").plan
    }
}

impl Module for ScanModule {
    fn name(&self) -> &str {
        "scan"
    }

    fn ports(&self) -> &[PortSpec] {
        &SCAN_PORTS
    }

    fn params(&self) -> &[ParamSpec] {
        &SCAN_PARAMS
    }

    fn output_type(&self) -> PortType {
        PortType::Frame
    }

    fn frame_dependent(&self) -> bool {
        true
    }

    fn eval(&mut self, ctx: &FrameCtx, inputs: &[Value], params: &[f64]) -> Vec<Value> {
        let n_raw = param(&SCAN_PARAMS, params, 0);
        let n = if n_raw >= 1.0 {
            (n_raw.round() as u32).max(1)
        } else {
            ctx.n
        };
        let scan_params = ScanParams {
            n,
            allocation: match param(&SCAN_PARAMS, params, 2).round() as i64 {
                1 => Allocation::TimeWeight,
                2 => Allocation::Uniform,
                _ => Allocation::Length,
            },
            order: match param(&SCAN_PARAMS, params, 1).round() as i64 {
                1 => OrderMode::Preserve,
                _ => OrderMode::Solve,
            },
            blank_samples: param(&SCAN_PARAMS, params, 4).round().max(0.0) as u32,
            blanking: match param(&SCAN_PARAMS, params, 3).round() as i64 {
                1 => Blanking::ZBlank,
                _ => Blanking::HardJump,
            },
            slew_limit: None,
            prefilter_hz: None,
            fs: ctx.fs,
        };
        let empty = Geo::new();
        let geo = inputs.first().and_then(Value::as_geo).unwrap_or(&empty);
        let plan = self.plan_for(geo, &scan_params);
        vec![Value::Frame(scan_with_plan(
            geo,
            &scan_params,
            plan,
            ctx.frame,
            0,
        ))]
    }
}

/// Fingerprint of everything [`owb_scan::scan_plan`] reads: the geometry's content and the
/// plan-relevant scan params.
///
/// The plan is the visit order + the budget split, so only `n`, `allocation`, `order` and
/// `blank_samples` can invalidate it. `fs`, `slew_limit`, `prefilter_hz` and `blanking` are
/// applied *after* the plan (they shape the emitted samples, never the layout), so they are
/// deliberately not hashed — changing one must not cost a rebuild (issue #50).
///
/// The geometry half is [`geo_sig`], a content hash (ids, groups, closed flags, weights,
/// every point's bits): never an address, so an independently built copy of the same
/// geometry is a hit. It hashes the version too, which is conservative — an operation that
/// bumps the version without moving a point rebuilds a plan it could have kept.
fn scan_plan_sig(geo: &Geo, p: &ScanParams) -> u64 {
    let mut h = geo_sig(geo);
    h = fnv_u64(h, u64::from(p.n));
    h = fnv_u64(
        h,
        match p.allocation {
            Allocation::Length => 0,
            Allocation::TimeWeight => 1,
            Allocation::Uniform => 2,
        },
    );
    h = fnv_u64(
        h,
        match p.order {
            OrderMode::Solve => 0,
            OrderMode::Preserve => 1,
        },
    );
    h = fnv_u64(h, u64::from(p.blank_samples));
    h
}

// -------------------------------------------------------------------- imports

/// Extensions each importer kind accepts, without the dot.
///
/// The mapping is per node kind on purpose: `import-mesh` covers the three mesh
/// containers `owb_import` understands, `import-gcode` also takes `.nc`, and the rest are
/// one extension each. A path whose extension is outside the kind's set is an error
/// (stored, never a panic) rather than a silent import through a different reader.
///
/// `import-parametric` never reads a path — its spec lives on [`Node::text`] — but `.param`
/// is the line its kind names: `owb convert` reads the same one-line spec out of a `.param`
/// file, so a path-shaped spec cannot be silently accepted and the table stays complete.
fn accepted_extensions(kind: &str) -> &'static [&'static str] {
    match kind {
        "import-svg" => &["svg"],
        "import-dxf" => &["dxf"],
        "import-gcode" => &["gcode", "nc"],
        "import-mesh" => &["stl", "obj", "glb"],
        "import-raster" => &["png", "jpg", "jpeg"],
        "import-csv" => &["csv"],
        "import-parametric" => &["param"],
        _ => &[],
    }
}

/// Whether `kind` is one of the file-reading importers.
///
/// Every `import-*` kind except `import-parametric`, whose "path" slot holds a curve spec
/// instead of a file. A host that resolves import paths against the document naming them
/// (issue #90) uses this to walk a graph and leave the path-free importer alone.
pub fn is_file_import_kind(kind: &str) -> bool {
    matches!(
        kind,
        "import-svg"
            | "import-dxf"
            | "import-gcode"
            | "import-mesh"
            | "import-raster"
            | "import-csv"
    )
}

/// `path` resolved against `base` when it is relative, otherwise unchanged.
///
/// A `.owb`/`.osc` stores its import paths as the author typed them — relative to the
/// document — while [`read_import`] opens them relative to the *process CWD* (issue #90).
/// A loader calls this with the document's directory before compiling, so a project plays
/// the same from any directory or launcher.
///
/// Absolute paths are returned as written, so an already-portable document is untouched.
/// An empty `base` (a document named in the current directory, `path.parent()` of
/// `"show.owb"`) and an empty `path` (the module's own error names it) also leave the path
/// alone. Windows drive-letter and UNC paths count as absolute on every platform, so a
/// document written on Windows is not mangled on Linux.
pub fn resolve_import_path(path: &str, base: &std::path::Path) -> String {
    if path.is_empty() || base.as_os_str().is_empty() || is_absolute_path(path) {
        return path.to_string();
    }
    base.join(path).to_string_lossy().into_owned()
}

/// Absolute as `std::path` means it, plus the Windows spellings it does not know on Unix,
/// plus a leading `/`: a root-relative path is not `is_absolute` on Windows (it needs a
/// prefix there), yet it must stay as written there too — the case list in the tests pins
/// `/opt/...` on every platform.
fn is_absolute_path(path: &str) -> bool {
    let windows = path.starts_with('/')
        || path.starts_with("\\\\")
        || path
            .as_bytes()
            .get(1)
            .is_some_and(|byte| *byte == b':' && path.as_bytes()[0].is_ascii_alphabetic());
    windows || std::path::Path::new(path).is_absolute()
}

/// The file an import node means, resolved against the document's directory `base`.
///
/// [`resolve_import_path`] answers "what does this path say"; this answers "which file is
/// it", and it is the one a loader wants (issue #90):
///
/// 1. The document-relative path, when that file exists — `assets/logo.svg` beside the
/// `.owb` that names it. This is the rule the issue asks for, and the portable one.
/// 2. Otherwise the longest *trailing* sub-path of the import path that exists beside the
/// document: `tests/data/showcase/assets/logo.svg` in a document that has moved next to
/// its `assets/` folder (a copy of the showcase project, a checkout of the same tree
/// somewhere else) still finds `assets/logo.svg`. A document authored against a project
/// root — which is what `tests/data/showcase/showcase.owb` does — keeps working from any
/// directory without the project being rewritten.
/// 3. Otherwise the document-relative path as written, so the import's own error names the
/// path the author meant instead of a guess.
///
/// Absolute paths (and an empty `base`, i.e. a document named in the current directory) are
/// returned as [`resolve_import_path`] gives them: nothing to search. Only rule 2 touches
/// the filesystem.
pub fn find_import_path(path: &str, base: &std::path::Path) -> String {
    let joined = resolve_import_path(path, base);
    if joined == path || std::path::Path::new(&joined).is_file() {
        return joined;
    }
    let mut components: Vec<&str> = path.split(['/', '\\']).collect();
    while components.len() > 1 {
        components.remove(0);
        let candidate = base.join(components.join("/"));
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    joined
}

/// Read `kind`'s file at `path` and throw the geometry away: the open-time check that
/// turns a missing or malformed asset into an error instead of an empty `Geo` (issue #90).
///
/// The message is exactly what [`ImportModule::last_error`] would carry —
/// `import-svg: cannot read "assets/logo.svg": No such file or directory` — so a project
/// render names the same thing the editor's import node does.
pub fn check_import(kind: &str, path: &str) -> Result<(), String> {
    read_import(kind, path).map(|_| ())
}

/// Lower-case extension of `path` (no dot), or `None` when it has none.
fn file_extension(path: &str) -> Option<String> {
    std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
}

/// Read and import `path` for `kind`, turning every failure into an `Err` string.
///
/// The only I/O a module ever does, and only from its constructor: `eval` stays pure and
/// a missing, unreadable or malformed file degrades to empty geometry.
fn read_import(kind: &str, path: &str) -> Result<Geo, String> {
    let Some(ext) = file_extension(path) else {
        return Err(format!("{kind}: no file extension in \"{path}\""));
    };
    if !accepted_extensions(kind).contains(&ext.as_str()) {
        return Err(format!(
            "{kind}: unsupported extension .{ext} for \"{path}\""
        ));
    }
    let Some(import) = importer_for(&ext) else {
        return Err(format!("{kind}: no importer registered for .{ext}"));
    };
    let bytes = fs::read(path).map_err(|err| format!("{kind}: cannot read \"{path}\": {err}"))?;
    import(&bytes, &ImportOptions::default()).map_err(|err| format!("{kind}: \"{path}\": {err}"))
}

/// File importer node: path on `Node::text`, geometry parsed once at construction.
///
/// No input ports and no params — the file *is* the parameter. A failed import leaves
/// [`ImportModule::last_error`] set and makes `eval` return an empty `Geo`, so the graph
/// compiles and renders (a blank node) instead of panicking on a bad path.
pub struct ImportModule {
    kind: &'static str,
    path: String,
    geo: Result<Geo, String>,
}

impl ImportModule {
    /// Read `path` now; the result (geometry or error text) is kept for every `eval`.
    pub fn new(kind: &'static str, path: impl Into<String>) -> Self {
        let path = path.into();
        let geo = read_import(kind, &path);
        Self { kind, path, geo }
    }

    /// The path this node was built with.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The import failure, when there was one. Empty-file-but-valid imports are `None`.
    pub fn last_error(&self) -> Option<&str> {
        match &self.geo {
            Ok(_) => None,
            Err(err) => Some(err.as_str()),
        }
    }

    /// The imported geometry, if the import succeeded.
    pub fn geo(&self) -> Option<&Geo> {
        self.geo.as_ref().ok()
    }
}

impl Module for ImportModule {
    fn name(&self) -> &str {
        self.kind
    }

    fn ports(&self) -> &[PortSpec] {
        &[]
    }

    fn eval(&mut self, _ctx: &FrameCtx, _inputs: &[Value], _params: &[f64]) -> Vec<Value> {
        let geo = match &self.geo {
            Ok(geo) => geo.clone(),
            Err(_) => Geo::new(),
        };
        vec![Value::Geo(geo)]
    }
}

// ----------------------------------------------------------- import-parametric

/// Parse a curve spec for `kind`, turning an importer error into a `kind:`-prefixed string.
///
/// One line, no I/O, so it runs in the constructor like `read_import` does for the file
/// readers, and `eval` stays a clone of an already-built `Geo`.
fn read_parametric(kind: &'static str, spec: &str) -> Result<Geo, String> {
    owb_import::parametric::from_spec(spec).map_err(|err| format!("{kind}: {err}"))
}

/// Parametric curve node: the spec (`<generator> key=value ...`) on [`Node::text`].
///
/// The generators are `owb_import::parametric`'s three deterministic one-stroke curves
/// (`lissajous`, `harmonograph`, `superformula`); there is no file and no path, because
/// the curve is generated from the numbers the spec carries. Parsed once at construction:
/// a malformed spec leaves [`ParametricModule::last_error`] set and makes `eval` return an
/// empty `Geo`, so a bad node renders blank instead of panicking. The grammar and the
/// defaults are documented on [`owb_import::parametric::from_spec`] and in
/// `docs/contracts.md`.
pub struct ParametricModule {
    spec: String,
    geo: Result<Geo, String>,
}

impl ParametricModule {
    /// Parse `spec` now; the geometry or the error text is kept for every `eval`.
    pub fn new(spec: impl Into<String>) -> Self {
        let spec = spec.into();
        let geo = read_parametric("import-parametric", &spec);
        Self { spec, geo }
    }

    /// The spec this node was built with.
    pub fn spec(&self) -> &str {
        &self.spec
    }

    /// The parse failure, when there was one.
    pub fn last_error(&self) -> Option<&str> {
        match &self.geo {
            Ok(_) => None,
            Err(err) => Some(err.as_str()),
        }
    }

    /// The generated geometry, if the spec parsed.
    pub fn geo(&self) -> Option<&Geo> {
        self.geo.as_ref().ok()
    }
}

impl Module for ParametricModule {
    fn name(&self) -> &str {
        "import-parametric"
    }

    fn ports(&self) -> &[PortSpec] {
        &[]
    }

    fn eval(&mut self, _ctx: &FrameCtx, _inputs: &[Value], _params: &[f64]) -> Vec<Value> {
        let geo = match &self.geo {
            Ok(geo) => geo.clone(),
            Err(_) => Geo::new(),
        };
        vec![Value::Geo(geo)]
    }
}

// ---------------------------------------------------------------------- warps

static WARP_PORTS: [PortSpec; 1] = [PortSpec::new("geo", PortType::Geo)];

/// Warp magnitude + axis. `0 x`, `1 y`, `2 z` — the axis the warp is applied along
/// (`owb_geom::warp`'s `Axis`), which for a flat drawing is the in-plane `x`.
static AXIS_PARAMS: [ParamSpec; 2] = [
    ParamSpec::new("amount", -4.0, 4.0, 0.0, ParamClass::Signal),
    ParamSpec::new("axis", 0.0, 2.0, 0.0, ParamClass::Signal),
];

static SPHERIZE_PARAMS: [ParamSpec; 1] =
    [ParamSpec::new("amount", -4.0, 4.0, 0.0, ParamClass::Signal)];

/// Discrete `axis` parameter -> [`Axis`].
fn axis_param(value: f64) -> Axis {
    match value.round() as i64 {
        1 => Axis::Y,
        2 => Axis::Z,
        _ => Axis::X,
    }
}

/// The first input as geometry, or `None` (the caller then emits empty geometry).
fn geo_in(inputs: &[Value]) -> Option<&Geo> {
    inputs.first().and_then(Value::as_geo)
}

/// `value` when it is finite, `fallback` otherwise (a NaN param must not reach the ops).
fn finite_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        fallback
    }
}

/// `geom::warp::bend` — `amount` is the curvature in rad per unit.
pub struct WarpBendModule;

impl Module for WarpBendModule {
    fn name(&self) -> &str {
        "warp-bend"
    }

    fn ports(&self) -> &[PortSpec] {
        &WARP_PORTS
    }

    fn params(&self) -> &[ParamSpec] {
        &AXIS_PARAMS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], params: &[f64]) -> Vec<Value> {
        let Some(geo) = geo_in(inputs) else {
            return vec![Value::Geo(Geo::new())];
        };
        let amount = finite_or(param(&AXIS_PARAMS, params, 0), 0.0);
        if amount == 0.0 {
            // Identity: the geometry comes back untouched, version included.
            return vec![Value::Geo(geo.clone())];
        }
        let axis = axis_param(param(&AXIS_PARAMS, params, 1));
        vec![Value::Geo(bend(geo, amount, axis))]
    }
}

/// `geom::warp::twist` — `amount` is turns over the bbox half-span.
pub struct WarpTwistModule;

impl Module for WarpTwistModule {
    fn name(&self) -> &str {
        "warp-twist"
    }

    fn ports(&self) -> &[PortSpec] {
        &WARP_PORTS
    }

    fn params(&self) -> &[ParamSpec] {
        &AXIS_PARAMS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], params: &[f64]) -> Vec<Value> {
        let Some(geo) = geo_in(inputs) else {
            return vec![Value::Geo(Geo::new())];
        };
        let amount = finite_or(param(&AXIS_PARAMS, params, 0), 0.0);
        if amount == 0.0 {
            return vec![Value::Geo(geo.clone())];
        }
        let axis = axis_param(param(&AXIS_PARAMS, params, 1));
        vec![Value::Geo(twist(geo, amount, axis))]
    }
}

/// `geom::warp::taper` — `amount` is the end scale offset (`1 ± amount`).
pub struct WarpTaperModule;

impl Module for WarpTaperModule {
    fn name(&self) -> &str {
        "warp-taper"
    }

    fn ports(&self) -> &[PortSpec] {
        &WARP_PORTS
    }

    fn params(&self) -> &[ParamSpec] {
        &AXIS_PARAMS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], params: &[f64]) -> Vec<Value> {
        let Some(geo) = geo_in(inputs) else {
            return vec![Value::Geo(Geo::new())];
        };
        let amount = finite_or(param(&AXIS_PARAMS, params, 0), 0.0);
        if amount == 0.0 {
            return vec![Value::Geo(geo.clone())];
        }
        let axis = axis_param(param(&AXIS_PARAMS, params, 1));
        vec![Value::Geo(taper(geo, amount, axis))]
    }
}

/// `geom::warp::spherize` — `amount` is the radial bulge (`1 + amount (1 - r²)`).
pub struct WarpSpherizeModule;

impl Module for WarpSpherizeModule {
    fn name(&self) -> &str {
        "warp-spherize"
    }

    fn ports(&self) -> &[PortSpec] {
        &WARP_PORTS
    }

    fn params(&self) -> &[ParamSpec] {
        &SPHERIZE_PARAMS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], params: &[f64]) -> Vec<Value> {
        let Some(geo) = geo_in(inputs) else {
            return vec![Value::Geo(Geo::new())];
        };
        let amount = finite_or(param(&SPHERIZE_PARAMS, params, 0), 0.0);
        if amount == 0.0 {
            return vec![Value::Geo(geo.clone())];
        }
        vec![Value::Geo(spherize(geo, amount))]
    }
}

// ---------------------------------------------------------------------- hatch

static HATCH_PARAMS: [ParamSpec; 2] = [
    ParamSpec::new("spacing", 1e-4, 8.0, 0.05, ParamClass::Signal),
    ParamSpec::new("angle_deg", -180.0, 180.0, 0.0, ParamClass::Signal),
];

/// `geom::hatch::hatch` — even-odd scan-line fill of the closed strokes.
pub struct HatchModule;

impl Module for HatchModule {
    fn name(&self) -> &str {
        "hatch"
    }

    fn ports(&self) -> &[PortSpec] {
        &WARP_PORTS
    }

    fn params(&self) -> &[ParamSpec] {
        &HATCH_PARAMS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], params: &[f64]) -> Vec<Value> {
        let Some(geo) = geo_in(inputs) else {
            return vec![Value::Geo(Geo::new())];
        };
        let spacing = finite_or(param(&HATCH_PARAMS, params, 0), HATCH_PARAMS[0].default);
        let angle = finite_or(param(&HATCH_PARAMS, params, 1), HATCH_PARAMS[1].default);
        vec![Value::Geo(hatch(geo, spacing, angle))]
    }
}

// --------------------------------------------------------------- select-group

static SELECT_GROUP_PARAMS: [ParamSpec; 1] = [
    // `group` is a `u16` on the stroke; the knob is the integer in `[0, 65535]`.
    // `group` -> `select.group`.
    ParamSpec::new("group", 0.0, 65_535.0, 0.0, ParamClass::Signal),
];

/// `geom::select::by_group` — keep only the strokes of one layer / tool / shell group.
pub struct SelectGroupModule;

impl Module for SelectGroupModule {
    fn name(&self) -> &str {
        "select-group"
    }

    fn ports(&self) -> &[PortSpec] {
        &WARP_PORTS
    }

    fn params(&self) -> &[ParamSpec] {
        &SELECT_GROUP_PARAMS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], params: &[f64]) -> Vec<Value> {
        let Some(geo) = geo_in(inputs) else {
            return vec![Value::Geo(Geo::new())];
        };
        let raw = finite_or(param(&SELECT_GROUP_PARAMS, params, 0), 0.0);
        let group = raw.round().clamp(0.0, f64::from(u16::MAX)) as u16;
        vec![Value::Geo(by_group(geo, group))]
    }
}

// ---------------------------------------------------------------------- reflect

/// Flip geometry about the x axis: `geom::transform::scale(1, -1, 1)`.
///
/// Importers and the Hershey `text` font are y-up; a graph that draws text or vector input
/// into the scope frame needs this between the generator and the scan (a GUI-exported graph
/// carries a `reflect` node after `text`). Without it text renders vertically mirrored. The
/// built-in `transform` clamps `sy` to positive values, so the flip cannot be expressed as
/// params there; the GUI re-registers this kind — the last registration wins.
pub struct ReflectModule;

impl Module for ReflectModule {
    fn name(&self) -> &str {
        "reflect"
    }

    fn ports(&self) -> &[PortSpec] {
        &WARP_PORTS
    }

    fn eval(&mut self, _ctx: &FrameCtx, inputs: &[Value], _params: &[f64]) -> Vec<Value> {
        match geo_in(inputs) {
            Some(geo) => vec![Value::Geo(apply(geo, &scale([1.0, -1.0, 1.0])))],
            None => vec![Value::Geo(Geo::new())],
        }
    }
}

// ---------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{Graph, Node};
    use crate::Registry;
    use owb_core::geo::GeoBuilder;
    use owb_scan::scan_frame;

    /// The kinds this task adds; every one must be registered and described.
    const NEW_KINDS: [&str; 13] = [
        "import-svg",
        "import-dxf",
        "import-gcode",
        "import-mesh",
        "import-raster",
        "import-csv",
        "import-parametric",
        "warp-bend",
        "warp-twist",
        "warp-taper",
        "warp-spherize",
        "hatch",
        "select-group",
    ];

    fn ctx() -> FrameCtx {
        FrameCtx::new(0, 1600, 96_000.0)
    }

    /// A closed unit square (four corners, group 0) — the hatch/select subject.
    fn square() -> Geo {
        let mut builder = GeoBuilder::new();
        builder.stroke_closed(
            vec![
                [-1.0, -1.0, 0.0],
                [1.0, -1.0, 0.0],
                [1.0, 1.0, 0.0],
                [-1.0, 1.0, 0.0],
            ],
            1.0,
            0,
        );
        builder.build()
    }

    /// `Geo` with a stroke in group 0 and one in group 1.
    fn two_groups() -> Geo {
        let mut builder = GeoBuilder::new();
        builder.polyline(&[(0.0, 0.0), (1.0, 0.0)], 1.0, 0);
        builder.polyline(&[(1.0, 0.0), (1.0, 1.0)], 0.5, 1);
        builder.build()
    }

    /// Unique path per call, so parallel test threads never fight over one file.
    fn temp_path(ext: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("owb-graph-nodes-{}-{n}.{ext}", std::process::id()))
    }

    /// A real SVG document: a stroked rect plus a diagonal path (two shapes, so the
    /// importer has both a basic shape and an explicit path to flatten).
    const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="120" viewBox="0 0 120 120">
  <rect x="10" y="10" width="100" height="100" fill="none" stroke="black" stroke-width="2"/>
  <path d="M10 110 L110 10" fill="none" stroke="black"/>
</svg>
"#;

    #[test]
    fn modules_registry_registers_the_import_and_op_nodes() {
        let registry = Registry::builtin();
        let kinds = registry.kinds();
        for kind in NEW_KINDS {
            assert!(kinds.contains(&kind), "{kind} is not registered");
            let desc = registry
                .describe(kind)
                .unwrap_or_else(|| panic!("{kind} has no description"));
            assert_eq!(desc.kind, kind);
            assert_eq!(desc.output, PortType::Geo, "{kind} outputs geometry");
            assert!(!desc.frame_dependent, "{kind} is not frame dependent");
            if kind.starts_with("import-") {
                assert!(desc.ports.is_empty(), "{kind} has no inputs");
                assert!(desc.params.is_empty(), "{kind} has no params");
            } else {
                assert_eq!(
                    desc.ports,
                    vec![PortSpec::new("geo", PortType::Geo)],
                    "{kind} takes one geometry input"
                );
                assert!(!desc.params.is_empty(), "{kind} has params");
            }
            assert!(
                registry.build(&Node::new("probe", kind)).is_some(),
                "{kind} can be instantiated"
            );
        }

        // The param shapes the brief fixes.
        let warp = registry.describe("warp-twist").unwrap();
        assert_eq!(warp.params[0].name, "amount");
        assert_eq!(warp.params[0].default, 0.0, "warps default to the identity");
        let hatch = registry.describe("hatch").unwrap();
        assert_eq!(
            hatch.params.iter().map(|p| p.name).collect::<Vec<_>>(),
            vec!["spacing", "angle_deg"]
        );
        assert_eq!(
            registry.describe("select-group").unwrap().params[0].name,
            "group"
        );
        assert_eq!(
            registry.describe("warp-spherize").unwrap().params.len(),
            1,
            "spherize has no axis"
        );

        // Existing kinds are untouched.
        for kind in [
            "text",
            "fit",
            "transform",
            "resample",
            "merge",
            "morph",
            "scan",
        ] {
            assert!(kinds.contains(&kind), "{kind} was removed");
        }
    }

    #[test]
    fn modules_import_svg_fit_scan_graph_yields_a_frame() {
        let path = temp_path("svg");
        std::fs::write(&path, SVG).expect("write the temp SVG");

        // The import node alone: a non-empty geometry, no error.
        let node = Node::new("drawing", "import-svg").with_text(path.to_string_lossy().to_string());
        let mut import = Registry::builtin().build(&node).expect("import-svg builds");
        let imported = import.eval(&ctx(), &[], &[]);
        let geo = imported[0].as_geo().expect("geo value");
        assert!(!geo.is_empty(), "the SVG has geometry");
        assert!(!geo.strokes.is_empty());

        // The whole chain: import-svg -> fit -> scan, through `compile`.
        let mut graph = Graph::new();
        let i = graph.add_node(node);
        let f = graph.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let s = graph.add_node(Node::new("scan", "scan"));
        graph.connect((i, 0), (f, 0));
        graph.connect((f, 0), (s, 0));

        let mut plan = graph
            .compile(&Registry::builtin())
            .expect("the graph compiles");
        assert_eq!(plan.order(), vec!["drawing", "fit", "scan"]);
        assert_eq!(plan.sink(), "scan");

        let frame = plan.eval_frame(&ctx()).expect("the sink produces a frame");
        assert_eq!(frame.index, 0);
        assert_eq!(frame.n, 1600);
        assert!(
            frame.xy.iter().any(|&v| v != 0.0),
            "the imported drawing leaves ink on the frame"
        );
        assert_eq!(frame.xy.len(), 2 * 1600, "interleaved x/y, 2 * n");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn modules_import_errors_are_empty_geometry_not_panics() {
        // Missing file.
        let missing = temp_path("svg");
        let module = ImportModule::new("import-svg", missing.to_string_lossy().to_string());
        assert!(module.last_error().is_some());
        assert!(module.geo().is_none());

        // Malformed file: bytes that are not SVG.
        let broken = temp_path("svg");
        std::fs::write(&broken, b"this is not svg <<<").unwrap();
        let mut module = ImportModule::new("import-svg", broken.to_string_lossy().to_string());
        assert!(
            module.last_error().is_some(),
            "malformed SVG should carry an error"
        );
        let out = module.eval(&ctx(), &[], &[]);
        assert!(out[0].as_geo().unwrap().is_empty(), "no panics, empty geo");

        // Wrong extension for the kind (a real file, but not the kind's format).
        let csv = temp_path("csv");
        std::fs::write(&csv, b"0,0\n1,1\n").unwrap();
        let module = ImportModule::new("import-svg", csv.to_string_lossy().to_string());
        assert!(module.last_error().is_some(), ".csv is not an SVG");
        let _ = std::fs::remove_file(&csv);

        // A path with no extension at all.
        let module = ImportModule::new("import-mesh", "/tmp/no-extension-here");
        assert!(module.last_error().is_some());

        let _ = std::fs::remove_file(&broken);
    }

    #[test]
    fn modules_import_parametric_registers_and_evaluates_the_spec() {
        // Failing-first: this kind is the whole task, so before it is registered the
        // registry has no `import-parametric` and this assertion is the first to fail.
        let registry = Registry::builtin();
        assert!(
            registry.kinds().contains(&"import-parametric"),
            "import-parametric is not registered"
        );

        // The spec travels on the text channel (no path): generator + key=value pairs.
        let node =
            Node::new("curve", "import-parametric").with_text("lissajous a=2 b=3 phase=0 n=720");
        let mut module = registry.build(&node).expect("import-parametric builds");
        assert!(module.ports().is_empty(), "no inputs");
        assert!(
            module.params().is_empty(),
            "no params: the spec is the parameter"
        );
        assert_eq!(module.output_type(), PortType::Geo);
        assert!(!module.frame_dependent(), "the curve is static");

        let out = module.eval(&ctx(), &[], &[]);
        let geo = out[0].as_geo().expect("geo value");
        assert_eq!(
            geo,
            &owb_import::parametric::lissajous(2.0, 3.0, 0.0, 720),
            "the node must eval exactly the documented generator call"
        );
        assert_eq!(geo.strokes.len(), 1, "one stroke");
        assert!(geo.strokes[0].closed, "integer a, b close the curve");

        // The documented defaults: a bare generator name is a valid spec.
        let defaulted = ParametricModule::new("superformula");
        assert_eq!(defaulted.last_error(), None);
        assert_eq!(
            defaulted.geo(),
            Some(&owb_import::parametric::superformula(
                5.0,
                1.0,
                7.0,
                7.0,
                owb_import::parametric::DEFAULT_SUPERFORMULA_N
            )),
            "an absent key takes the documented default"
        );

        // A malformed spec is a stored error plus an empty Geo — never a panic.
        let mut broken = ParametricModule::new("spiral n=10");
        let err = broken.last_error().expect("unknown generator is an error");
        assert!(
            err.contains("import-parametric") && err.contains("spiral"),
            "the error names the kind and the culprit: {err}"
        );
        assert!(broken.geo().is_none());
        assert!(broken.eval(&ctx(), &[], &[])[0]
            .as_geo()
            .unwrap()
            .is_empty());

        // An empty text channel is the same shape, and so is a bad value.
        for spec in ["", "   ", "lissajous a=zero", "lissajous n=0"] {
            let mut module = ParametricModule::new(spec);
            assert!(
                module.last_error().is_some(),
                "{spec:?} must carry an error, not a guess"
            );
            assert!(module.eval(&ctx(), &[], &[])[0]
                .as_geo()
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn modules_accepted_extensions_cover_every_import_kind() {
        // `import-parametric` is path-free but still names its extension: the table is
        // what tells `owb convert` that `.param` holds this kind's spec line.
        for kind in NEW_KINDS.iter().filter(|kind| kind.starts_with("import-")) {
            assert!(
                !accepted_extensions(kind).is_empty(),
                "{kind} accepts no extension"
            );
        }
        assert_eq!(accepted_extensions("import-parametric"), &["param"]);
        assert_eq!(accepted_extensions("import-svg"), &["svg"]);
        assert!(accepted_extensions("not-a-kind").is_empty());
    }

    #[test]
    fn modules_warp_twist_zero_is_the_identity() {
        let geo = square();
        let mut twist = WarpTwistModule;
        let zero = twist.eval(&ctx(), &[Value::Geo(geo.clone())], &[0.0, 0.0]);
        assert_eq!(
            zero[0].as_geo().unwrap(),
            &geo,
            "amount 0 leaves the geometry untouched"
        );
        let defaulted = twist.eval(&ctx(), &[Value::Geo(geo.clone())], &[]);
        assert_eq!(
            defaulted[0].as_geo().unwrap(),
            &geo,
            "the default amount is the identity"
        );

        // And a non-zero twist really does move points, keeping the stroke topology.
        let turned = twist.eval(&ctx(), &[Value::Geo(geo.clone())], &[0.25, 1.0]);
        let turned = turned[0].as_geo().unwrap();
        assert_ne!(turned, &geo);
        assert_eq!(turned.strokes.len(), geo.strokes.len());
        assert_eq!(turned.strokes[0].group, geo.strokes[0].group);
        assert_eq!(turned.strokes[0].closed, geo.strokes[0].closed);
        for stroke in &turned.strokes {
            for point in &stroke.pts {
                assert!(point.iter().all(|v| v.is_finite()), "{point:?}");
            }
        }
    }

    #[test]
    fn modules_warps_are_the_geom_ops_and_zero_is_the_identity() {
        let geo = square();

        for (module, geom_op) in [
            (
                Box::new(WarpBendModule) as Box<dyn Module>,
                bend as fn(&Geo, f64, Axis) -> Geo,
            ),
            (
                Box::new(WarpTaperModule) as Box<dyn Module>,
                taper as fn(&Geo, f64, Axis) -> Geo,
            ),
        ] {
            let mut module = module;
            let amount = 0.75;
            let out = module.eval(&ctx(), &[Value::Geo(geo.clone())], &[amount, 1.0]);
            assert_eq!(
                out[0].as_geo().unwrap(),
                &geom_op(&geo, amount, Axis::Y),
                "{} matches owb_geom::warp",
                module.name()
            );
            let zero = module.eval(&ctx(), &[Value::Geo(geo.clone())], &[0.0, 1.0]);
            assert_eq!(
                zero[0].as_geo().unwrap(),
                &geo,
                "{} amount 0 is the identity",
                module.name()
            );
        }

        let mut spherizer = WarpSpherizeModule;
        let amount = 0.5;
        let out = spherizer.eval(&ctx(), &[Value::Geo(geo.clone())], &[amount]);
        assert_eq!(out[0].as_geo().unwrap(), &spherize(&geo, amount));
        let zero = spherizer.eval(&ctx(), &[Value::Geo(geo.clone())], &[0.0]);
        assert_eq!(zero[0].as_geo().unwrap(), &geo);

        // Unusable input is empty geometry, from every warp.
        for mut module in [
            Box::new(WarpBendModule) as Box<dyn Module>,
            Box::new(WarpTwistModule),
            Box::new(WarpTaperModule),
            Box::new(WarpSpherizeModule),
        ] {
            let out = module.eval(&ctx(), &[], &[1.0, 1.0]);
            assert!(out[0].as_geo().unwrap().is_empty(), "{}", module.name());
        }
    }

    #[test]
    fn modules_hatch_on_a_closed_square_yields_strokes() {
        let geo = square();
        let mut hatch = HatchModule;
        let out = hatch.eval(&ctx(), &[Value::Geo(geo.clone())], &[0.25, 45.0]);
        let hatched = out[0].as_geo().unwrap();
        assert!(
            !hatched.strokes.is_empty(),
            "a closed square must hatch into strokes"
        );
        assert!(
            hatched.strokes.len() > 1,
            "spacing 0.25 over a 2x2 square gives several lines, got {}",
            hatched.strokes.len()
        );
        // Every hatch line is an open two-point stroke inside the square.
        for stroke in &hatched.strokes {
            assert!(!stroke.closed);
            assert_eq!(stroke.pts.len(), 2);
            for point in &stroke.pts {
                assert!(point[0] >= -1.000_001 && point[0] <= 1.000_001, "{point:?}");
                assert!(point[1] >= -1.000_001 && point[1] <= 1.000_001, "{point:?}");
            }
        }

        // Nonsense spacing is empty geometry, not a panic.
        let degenerate = hatch.eval(&ctx(), &[Value::Geo(geo)], &[0.0, 45.0]);
        assert!(degenerate[0].as_geo().unwrap().is_empty());
    }

    // ------------------------------------------------------------ project (camera)

    /// `project` params at their defaults with the named ones overridden — the tests never
    /// depend on the parameter order.
    fn project_with(overrides: &[(&str, f64)]) -> Vec<f64> {
        let mut params: Vec<f64> = PROJECT_PARAMS.iter().map(|p| p.default).collect();
        for &(name, value) in overrides {
            let i = PROJECT_PARAMS
                .iter()
                .position(|p| p.name == name)
                .unwrap_or_else(|| panic!("no project param {name}"));
            params[i] = value;
        }
        params
    }

    /// One `project` eval, as the geometry it emitted.
    fn project_eval(params: &[f64], geo: &Geo) -> Geo {
        let mut module = ProjectModule;
        let out = module.eval(&ctx(), &[Value::Geo(geo.clone())], params);
        out[0].as_geo().expect("project emits geometry").clone()
    }

    /// `(got, want)` equal to 1e-12 on every component.
    fn close(got: [f64; 3], want: [f64; 3]) -> bool {
        (0..3).all(|k| (got[k] - want[k]).abs() <= 1e-12)
    }

    #[test]
    fn modules_project_declares_the_camera_params() {
        let registry = Registry::builtin();
        let desc = registry.describe("project").expect("project is registered");
        assert_eq!(desc.kind, "project");
        assert_eq!(desc.output, PortType::Geo, "Geo -> Geo");
        assert_eq!(desc.ports, vec![PortSpec::new("geo", PortType::Geo)]);
        assert!(!desc.frame_dependent, "the camera is param-driven");
        assert_eq!(
            desc.params.iter().map(|p| p.name).collect::<Vec<_>>(),
            vec![
                "mode", "ortho_h", "fov", "yaw", "pitch", "dist", "target_x", "target_y",
                "target_z", "use_raw", "eye_x", "eye_y", "eye_z", "up_x", "up_y", "up_z",
            ],
            "the six orbit params first: they are the registry's `cam.*` row"
        );
        // Every knob is signal class: the camera is pre-scan geometry (§4.2).
        assert!(desc.params.iter().all(|p| p.class == ParamClass::Signal));
        // The numbers `cam.*` pins in `owb-params` (also checked by the parity test).
        let spec = |name: &str| {
            *desc
                .params
                .iter()
                .find(|p| p.name == name)
                .unwrap_or_else(|| panic!("no project param {name}"))
        };
        for (name, min, max, default) in [
            ("mode", 0.0, 1.0, 0.0),     // ortho | persp
            ("ortho_h", 0.01, 8.0, 1.0), // 1 = the identity view
            ("fov", 5.0, 150.0, 50.0),   // degrees, perspective only
            ("yaw", -360.0, 360.0, 0.0), // degrees
            ("pitch", -89.0, 89.0, 0.0), // degrees
            ("dist", 0.01, 100.0, 5.0),  // orbit radius
        ] {
            let p = spec(name);
            assert_eq!((p.min, p.max, p.default), (min, max, default), "{name}");
        }
        // The raw view vectors default to the identity view (`[0, 0, 5]`, up `+y`).
        assert_eq!(
            (
                spec("target_x").default,
                spec("target_y").default,
                spec("target_z").default,
                spec("use_raw").default,
                spec("eye_x").default,
                spec("eye_y").default,
                spec("eye_z").default,
                spec("up_x").default,
                spec("up_y").default,
                spec("up_z").default,
            ),
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 5.0, 0.0, 1.0, 0.0)
        );
        assert!(registry.build(&Node::new("camera", "project")).is_some());
    }

    #[test]
    fn modules_project_defaults_are_the_identity_camera() {
        // §4.2: `ortho`, `ortho_h = 1`, yaw = pitch = 0, dist = 5, target 0 reproduce
        // `Camera::ortho_default()`'s view, and a flat drawing comes through untouched.
        let cam = camera_for(&project_with(&[]));
        let reference = Camera::ortho_default();
        assert!(cam.ortho, "cam.mode index 0 is ortho");
        assert_eq!(
            cam.half_height, reference.half_height,
            "ortho_h = 1, exactly"
        );
        assert_eq!(
            cam.eye, reference.eye,
            "the orbit default must be [0, 0, 5]"
        );
        assert_eq!(cam.target, reference.target);
        assert_eq!(cam.up, reference.up);
        assert_eq!(cam.eye, [0.0, 0.0, 5.0]);
        // `fov` is the registry default (50, a perspective knob); `ortho_default` carries
        // 45 and the orthographic projection never reads it.
        assert_eq!(cam.fov_deg, 50.0);

        let geo = square();
        let out = project_eval(&project_with(&[]), &geo);
        assert_eq!(out.strokes.len(), 1);
        assert_eq!(out.version, geo.version + 1);
        for (before, after) in geo.strokes[0].pts.iter().zip(out.strokes[0].pts.iter()) {
            // The corners are ±1, so this is exact; the bit-level claim on a rendered
            // frame is `project_identity_camera_renders_byte_identically` in `tests.rs`.
            assert_eq!(after[0], before[0], "x must not move");
            assert_eq!(after[1], before[1], "y must not move");
            assert_eq!(after[2], 0.0, "the projection writes z = 0");
        }

        // A node carrying only the six registry params resolves the rest from the specs.
        let short: Vec<f64> = PROJECT_PARAMS[..6].iter().map(|p| p.default).collect();
        assert_eq!(project_eval(&short, &geo), out, "defaults for the rest");
    }

    #[test]
    fn modules_project_orbit_eye_is_the_documented_formula() {
        // eye = target + dist · [sin yaw cos pitch, sin pitch, cos yaw cos pitch].
        let target = [0.25, -0.5, 0.75];
        // Exact angles pin the axes: +x at yaw 90, +y at pitch 90, -z at yaw 180.
        assert!(close(orbit_eye(target, 90.0, 0.0, 2.0), [2.25, -0.5, 0.75]));
        assert!(close(orbit_eye(target, 0.0, 90.0, 2.0), [0.25, 1.5, 0.75]));
        assert!(close(
            orbit_eye(target, 180.0, 0.0, 2.0),
            [0.25, -0.5, -1.25]
        ));
        // A diagonal: cos 45 = sin 45 = √½, so the direction is [0.5, √½, 0.5].
        let diagonal = orbit_eye([0.0; 3], 45.0, 45.0, 1.0);
        assert!(close(
            diagonal,
            [0.5, std::f64::consts::FRAC_1_SQRT_2, 0.5,]
        ));
        // The identity eye is exact, not merely close: [0, 0, 5] bit for bit.
        let identity = orbit_eye([0.0; 3], 0.0, 0.0, 5.0);
        assert_eq!(identity, [0.0, 0.0, 5.0]);
        assert_eq!(identity[2].to_bits(), 5.0_f64.to_bits());
        // ... and the node's camera really is that eye, not a re-derived one.
        assert_eq!(
            camera_for(&project_with(&[("yaw", 90.0), ("dist", 2.0)])).eye,
            orbit_eye([0.0; 3], 90.0, 0.0, 2.0)
        );
    }

    #[test]
    fn modules_project_raw_override_takes_eye_and_up_verbatim() {
        let geo = square();
        let raw = project_with(&[
            ("use_raw", 1.0),
            ("eye_x", 1.5),
            ("eye_y", -2.0),
            ("eye_z", 3.0),
        ]);
        // The camera is exactly the vectors: no orbit is applied on top of them.
        let cam = camera_for(&raw);
        assert_eq!(cam.eye, [1.5, -2.0, 3.0]);
        assert_eq!(cam.up, [0.0, 1.0, 0.0]);
        assert_eq!(cam.target, [0.0, 0.0, 0.0]);
        // And the output is `geom::project` with that camera, bit for bit.
        assert_eq!(
            project_eval(&raw, &geo),
            project(
                &geo,
                &Camera {
                    eye: [1.5, -2.0, 3.0],
                    target: [0.0, 0.0, 0.0],
                    up: [0.0, 1.0, 0.0],
                    fov_deg: 50.0,
                    half_height: 1.0,
                    ortho: true,
                }
            )
        );
        // `use_raw = 0` ignores the raw vectors entirely: moving them changes nothing.
        let ignored = project_with(&[("eye_x", 9.0), ("eye_y", -9.0), ("up_x", 1.0)]);
        assert_eq!(
            project_eval(&ignored, &geo),
            project_eval(&project_with(&[]), &geo)
        );
        // A raw camera can pose a roll too: the up vector is used verbatim, so an up that
        // is not +y turns the view (the axis-aligned square comes out as a diamond).
        let rolled = project_eval(
            &project_with(&[
                ("use_raw", 1.0),
                ("up_x", 0.5),
                ("up_y", 0.5),
                ("up_z", 0.0),
            ]),
            &geo,
        );
        assert_ne!(rolled, project_eval(&project_with(&[]), &geo), "up rolls");
    }

    #[test]
    fn modules_project_near_plane_drop_is_deterministic() {
        // The identity camera sits at eye z = 5, so view-space Z = 5 - z: a point at the
        // eye (z = 5) or behind it is dropped; the survivors keep their order.
        let mut builder = GeoBuilder::new();
        builder.stroke(
            vec![
                [0.0, 0.0, 0.0],
                [0.5, 0.0, 5.0],
                // inside the near plane (view Z ≈ 1e-9): dropped like the eye itself
                [0.75, 0.0, 5.0 - 1e-9],
                [1.0, 0.0, 0.0],
            ],
            1.0,
            0,
        );
        // ^ the two near-plane points are dropped, the survivors keep their order.
        builder.stroke(vec![[-1.0, 0.5, 20.0], [-0.5, 0.25, 5.0 + 1e-9]], 2.0, 1);
        // ^ entirely at/behind the eye: the whole stroke disappears.
        builder.stroke(vec![[0.25, -0.75, 4.0]], 1.0, 2); // Z = 1: kept
        let geo = builder.build();

        let out = project_eval(&project_with(&[]), &geo);
        assert_eq!(out.strokes.len(), 2, "the behind-the-eye stroke is absent");
        assert_eq!(out.strokes[0].id, StrokeId(0));
        assert_eq!(
            out.strokes[0].pts.len(),
            2,
            "no clip, the point is just gone"
        );
        assert_eq!(out.strokes[0].pts[0], [0.0, 0.0, 0.0], "order is kept");
        assert_eq!(out.strokes[0].pts[1], [1.0, 0.0, 0.0]);
        assert_eq!(out.strokes[1].pts, vec![[0.25, -0.75, 0.0]]);
        assert_eq!(out.strokes[1].weight, 1.0);
        for stroke in &out.strokes {
            for point in &stroke.pts {
                assert!(point.iter().all(|v| v.is_finite()), "{point:?}");
                assert_eq!(point[2], 0.0);
            }
        }

        // Deterministic: the same geometry and params give the same bytes.
        let again = project_eval(&project_with(&[]), &geo);
        assert_eq!(again, out);
        for (a, b) in out
            .strokes
            .iter()
            .flat_map(|s| s.pts.iter())
            .zip(again.strokes.iter().flat_map(|s| s.pts.iter()))
        {
            assert_eq!(a[0].to_bits(), b[0].to_bits());
            assert_eq!(a[1].to_bits(), b[1].to_bits());
        }
    }

    // ------------------------------------------------------------- regression (#18)

    /// Geometry probe: a three-point chevron whose middle vertex flips with `v`. Both
    /// variants have the same strokes, the same ids and the same *endpoints* — only the
    /// interior vertex moves, which is exactly the edit a fingerprint that samples the
    /// first and last point cannot see.
    struct ChevronProbe;

    static CHEVRON_PARAMS: [ParamSpec; 1] =
        [ParamSpec::new("v", 0.0, 1.0, 0.0, ParamClass::Signal)];

    impl Module for ChevronProbe {
        fn name(&self) -> &str {
            "chevron-probe"
        }

        fn ports(&self) -> &[PortSpec] {
            &[]
        }

        fn params(&self) -> &[ParamSpec] {
            &CHEVRON_PARAMS
        }

        fn eval(&mut self, _ctx: &FrameCtx, _inputs: &[Value], params: &[f64]) -> Vec<Value> {
            let v = param(&CHEVRON_PARAMS, params, 0);
            let y = if v < 0.5 { 1.0 } else { -1.0 };
            let mut builder = GeoBuilder::new();
            builder.stroke(
                vec![[0.0, 0.0, 0.0], [0.5, y, 0.0], [1.0, 0.0, 0.0]],
                1.0,
                0,
            );
            vec![Value::Geo(builder.build())]
        }
    }

    /// `a -> m1(t)`, `m1 + c -> m2(t = 0)`, `m2 -> scan`: the nested morph must see an
    /// upstream `set_params` without a recompile, exactly like a freshly compiled graph.
    #[test]
    fn issue_18_nested_morph_sees_upstream_set_params() {
        let mut registry = Registry::builtin();
        registry.register("chevron-probe", |_node| Box::new(ChevronProbe));

        let mut graph = Graph::new();
        let up = graph.add_node(Node::new("up", "chevron-probe").with_params(vec![0.0]));
        let down = graph.add_node(Node::new("down", "chevron-probe").with_params(vec![1.0]));
        let m1 = graph.add_node(Node::new("m1", "morph").with_params(vec![0.0, 1.0]));
        let keep = graph.add_node(Node::new("keep", "chevron-probe").with_params(vec![0.0]));
        let m2 = graph.add_node(Node::new("m2", "morph").with_params(vec![0.0, 1.0]));
        let scan = graph.add_node(Node::new("scan", "scan"));
        graph.connect((up, 0), (m1, 0));
        graph.connect((down, 0), (m1, 1));
        graph.connect((m1, 0), (m2, 0));
        graph.connect((keep, 0), (m2, 1));
        graph.connect((m2, 0), (scan, 0));

        let mut plan = graph.compile(&registry).expect("the graph compiles");
        let before = plan.eval_frame(&ctx()).expect("the sink produces a frame");

        // Only the interior vertex of m1's output moves: version, stroke count, ids,
        // point counts and both endpoints stay put.
        plan.set_params("m1", &[1.0, 1.0])
            .expect("m1 takes two params");
        let after = plan
            .eval_frame(&ctx())
            .expect("the sink still produces a frame");
        assert_ne!(
            after, before,
            "the upstream edit never reached the frame (#18: stale morph plan)"
        );

        // And the recalled plan draws what a fresh compile of the edited graph draws.
        let mut edited = graph.clone();
        edited.nodes[m1].params = vec![1.0, 1.0];
        let fresh = edited
            .compile(&registry)
            .expect("the edited graph compiles")
            .eval_frame(&ctx())
            .expect("the edited graph renders");
        assert_eq!(
            after, fresh,
            "the nested morph still draws its stale correspondence plan"
        );
    }

    #[test]
    fn modules_select_group_keeps_only_that_group() {
        let geo = two_groups();
        let mut select = SelectGroupModule;
        let one = select.eval(&ctx(), &[Value::Geo(geo.clone())], &[1.0]);
        let one = one[0].as_geo().unwrap();
        assert_eq!(one.strokes.len(), 1);
        assert_eq!(one.strokes[0].group, 1);
        assert_eq!(one.strokes[0].weight, 0.5);

        // An absent group is an empty result, not an error.
        let none = select.eval(&ctx(), &[Value::Geo(geo)], &[7.0]);
        assert!(none[0].as_geo().unwrap().strokes.is_empty());
    }

    // ------------------------------------------------------ scan plan / #50

    /// Params in `SCAN_PARAMS` order: n (0 = the frame budget), order, allocation,
    /// blanking, blank_samples.
    fn scan_args(
        n: f64,
        order: f64,
        allocation: f64,
        blanking: f64,
        blank_samples: f64,
    ) -> [f64; 5] {
        [n, order, allocation, blanking, blank_samples]
    }

    /// The `ScanParams` the module must be feeding the scanner for these args: the same
    /// mapping `ScanModule::eval` does, spelled out so a test can compare against a direct
    /// scan.
    fn expected_params(args: &[f64; 5], c: &FrameCtx) -> ScanParams {
        ScanParams {
            n: if args[0] >= 1.0 {
                (args[0].round() as u32).max(1)
            } else {
                c.n
            },
            allocation: match args[2].round() as i64 {
                1 => Allocation::TimeWeight,
                2 => Allocation::Uniform,
                _ => Allocation::Length,
            },
            order: match args[1].round() as i64 {
                1 => OrderMode::Preserve,
                _ => OrderMode::Solve,
            },
            blank_samples: args[4].round().max(0.0) as u32,
            blanking: match args[3].round() as i64 {
                1 => Blanking::ZBlank,
                _ => Blanking::HardJump,
            },
            slew_limit: None,
            prefilter_hz: None,
            fs: c.fs,
        }
    }

    /// Two strokes of different lengths — enough for the solver to have an order to pick.
    fn pair() -> Geo {
        let mut builder = GeoBuilder::new();
        builder.polyline(&[(-0.5, -0.5), (0.5, -0.5)], 1.0, 0);
        builder.polyline(&[(-0.5, 0.5), (0.0, 0.5), (0.5, 0.5)], 1.0, 0);
        builder.build()
    }

    /// #50: a steady cue must build one plan and reuse it for every frame — and the frames
    /// must be the scanner's own bytes.
    #[test]
    fn issue_50_scan_plan_reused_for_a_steady_geometry() {
        let geo = pair();
        let mut module = ScanModule::default();
        let args = scan_args(0.0, 0.0, 0.0, 0.0, 2.0);

        for frame in 0..10u64 {
            let c = FrameCtx::new(frame, 1600, 96_000.0);
            let out = module.eval(&c, &[Value::Geo(geo.clone())], &args);
            let got = out[0].as_frame().expect("scan emits a frame");
            // A fresh Geo value every frame: the key must be the content, not the object.
            let want = scan_frame(&geo, &expected_params(&args, &c), frame, 0);
            assert_eq!(got, &want, "frame {frame} differs from scan_frame");
        }
        assert_eq!(
            module.plan_builds(),
            1,
            "ten frames of one steady geometry must build exactly one plan"
        );
    }

    /// #50: moving a vertex invalidates the plan; an unchanged geometry does not.
    #[test]
    fn issue_50_scan_plan_rebuilds_when_a_point_moves() {
        let args = scan_args(0.0, 0.0, 0.0, 0.0, 2.0);
        let c = ctx();
        let mut module = ScanModule::default();

        let before = pair();
        module.eval(&c, &[Value::Geo(before.clone())], &args);
        module.eval(&c, &[Value::Geo(before.clone())], &args);
        assert_eq!(module.plan_builds(), 1, "an unchanged geometry is a hit");

        // Same stroke count, ids, weights and version — one vertex moved.
        let mut builder = GeoBuilder::new();
        builder.polyline(&[(-0.5, -0.5), (0.5, -0.5)], 1.0, 0);
        builder.polyline(&[(-0.5, 0.5), (0.0, 0.5), (0.9, 0.4)], 1.0, 0);
        let moved = builder.build();
        assert_eq!(moved.version, before.version);
        assert_ne!(moved.strokes[1].pts, before.strokes[1].pts);

        let out = module.eval(&c, &[Value::Geo(moved.clone())], &args);
        assert_eq!(
            module.plan_builds(),
            2,
            "a moved vertex must rebuild the plan"
        );
        assert_eq!(
            out[0].as_frame().unwrap(),
            &scan_frame(&moved, &expected_params(&args, &c), c.frame, 0),
            "the rebuilt frame follows the new geometry"
        );
    }

    /// #50: every plan input (`n`, `order`, `allocation`, `blank_samples`) invalidates.
    #[test]
    fn issue_50_scan_plan_rebuilds_when_a_plan_input_changes() {
        let geo = pair();
        let c = ctx();
        let base = scan_args(0.0, 0.0, 0.0, 0.0, 2.0);

        for changed in [
            scan_args(800.0, 0.0, 0.0, 0.0, 2.0), // n
            scan_args(0.0, 1.0, 0.0, 0.0, 2.0),   // order: Preserve
            scan_args(0.0, 0.0, 1.0, 0.0, 2.0),   // allocation: TimeWeight
            scan_args(0.0, 0.0, 2.0, 0.0, 2.0),   // allocation: Uniform
            scan_args(0.0, 0.0, 0.0, 0.0, 6.0),   // blank_samples
        ] {
            let mut module = ScanModule::default();
            module.eval(&c, &[Value::Geo(geo.clone())], &base);
            module.eval(&c, &[Value::Geo(geo.clone())], &base);
            assert_eq!(
                module.plan_builds(),
                1,
                "{changed:?}: base params are a hit"
            );

            let out = module.eval(&c, &[Value::Geo(geo.clone())], &changed);
            assert_eq!(module.plan_builds(), 2, "{changed:?}: a plan input changed");
            assert_eq!(
                out[0].as_frame().unwrap(),
                &scan_frame(&geo, &expected_params(&changed, &c), c.frame, 0),
                "{changed:?}: the rebuilt frame is wrong"
            );
        }
    }

    /// #50: `blanking` and `fs` are applied after the plan, so they must not rebuild it
    /// — and the frame must still be right.
    #[test]
    fn issue_50_scan_plan_survives_post_plan_param_changes() {
        let geo = pair();
        let mut module = ScanModule::default();
        let base = scan_args(0.0, 0.0, 0.0, 0.0, 2.0);

        module.eval(&ctx(), &[Value::Geo(geo.clone())], &base);
        assert_eq!(module.plan_builds(), 1);

        // blanking: HardJump -> ZBlank (a Z channel appears, the layout does not move).
        let zblank = scan_args(0.0, 0.0, 0.0, 1.0, 2.0);
        let out = module.eval(&ctx(), &[Value::Geo(geo.clone())], &zblank);
        assert_eq!(module.plan_builds(), 1, "blanking is not a plan input");
        let frame = out[0].as_frame().unwrap();
        assert!(frame.z.is_some(), "ZBlank emits the Z channel");
        assert_eq!(
            frame,
            &scan_frame(&geo, &expected_params(&zblank, &ctx()), ctx().frame, 0)
        );

        // fs: another sample rate, same budget, same plan.
        let slow = FrameCtx::new(0, 1600, 48_000.0);
        let out = module.eval(&slow, &[Value::Geo(geo.clone())], &base);
        assert_eq!(module.plan_builds(), 1, "fs is not a plan input");
        assert_eq!(
            out[0].as_frame().unwrap(),
            &scan_frame(&geo, &expected_params(&base, &slow), slow.frame, 0)
        );
    }

    // --------------------------------------------------- sample ceiling / #74

    /// `text -> fit -> scan` with the scan node's `n` pinned, the shape a project file
    /// hands a host. Returns the graph and the scan node's index.
    fn pinned_scan_graph(n: f64) -> (Graph, usize) {
        let mut graph = Graph::new();
        let text = graph.add_node(Node::new("text", "text").with_text("HI"));
        let fit = graph.add_node(Node::new("fit", "fit").with_params(vec![0.08]));
        let scan =
            graph.add_node(Node::new("scan", "scan").with_params(vec![n, 0.0, 0.0, 0.0, 2.0]));
        graph.connect((text, 0), (fit, 0));
        graph.connect((fit, 0), (scan, 0));
        (graph, scan)
    }

    /// #74: `MAX_SAMPLES` bounded only the frame budget, while a graph's scan node could
    /// pin `n` up to the spec's 65 536 — eight times the documented ceiling
    /// (`docs/gui.md`: "samples (1..=8192)") in one frame, multiplied by the replay loop.
    /// The resolved `n` is now clamped at the ceiling the host shares with this crate, and
    /// the plan scans exactly that many samples.
    #[test]
    fn issue_74_scan_n_is_clamped_to_the_documented_ceiling() {
        let c = FrameCtx::new(0, 1600, 96_000.0);
        let (mut graph, scan) = pinned_scan_graph(65_536.0);

        // Before the clamp the resolved n is the spec's own bound: the 8x frame.
        assert_eq!(
            SCAN_PARAMS[0].resolve(graph.nodes[scan].params.first().copied()),
            65_536.0,
            "the scan spec still allows a long offline frame"
        );
        let mut module = ScanModule::default();
        let unbounded = scan_args(65_536.0, 0.0, 0.0, 0.0, 2.0);
        let before = module.eval(&c, &[Value::Geo(pair())], &unbounded);
        assert_eq!(
            before[0].as_frame().expect("scan emits a frame").n,
            65_536,
            "the bug: one frame scanning 8 x MAX_SAMPLES"
        );

        // After: the clamp is the graph crate's, at the ceiling it shares with the host.
        assert_eq!(GUI_MAX_SAMPLES, 8192, "the documented ceiling");
        assert_eq!(
            clamp_scan_samples(&mut graph, GUI_MAX_SAMPLES),
            1,
            "one scan node is clamped"
        );
        assert_eq!(graph.nodes[scan].params[0], 8192.0);
        assert_eq!(
            SCAN_PARAMS[0].resolve(graph.nodes[scan].params.first().copied()),
            f64::from(GUI_MAX_SAMPLES),
            "the resolved n is the documented ceiling"
        );

        // And the plan the host compiles from the clamped graph really scans that many.
        let mut plan = graph
            .compile(&Registry::builtin())
            .expect("clamped graph compiles");
        let frame = plan.eval_frame(&c).expect("frame 0 evaluates");
        assert_eq!(frame.n, GUI_MAX_SAMPLES, "one frame's work is bounded");
        assert_eq!(
            frame.xy.len(),
            2 * GUI_MAX_SAMPLES as usize,
            "one XY pair per sample, no more"
        );
    }

    /// #74: a clamp is not a rejection — a graph already inside the ceiling keeps its
    /// params and draws the identical frame: the budget-from-context shape (`n = 0`) every
    /// showcase cue uses, a pinned 1600-sample frame, and a frame exactly at the ceiling.
    #[test]
    fn issue_74_clamp_leaves_graphs_inside_the_ceiling_untouched() {
        let c = FrameCtx::new(3, 1600, 96_000.0);
        for n in [0.0, 1600.0, f64::from(GUI_MAX_SAMPLES)] {
            let (mut graph, scan) = pinned_scan_graph(n);
            let reference = graph.clone();
            assert_eq!(
                clamp_scan_samples(&mut graph, GUI_MAX_SAMPLES),
                0,
                "n = {n} is inside the ceiling"
            );
            assert_eq!(
                graph.nodes[scan].params, reference.nodes[scan].params,
                "n = {n} unchanged"
            );
            assert_eq!(graph, reference, "nothing else in the graph is rewritten");

            let mut plain = reference.compile(&Registry::builtin()).expect("compiles");
            let mut clamped = graph.compile(&Registry::builtin()).expect("compiles");
            let want = plain.eval_frame(&c).expect("evaluates");
            let got = clamped.eval_frame(&c).expect("evaluates");
            assert_eq!(
                want.n,
                if n >= 1.0 { n as u32 } else { c.n },
                "n = {n} keeps its own frame length"
            );
            assert_eq!(got, want, "the frame is byte-identical for n = {n}");
        }
    }

    #[test]
    fn issue_90_import_paths_resolve_against_the_document_not_the_cwd() {
        // Only the file-reading importers carry a path; `import-parametric`'s text is a
        // curve spec and must never be rewritten into a filesystem path.
        for kind in [
            "import-svg",
            "import-dxf",
            "import-gcode",
            "import-mesh",
            "import-raster",
            "import-csv",
        ] {
            assert!(is_file_import_kind(kind), "{kind} reads a file");
        }
        for kind in ["import-parametric", "text", "fit", "scan", ""] {
            assert!(!is_file_import_kind(kind), "{kind} reads no file");
        }

        // A relative path is joined to the document's directory; the result is what the
        // importer reads, so it must name the same file from any CWD.
        let base = std::path::Path::new("/tmp/owb-issue-90/showcase");
        // Compare through `Path::join` so a Windows build (backslash separator) matches
        // its own native spelling of the same file.
        assert_eq!(
            resolve_import_path("assets/logo.svg", base),
            base.join("assets/logo.svg").to_string_lossy()
        );
        assert_eq!(
            resolve_import_path("../shared/logo.svg", base),
            base.join("../shared/logo.svg").to_string_lossy()
        );

        // Absolute paths already portable, an empty path (its own error names it) and an
        // empty base (a document named in the current directory) are left as written.
        for path in [
            "/opt/assets/logo.svg",
            "C:/assets/logo.svg",
            "c:\\assets\\logo.svg",
            "\\\\host\\share\\logo.svg",
            "",
        ] {
            assert_eq!(
                resolve_import_path(path, base),
                path,
                "{path:?} is absolute"
            );
        }
        assert_eq!(
            resolve_import_path("assets/logo.svg", std::path::Path::new("")),
            "assets/logo.svg"
        );

        // And the real file: resolved against the directory holding it, a path read from
        // anywhere else still imports, and the check agrees with the module's own error.
        let dir = temp_path("d");
        std::fs::create_dir_all(dir.join("assets")).expect("create the asset directory");
        let svg = dir.join("assets/logo.svg");
        std::fs::write(&svg, SVG).expect("write the temp SVG");
        let resolved = resolve_import_path("assets/logo.svg", &dir);
        assert_eq!(
            check_import("import-svg", &resolved),
            Ok(()),
            "the resolved path reads"
        );
        assert!(
            check_import("import-svg", "assets/logo.svg").is_err(),
            "the bare relative path does not (the fixture is not under the CWD)"
        );
        // The message is the module's own, so the editor and the project render agree.
        let module = ImportModule::new("import-svg", resolved.clone());
        assert_eq!(module.last_error(), None);
        let missing = dir.join("assets/missing.svg");
        let err = check_import("import-svg", &missing.to_string_lossy())
            .expect_err("a missing file must be an error");
        assert!(err.contains("cannot read"), "{err}");
        assert!(err.contains("missing.svg"), "{err}");

        // `find_import_path` is the one a loader uses: the document-relative file when it
        // exists, and for a document that carries leading components which do not (the
        // showcase, authored against the repo root, moved next to its `assets/`), the
        // longest trailing sub-path that does — so the same file is found, and nothing is
        // invented when nothing matches.
        assert_eq!(
            find_import_path("assets/logo.svg", &dir),
            resolved,
            "the document-relative path wins when the file is there"
        );
        assert_eq!(
            find_import_path("tests/data/showcase/assets/logo.svg", &dir),
            resolved,
            "a moved document still finds its own assets/ folder"
        );
        let nowhere = temp_path("empty");
        std::fs::create_dir_all(&nowhere).expect("create the empty directory");
        assert_eq!(
            find_import_path("tests/data/showcase/assets/logo.svg", &nowhere),
            nowhere
                .join("tests/data/showcase/assets/logo.svg")
                .to_string_lossy(),
            "no existing tail: the path the author meant, unresolvable"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&nowhere);
    }
}
