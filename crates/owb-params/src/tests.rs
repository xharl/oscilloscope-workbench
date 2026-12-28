use crate::*;

static PRESETS: [&str; 3] = ["off", "sway", "spin"];
static LOOKS: [&str; 2] = ["scope", "oracle"];

static TABLE: [ParamSpec; 7] = [
    ParamSpec::new(
        "scan.samples",
        "Samples",
        "smp",
        64.0,
        8192.0,
        1600.0,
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
        "xform.tx",
        "Translate X",
        "",
        -4.0,
        4.0,
        0.0,
        0.01,
        ParamClass::Signal,
        false,
    ),
    ParamSpec::new(
        "look.exposure",
        "Exposure",
        "",
        0.1,
        8.0,
        3.6,
        0.01,
        ParamClass::Screen,
        false,
    ),
    ParamSpec::stepped(
        "motion.preset",
        "Motion",
        "",
        &PRESETS,
        0,
        ParamClass::Signal,
        true,
    ),
    ParamSpec::stepped(
        "look.kind",
        "Look",
        "",
        &LOOKS,
        0,
        ParamClass::Screen,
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
        ParamClass::Screen,
        false,
    ),
];

fn registry() -> Registry {
    Registry::new(&TABLE).expect("the test table is valid")
}

fn base() -> ParamSpec {
    ParamSpec::new(
        "scan.samples",
        "Samples",
        "smp",
        64.0,
        8192.0,
        1600.0,
        1.0,
        ParamClass::Signal,
        true,
    )
}

fn ids(it: impl Iterator<Item = &'static ParamSpec>) -> Vec<&'static str> {
    it.map(|s| s.id).collect()
}

// ------------------------------------------------------------------ registry

#[test]
fn valid_table_builds_and_looks_up() {
    let r = registry();
    assert_eq!(r.len(), 7);
    assert_eq!(r.specs().len(), 7);
    assert!(!r.is_empty());

    let s = r.get("scan.samples").expect("entry exists");
    assert_eq!(s.label, "Samples");
    assert_eq!(s.unit, "smp");
    assert_eq!(
        (s.min, s.max, s.default, s.step),
        (64.0, 8192.0, 1600.0, 1.0)
    );
    assert_eq!(s.class, ParamClass::Signal);
    assert!(s.automatable);

    assert!(r.get("scan.nope").is_none());
    assert!(r.get("scan.samples ").is_none());
}

#[test]
fn iter_is_table_order() {
    assert_eq!(
        ids(registry().iter()),
        [
            "scan.samples",
            "xform.sx",
            "xform.tx",
            "look.exposure",
            "motion.preset",
            "look.kind",
            "show.next"
        ]
    );
}

#[test]
fn by_class_splits_signal_and_screen() {
    let r = registry();
    assert_eq!(
        ids(r.by_class(ParamClass::Signal)),
        ["scan.samples", "xform.sx", "xform.tx", "motion.preset"]
    );
    assert_eq!(
        ids(r.by_class(ParamClass::Screen)),
        ["look.exposure", "look.kind", "show.next"]
    );
}

#[test]
fn host_params_instrument_is_signal_and_automatable() {
    let r = registry();
    let host = ids(r.host_params_instrument());
    assert_eq!(host, ["scan.samples", "xform.sx", "motion.preset"]);
    // A non-automatable signal entry is not a host param...
    assert!(!host.contains(&"xform.tx"));
    // ...and a screen entry never is.
    assert!(!host.contains(&"look.exposure"));
    for s in r.host_params_instrument() {
        assert_eq!(s.class, ParamClass::Signal);
        assert!(s.automatable);
    }
}

#[test]
fn host_params_show_is_the_show_prefix_only() {
    let r = registry();
    assert_eq!(ids(r.host_params_show()), ["show.next"]);
}

#[test]
fn empty_table_is_valid() {
    static EMPTY: [ParamSpec; 0] = [];
    let r = Registry::new(&EMPTY).expect("an empty table validates");
    assert!(r.is_empty());
    assert_eq!(r.len(), 0);
    assert_eq!(r.iter().count(), 0);
    assert!(r.get("scan.samples").is_none());
}

// --------------------------------------------------------------------- kinds

#[test]
fn kind_is_derived_from_discrete() {
    let r = registry();
    let samples = r.get("scan.samples").unwrap();
    assert_eq!(samples.kind(), ParamKind::Continuous);
    assert!(!samples.is_stepped());
    assert_eq!(samples.discrete, None);

    let preset = r.get("motion.preset").unwrap();
    assert_eq!(preset.kind(), ParamKind::Stepped(3));
    assert!(preset.is_stepped());
    assert_eq!(preset.discrete, Some(&PRESETS[..]));
}

#[test]
fn stepped_constructor_derives_the_index_range() {
    let s = ParamSpec::stepped(
        "motion.preset",
        "Motion",
        "",
        &PRESETS,
        1,
        ParamClass::Signal,
        true,
    );
    assert_eq!(s.min, 0.0);
    assert_eq!(s.max, 2.0);
    assert_eq!(s.step, 1.0);
    assert_eq!(s.default, 1.0);
    assert_eq!(s.discrete, Some(&PRESETS[..]));
    assert_eq!(s.kind(), ParamKind::Stepped(3));
}

// ------------------------------------------------------------------- resolving

#[test]
fn resolve_clamps_and_defaults() {
    let r = registry();
    let samples = r.get("scan.samples").unwrap();
    assert_eq!(resolve(samples, 10000.0), 8192.0);
    assert_eq!(resolve(samples, 1.0), 64.0);
    assert_eq!(resolve(samples, 1600.0), 1600.0);
    assert_eq!(resolve(samples, f64::NAN), 1600.0);
    assert_eq!(resolve(samples, f64::INFINITY), 1600.0);
    assert_eq!(resolve(samples, f64::NEG_INFINITY), 1600.0);
    // The method is the same rule.
    assert_eq!(samples.resolve(12345.0), 8192.0);
    assert_eq!(samples.resolve(f64::NAN), 1600.0);

    // Signed scale: negative values are legal (mirror) and clamp both ways.
    let sx = r.get("xform.sx").unwrap();
    assert_eq!(resolve(sx, -3.0), -3.0);
    assert_eq!(resolve(sx, -9.5), -8.0);
    assert_eq!(resolve(sx, 9.5), 8.0);
    assert_eq!(resolve(sx, 0.0), 0.0);

    // Stepped params resolve to a clamped index (0..=2 here).
    let preset = r.get("motion.preset").unwrap();
    assert_eq!(resolve(preset, 99.0), 2.0);
    assert_eq!(resolve(preset, -1.0), 0.0);
    assert_eq!(resolve(preset, f64::NAN), 0.0);
}

// ------------------------------------------------------------------ validation

#[test]
fn malformed_ids_are_rejected() {
    for id in [
        "",
        "scan",
        "Scan.samples",
        "scan.",
        ".scan",
        "scan..samples",
        "scan.Samples",
        "scan.sam-ples",
        "1scan.samples",
        " scan.x",
        "scan.x ",
    ] {
        let mut s = base();
        s.id = id;
        assert_eq!(
            validate(&[s]),
            Err(RegistryError::MalformedId { id: id.to_string() }),
            "id {id:?}"
        );
    }
}

#[test]
fn well_formed_ids_are_accepted() {
    for id in [
        "scan.samples",
        "xform.sh_xy",
        "motion.preset",
        "show.next",
        "a.b_c.d9",
    ] {
        let mut s = base();
        s.id = id;
        assert_eq!(validate(&[s]), Ok(()), "id {id:?}");
    }
}

#[test]
fn duplicate_ids_are_rejected() {
    let a = base();
    let b = ParamSpec::new(
        "xform.tx",
        "Translate X",
        "",
        -4.0,
        4.0,
        0.0,
        0.01,
        ParamClass::Signal,
        true,
    );
    assert_eq!(
        validate(&[a, a]),
        Err(RegistryError::DuplicateId {
            id: "scan.samples".into()
        })
    );
    assert_eq!(validate(&[a, b]), Ok(()));
}

#[test]
fn non_finite_numbers_are_rejected() {
    let mut s = base();
    s.min = f64::NAN;
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::NonFinite {
            id: "scan.samples".into(),
            field: "min"
        })
    );

    let mut s = base();
    s.max = f64::INFINITY;
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::NonFinite {
            id: "scan.samples".into(),
            field: "max"
        })
    );

    let mut s = base();
    s.default = f64::NAN;
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::NonFinite {
            id: "scan.samples".into(),
            field: "default"
        })
    );

    let mut s = base();
    s.step = f64::NAN;
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::NonFinite {
            id: "scan.samples".into(),
            field: "step"
        })
    );
}

#[test]
fn empty_ranges_are_rejected() {
    let mut s = base();
    s.min = 10.0;
    s.max = 10.0;
    s.default = 10.0;
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::EmptyRange {
            id: "scan.samples".into(),
            min: 10.0,
            max: 10.0
        })
    );

    let mut s = base();
    s.min = 20.0;
    s.max = 10.0;
    s.default = 15.0;
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::EmptyRange {
            id: "scan.samples".into(),
            min: 20.0,
            max: 10.0
        })
    );
}

#[test]
fn defaults_outside_the_range_are_rejected() {
    let mut s = base();
    s.default = 9000.0;
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::DefaultOutOfRange {
            id: "scan.samples".into(),
            default: 9000.0,
            min: 64.0,
            max: 8192.0
        })
    );

    let mut s = base();
    s.default = 0.0;
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::DefaultOutOfRange {
            id: "scan.samples".into(),
            default: 0.0,
            min: 64.0,
            max: 8192.0
        })
    );
}

#[test]
fn non_positive_steps_are_rejected() {
    let mut s = base();
    s.step = 0.0;
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::NonPositiveStep {
            id: "scan.samples".into(),
            step: 0.0
        })
    );

    let mut s = base();
    s.step = -0.5;
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::NonPositiveStep {
            id: "scan.samples".into(),
            step: -0.5
        })
    );
}

#[test]
fn automatable_screen_or_verb_entries_are_rejected() {
    let mut s = base();
    s.class = ParamClass::Screen;
    s.automatable = true;
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::AutomatableNonSignal {
            id: "scan.samples".into()
        })
    );

    let mut s = base();
    s.class = ParamClass::Verb;
    s.automatable = true;
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::AutomatableNonSignal {
            id: "scan.samples".into()
        })
    );

    // The same entry with automatable = false is a valid screen spec.
    let mut s = base();
    s.class = ParamClass::Screen;
    s.automatable = false;
    assert_eq!(validate(&[s]), Ok(()));

    // ...and a valid verb spec.
    let mut s = base();
    s.class = ParamClass::Verb;
    s.automatable = false;
    assert_eq!(validate(&[s]), Ok(()));
}

#[test]
fn stepped_entries_must_start_at_index_zero() {
    let s = ParamSpec {
        min: 1.0,
        max: 3.0,
        default: 1.0,
        discrete: Some(&PRESETS),
        ..base()
    };
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::SteppedMinNotZero {
            id: "scan.samples".into(),
            min: 1.0
        })
    );
}

#[test]
fn stepped_ranges_must_be_an_integral_number_of_steps() {
    let s = ParamSpec {
        min: 0.0,
        max: 2.5,
        default: 0.0,
        discrete: Some(&PRESETS),
        ..base()
    };
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::SteppedRange {
            id: "scan.samples".into(),
            min: 0.0,
            max: 2.5,
            step: 1.0
        })
    );
}

#[test]
fn stepped_values_must_match_the_range() {
    // Range 0..=4 with step 1 implies 5 values; only 3 are listed.
    let s = ParamSpec {
        min: 0.0,
        max: 4.0,
        default: 0.0,
        discrete: Some(&PRESETS),
        ..base()
    };
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::SteppedValues {
            id: "scan.samples".into(),
            values: 3,
            expected: 5
        })
    );

    // The matching range validates.
    let s = ParamSpec {
        min: 0.0,
        max: 2.0,
        default: 2.0,
        discrete: Some(&PRESETS),
        ..base()
    };
    assert_eq!(validate(&[s]), Ok(()));
}

#[test]
fn stepped_defaults_must_be_integral_indices() {
    let s = ParamSpec {
        min: 0.0,
        max: 2.0,
        default: 0.5,
        discrete: Some(&PRESETS),
        ..base()
    };
    assert_eq!(
        validate(&[s]),
        Err(RegistryError::SteppedDefault {
            id: "scan.samples".into(),
            default: 0.5
        })
    );
}

#[test]
fn registry_new_propagates_the_first_error() {
    static BAD: [ParamSpec; 2] = [
        ParamSpec::new(
            "scan.samples",
            "Samples",
            "smp",
            64.0,
            8192.0,
            1600.0,
            1.0,
            ParamClass::Signal,
            true,
        ),
        ParamSpec::new(
            "scan.samples",
            "Samples again",
            "smp",
            64.0,
            8192.0,
            1600.0,
            1.0,
            ParamClass::Signal,
            true,
        ),
    ];
    assert_eq!(
        Registry::new(&BAD).unwrap_err(),
        RegistryError::DuplicateId {
            id: "scan.samples".into()
        }
    );
}

#[test]
fn errors_display_the_id() {
    let mut s = base();
    s.step = 0.0;
    let e = validate(&[s]).unwrap_err();
    assert!(e.to_string().contains("scan.samples"));
    assert!(e.to_string().contains("step"));

    // Every error is displayable (and mentions the id).
    let errs = [
        RegistryError::MalformedId { id: "x.y".into() },
        RegistryError::NonFinite {
            id: "x.y".into(),
            field: "min",
        },
        RegistryError::EmptyRange {
            id: "x.y".into(),
            min: 1.0,
            max: 0.0,
        },
        RegistryError::DefaultOutOfRange {
            id: "x.y".into(),
            default: 2.0,
            min: 0.0,
            max: 1.0,
        },
        RegistryError::SteppedMinNotZero {
            id: "x.y".into(),
            min: 1.0,
        },
        RegistryError::SteppedRange {
            id: "x.y".into(),
            min: 0.0,
            max: 2.5,
            step: 1.0,
        },
        RegistryError::SteppedValues {
            id: "x.y".into(),
            values: 2,
            expected: 3,
        },
        RegistryError::SteppedDefault {
            id: "x.y".into(),
            default: 0.5,
        },
        RegistryError::AutomatableNonSignal { id: "x.y".into() },
    ];
    for e in errs {
        assert!(e.to_string().contains("x.y"));
    }
}

// ---------------------------------------------------------------------- serde

#[test]
fn specs_serialise_to_json() {
    let r = registry();
    let v = serde_json::to_value(r.get("motion.preset").unwrap()).unwrap();
    assert_eq!(v["id"], "motion.preset");
    assert_eq!(v["class"], "signal");
    assert_eq!(v["automatable"], true);
    assert_eq!(v["min"], 0.0);
    assert_eq!(v["max"], 2.0);
    assert_eq!(v["discrete"][0], "off");
    assert_eq!(v["discrete"][2], "spin");

    let v = serde_json::to_value(r.get("look.exposure").unwrap()).unwrap();
    assert_eq!(v["class"], "screen");
    assert!(v["discrete"].is_null());
}

#[test]
fn class_and_kind_round_trip() {
    assert_eq!(
        serde_json::to_string(&ParamClass::Signal).unwrap(),
        "\"signal\""
    );
    assert_eq!(
        serde_json::to_string(&ParamClass::Screen).unwrap(),
        "\"screen\""
    );
    let c: ParamClass = serde_json::from_str("\"screen\"").unwrap();
    assert_eq!(c, ParamClass::Screen);
    assert_eq!(ParamClass::Signal.name(), "signal");
    assert_eq!(ParamClass::Screen.to_string(), "screen");

    assert_eq!(
        serde_json::to_string(&ParamKind::Continuous).unwrap(),
        "\"continuous\""
    );
    assert_eq!(
        serde_json::to_string(&ParamKind::Stepped(3)).unwrap(),
        "{\"stepped\":3}"
    );
    let k: ParamKind = serde_json::from_str("{\"stepped\":3}").unwrap();
    assert_eq!(k, ParamKind::Stepped(3));
}

// ----------------------------------------------------------------------- table

use crate::table::{self, TABLE as PARAM_TABLE};

/// Every `owb-graph` module `ParamSpec` as of — (module kind, param name,
/// registry id, min, max, default) copied from the `*_PARAMS` statics in
/// `crates/owb-graph/src/modules.rs`. s1-03 replaces this list with the live
/// cross-crate check (`owb-graph` depends on `owb-params`).
static MODULE_PARAMS: &[(&str, &str, &str, f64, f64, f64)] = &[
    ("text", "height", "source.height", 0.01, 64.0, 1.0),
    ("fit", "margin", "fit.margin", 0.0, 0.5, 0.08),
    ("transform", "tx", "xform.tx", -8.0, 8.0, 0.0),
    ("transform", "ty", "xform.ty", -8.0, 8.0, 0.0),
    ("transform", "rot_deg", "xform.rz", -3600.0, 3600.0, 0.0),
    ("resample", "max_step", "resample.max_step", 1e-4, 8.0, 0.01),
    ("morph", "mode", "morph.mode", 0.0, 2.0, 1.0),
    ("scan", "n", "scan.samples", 0.0, 65536.0, 0.0),
    ("scan", "order", "scan.order", 0.0, 1.0, 0.0),
    ("scan", "allocation", "scan.budget", 0.0, 2.0, 0.0),
    ("scan", "blanking", "scan.blanking", 0.0, 1.0, 0.0),
    (
        "scan",
        "blank_samples",
        "scan.blank_samples",
        0.0,
        64.0,
        2.0,
    ),
    ("warp-bend", "amount", "warp.amount", -4.0, 4.0, 0.0),
    ("warp-bend", "axis", "warp.axis", 0.0, 2.0, 0.0),
    ("warp-twist", "amount", "warp.amount", -4.0, 4.0, 0.0),
    ("warp-twist", "axis", "warp.axis", 0.0, 2.0, 0.0),
    ("warp-taper", "amount", "warp.amount", -4.0, 4.0, 0.0),
    ("warp-taper", "axis", "warp.axis", 0.0, 2.0, 0.0),
    ("warp-spherize", "amount", "warp.amount", -4.0, 4.0, 0.0),
    ("hatch", "spacing", "hatch.spacing", 1e-4, 8.0, 0.05),
    ("hatch", "angle_deg", "hatch.angle_deg", -180.0, 180.0, 0.0),
    ("select-group", "group", "select.group", 0.0, 65535.0, 0.0),
];

/// Module params whose registry entry deliberately differs because a later decision
/// already moved the value: (kind, param, id, registry min, max, default).
static MODULE_PARAMS_CHANGED: &[(&str, &str, &str, f64, f64, f64)] = &[
    // The module says 0.01..8 (default 1); D22 (mirror = signed scale) widens the
    // registry to −8..8. S2b-01 widens the module spec.
    ("transform", "sx", "xform.sx", -8.0, 8.0, 1.0),
    ("transform", "sy", "xform.sy", -8.0, 8.0, 1.0),
    // The module defaults to 0.5; §4.3 makes morph.t = 0 the "no morph" default.
    ("morph", "t", "morph.t", 0.0, 1.0, 0.0),
];

#[test]
fn built_in_table_is_valid_and_counted_by_class() {
    let r = table::registry();
    assert_eq!(PARAM_TABLE.len(), 62);
    assert_eq!(r.len(), 62);
    assert_eq!(r.by_class(ParamClass::Signal).count(), 47);
    assert_eq!(r.by_class(ParamClass::Screen).count(), 9);
    assert_eq!(r.by_class(ParamClass::Verb).count(), 6);
    // The three classes partition the table.
    let total = r.by_class(ParamClass::Signal).count()
        + r.by_class(ParamClass::Screen).count()
        + r.by_class(ParamClass::Verb).count();
    assert_eq!(total, r.len());
}

#[test]
fn every_module_param_is_mirrored_with_equal_numbers() {
    let r = table::registry();
    for &(kind, name, id, min, max, default) in MODULE_PARAMS {
        let spec = r
            .get(id)
            .unwrap_or_else(|| panic!("{kind}.{name}: registry entry {id} missing"));
        assert_eq!(
            (spec.min, spec.max, spec.default),
            (min, max, default),
            "{kind}.{name} -> {id}"
        );
    }
    // The changed params still exist and carry the decided numbers; their ids are
    // not in the verbatim list (no double accounting).
    for &(kind, name, id, min, max, default) in MODULE_PARAMS_CHANGED {
        let spec = r
            .get(id)
            .unwrap_or_else(|| panic!("{kind}.{name}: registry entry {id} missing"));
        assert_eq!(
            (spec.min, spec.max, spec.default),
            (min, max, default),
            "{kind}.{name} -> {id}"
        );
        assert!(!MODULE_PARAMS.iter().any(|(_, _, i, ..)| *i == id));
    }
}

#[test]
fn stepped_value_orders_are_pinned() {
    let r = table::registry();
    let list = |id: &str| r.get(id).unwrap().discrete.expect("stepped entry");
    assert_eq!(
        list("motion.preset"),
        [
            "off", "sway", "spin_x", "spin_y", "spin_z", "tumble", "orbit", "bob", "pulse", "roll",
            "flip_x", "flip_y", "wobble", "custom"
        ]
    );
    assert_eq!(list("cam.mode"), ["ortho", "persp"]);
    assert_eq!(list("inst.pitch_mode"), ["free", "frame_locked"]);
    assert_eq!(list("warp.axis"), ["x", "y", "z"]);
    assert_eq!(list("warp.kind"), ["bend", "twist", "taper", "spherize"]);
    assert_eq!(list("scan.order"), ["solve", "preserve"]);
    assert_eq!(list("scan.budget"), ["length", "time_weight", "uniform"]);
    assert_eq!(list("morph.mode"), ["pair", "auto", "single"]);
    assert_eq!(list("mix.law"), ["linear", "equal_power", "smooth"]);
    assert_eq!(list("look.kind"), ["scope", "oracle"]);
    assert_eq!(list("scan.blanking"), ["hard_jump", "z_blank"]);
    assert_eq!(
        list("profile.kind"),
        [
            "ideal-dc",
            "ac-soundcard-15.9hz",
            "tek-2205-like",
            "vectrex-like",
            "dso-xy-like"
        ]
    );
    assert_eq!(
        list("render.raster"),
        ["256", "384", "448", "512", "640", "768"]
    );
    assert_eq!(list("show.scene").len(), 16);

    // Defaults are pinned indices.
    let idx = |id: &str| r.get(id).unwrap().default;
    assert_eq!(idx("motion.preset"), 0.0); // off
    assert_eq!(idx("cam.mode"), 0.0); // ortho
    assert_eq!(idx("inst.pitch_mode"), 0.0); // free
    assert_eq!(idx("warp.axis"), 0.0); // x
    assert_eq!(idx("warp.kind"), 0.0); // bend
    assert_eq!(idx("scan.order"), 0.0); // solve
    assert_eq!(idx("scan.budget"), 0.0); // length
    assert_eq!(idx("morph.mode"), 1.0); // auto (matches the module default)
    assert_eq!(idx("mix.law"), 2.0); // smooth
    assert_eq!(idx("look.kind"), 0.0); // scope
    assert_eq!(idx("scan.blanking"), 0.0); // hard_jump
    assert_eq!(idx("profile.kind"), 0.0); // ideal-dc
    assert_eq!(idx("render.raster"), 3.0); // 512
    assert_eq!(idx("show.scene"), 0.0);

    // Every stepped entry's default index names a real, non-empty value.
    for s in r.iter().filter(|s| s.is_stepped()) {
        let values = s.discrete.unwrap();
        let i = s.default.round() as usize;
        assert!(i < values.len(), "{}: default {i} out of range", s.id);
        assert!(!values[i].is_empty(), "{}: empty value name", s.id);
    }
}

#[test]
fn host_param_sets_follow_the_class_rules() {
    let r = table::registry();
    let inst = ids(r.host_params_instrument());
    // Only signal ∧ automatable entries...
    for s in r.host_params_instrument() {
        assert_eq!(s.class, ParamClass::Signal);
        assert!(s.automatable);
    }
    // ...so screen, verb and Scene-state entries are out.
    for id in [
        "look.exposure",
        "look.bloom",
        "look.halo",
        "look.persistence",
        "look.kind",
        "render.raster",
        "render.preview_fps",
        "profile.kind",
        "scan.blanking",
        "morph.mode",
        "source.height",
    ] {
        assert!(
            !inst.contains(&id),
            "{id} must not be an instrument host param"
        );
    }
    assert!(!inst.iter().any(|id| id.starts_with("show.")));

    // The decided host params are in: morph.t, the stepped signals, the 3D stack.
    for id in [
        "morph.t",
        "motion.preset",
        "motion.amp",
        "xform.rx",
        "xform.tz",
        "xform.sz",
        "xform.sh_xy",
        "cam.mode",
        "cam.yaw",
        "cam.fov",
        "cam.ortho_h",
        "warp.kind",
        "warp.axis",
        "scan.samples",
        "inst.gain",
        "inst.pitch_mode",
    ] {
        assert!(inst.contains(&id), "{id} must be an instrument host param");
    }
    // 47 signal entries minus the two Scene-state (non-automatable) ones and the four
    // mix.* mixer ids (registry signal params, not CLAP instrument host params).
    assert_eq!(inst.len(), 41);

    // The show plugin's host params are exactly the six show verbs.
    let show = ids(r.host_params_show());
    assert_eq!(
        show,
        [
            "show.scene",
            "show.next",
            "show.prev",
            "show.go",
            "show.hold",
            "show.resume"
        ]
    );
    for s in r.host_params_show() {
        assert_eq!(s.class, ParamClass::Verb);
        assert!(!s.automatable);
    }
}

#[test]
fn table_spot_checks() {
    let r = table::registry();
    let spec = |id: &str| *r.get(id).unwrap();
    assert_eq!(
        (
            spec("look.exposure").min,
            spec("look.exposure").max,
            spec("look.exposure").default
        ),
        (0.5, 6.0, 3.6)
    );
    assert_eq!(
        (
            spec("xform.sx").min,
            spec("xform.sx").max,
            spec("xform.sx").default
        ),
        (-8.0, 8.0, 1.0)
    );
    assert_eq!(
        (
            spec("morph.t").min,
            spec("morph.t").max,
            spec("morph.t").default
        ),
        (0.0, 1.0, 0.0)
    );
    assert_eq!(spec("cam.fov").default, 50.0);
    assert_eq!(spec("cam.dist").default, 5.0);
    assert_eq!(spec("cam.ortho_h").default, 1.0);
    assert_eq!(spec("inst.gain").default, 0.8);
    assert_eq!(spec("motion.amp").default, 0.10);
    assert_eq!(spec("motion.period_beats").default, 2.0);
    assert_eq!(
        (
            spec("scan.samples").min,
            spec("scan.samples").max,
            spec("scan.samples").default
        ),
        (0.0, 65536.0, 0.0)
    );

    // The four mixer rows: dB gains with the −60 off detent, the fader, the law.
    for id in ["mix.gain_a", "mix.gain_b"] {
        let s = spec(id);
        assert_eq!(
            (s.min, s.max, s.default, s.step),
            (-60.0, 12.0, 0.0, 0.1),
            "{id}"
        );
        assert_eq!(s.unit, "dB", "{id}");
        assert_eq!(s.class, ParamClass::Signal, "{id}");
        assert!(s.automatable, "{id}");
        assert_eq!(s.discrete, None, "{id}");
    }
    assert_eq!(spec("mix.gain_a").label, "A gain");
    assert_eq!(spec("mix.gain_b").label, "B gain");
    let xfade = spec("mix.xfade");
    assert_eq!(xfade.label, "Crossfade");
    assert_eq!(xfade.unit, "");
    assert_eq!(
        (xfade.min, xfade.max, xfade.default, xfade.step),
        (0.0, 1.0, 0.0, 0.01)
    );
    assert_eq!(xfade.class, ParamClass::Signal);
    assert!(xfade.automatable);
    assert_eq!(xfade.discrete, None);
    let law = spec("mix.law");
    assert_eq!(law.label, "Crossfade law");
    assert_eq!(law.unit, "");
    assert_eq!(
        (law.min, law.max, law.default, law.step),
        (0.0, 2.0, 2.0, 1.0)
    );
    assert_eq!(law.class, ParamClass::Signal);
    assert!(law.automatable);
    assert_eq!(law.discrete, Some(&["linear", "equal_power", "smooth"][..]));

    // Verb class serialises as "verb" and round-trips.
    assert_eq!(
        serde_json::to_string(&ParamClass::Verb).unwrap(),
        "\"verb\""
    );
    let c: ParamClass = serde_json::from_str("\"verb\"").unwrap();
    assert_eq!(c, ParamClass::Verb);
    assert_eq!(ParamClass::Verb.name(), "verb");
}
