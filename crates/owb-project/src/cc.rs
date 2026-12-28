//! CC bindings for an oscillation: MIDI CC number → registry parameter (`docs/project.md` §1).
//!
//! The document's CC map links one MIDI control-change number to one registry parameter,
//! so a hardware controller can drive a live parameter without touching the file's cues.
//! The schema is the same as the instrument's CC-learn entry (`owb-instrument` state
//! options): a flat object `{ "cc": 74, "param_id": "xform.tx" }` with no renames.
//!
//! # Validation
//!
//! [`validate_cc_bindings`] (called from [`Oscillation::validate`](crate::Oscillation))
//! enforces the document rules:
//!
//! - `cc <= 127` (a 7-bit controller number);
//! - **CC 20–23 are reserved for the mixer** and refused (the same reservation the
//!   instrument's CC-learn path uses);
//! - `param_id` must be a **signal-class** registry id: screen/look ids only change the
//!   simulated display and are preview-only, and the `show.*` verbs are actions, not
//!   values;
//! - one CC maps to one parameter inside an oscillation (no duplicate `cc`).
//!
//! # Applying a live CC stream
//!
//! [`apply_cc_overrides`] samples the lock-free [`CcTap`] (`owb-control::midi_live`) at
//! the top of a render or audio tick. For each binding it reads the latest 7-bit value
//! seen for that CC on any MIDI channel (`0..=15`; the most recent channel wins —
//! bindings ignore the channel), maps `0..=127` linearly onto the registry spec's
//! `min..=max` (a stepped selector rounds to the nearest index) and resolves it through
//! [`owb_params::resolve`] so the range clamp applies. The id is written into the
//! caller's value map and reported only when its value changed; a tick with no new CC
//! leaves the map untouched and reports nothing.

use std::collections::BTreeMap;

use owb_control::midi_live::CcTap;
use owb_params::{ParamClass, ParamSpec};
use serde::{Deserialize, Serialize};

/// Largest MIDI control-change number (7-bit).
pub const MAX_CC: u8 = 127;

/// Control-change numbers reserved for the mixer: **CC 20–23**.
///
/// The four mixer gains use CC 20–23 in the instrument's mixer path, so a document
/// binding may not claim them.
pub const RESERVED_MIXER_CCS: [u8; 4] = [20, 21, 22, 23];

/// `true` for a control-change number reserved for the mixer (CC 20–23).
pub fn is_reserved_cc(cc: u8) -> bool {
    RESERVED_MIXER_CCS.contains(&cc)
}

/// One MIDI control change bound to one registry parameter.
///
/// The serde shape mirrors `owb_instrument::state::CcBinding` exactly: a flat object
/// with `cc` and `param_id` (snake_case, no rename), unknown fields refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CcBinding {
    /// MIDI CC number, `0..=127`; CC 20–23 are reserved for the mixer.
    pub cc: u8,
    /// Registry signal-class parameter id, e.g. `xform.tx` or `mix.xfade`.
    pub param_id: String,
}

impl CcBinding {
    /// A binding of `cc` to the signal-class parameter `param_id` (not validated).
    pub fn new(cc: u8, param_id: impl Into<String>) -> Self {
        Self {
            cc,
            param_id: param_id.into(),
        }
    }

    /// Validate this single binding; `who` prefixes every message
    /// (`oscillation "intro"`).
    ///
    /// Refuses `cc > 127`, the mixer-reserved CC 20–23, an unknown registry id and
    /// any non-signal-class id (screen/look ids are preview-only; `show.*` ids are
    /// verbs).
    pub fn validate(&self, who: &str) -> Result<(), String> {
        if self.cc > MAX_CC {
            return Err(format!(
                "{who}: cc binding: cc {} is out of range (must be <= {MAX_CC})",
                self.cc
            ));
        }
        if is_reserved_cc(self.cc) {
            return Err(format!(
                "{who}: cc binding: cc {} is reserved for the mixer (CC 20-23 are reserved)",
                self.cc
            ));
        }
        let registry = owb_params::table::registry();
        let Some(spec) = registry.get(&self.param_id) else {
            return Err(format!(
                "{who}: cc binding: param_id {:?} is not a registry parameter",
                self.param_id
            ));
        };
        if spec.class != ParamClass::Signal {
            return Err(format!(
                "{who}: cc binding: param_id {:?} is {}-class; \
                 only signal-class parameters can be bound to a CC",
                self.param_id,
                spec.class.name()
            ));
        }
        Ok(())
    }
}

/// Validate an oscillation's whole CC table: every entry valid and no duplicate `cc`
/// (one CC drives one parameter).
pub fn validate_cc_bindings(bindings: &[CcBinding], who: &str) -> Result<(), String> {
    for binding in bindings {
        binding.validate(who)?;
    }
    for (index, binding) in bindings.iter().enumerate() {
        if bindings[..index]
            .iter()
            .any(|earlier| earlier.cc == binding.cc)
        {
            return Err(format!(
                "{who}: cc binding: duplicate cc {} (one CC drives one parameter)",
                binding.cc
            ));
        }
    }
    Ok(())
}

/// Map one 7-bit CC value onto `spec`'s range and resolve it.
///
/// `0` maps to `spec.min`, `127` to `spec.max`, linear between. The result is passed
/// through [`owb_params::resolve`] (non-finite → default, clamp into `min..=max`); a
/// stepped selector is then rounded to the nearest index and resolved again, so a
/// stepped id always receives an integral value inside its index range.
fn scale_cc_value(spec: &ParamSpec, value: u8) -> f64 {
    let value = value.min(MAX_CC);
    let mapped = spec.min + (spec.max - spec.min) * f64::from(value) / f64::from(MAX_CC);
    let resolved = owb_params::resolve(spec, mapped);
    if spec.is_stepped() {
        let steps = ((resolved - spec.min) / spec.step).round();
        owb_params::resolve(spec, spec.min + steps * spec.step)
    } else {
        resolved
    }
}

/// Apply the tap's latest CC values to `values` and return the ids that changed.
///
/// For each binding, the latest 7-bit value of its `cc` on any MIDI channel
/// (`0..=15`; the most recent channel wins) is mapped linearly onto the registry
/// spec's `min..=max`, resolved through [`owb_params::resolve`] (stepped selectors
/// round to the nearest index), and written into `values` under the binding's
/// `param_id`. Only ids whose value actually changed are reported, in binding order;
/// an empty binding list — or a binding whose CC was never seen, is reserved, or names
/// an id that is not a signal-class registry parameter — leaves `values` untouched and
/// reports nothing.
///
/// The map is the caller's own copy, so the render thread and the audio thread can
/// each call this on their own map with the shared lock-free tap and no lock between
/// them.
pub fn apply_cc_overrides(
    values: &mut BTreeMap<String, f64>,
    bindings: &[CcBinding],
    tap: &CcTap,
) -> Vec<String> {
    if bindings.is_empty() {
        return Vec::new();
    }
    let registry = owb_params::table::registry();
    let mut changed = Vec::new();
    for binding in bindings {
        if binding.cc > MAX_CC || is_reserved_cc(binding.cc) {
            continue;
        }
        let Some(value) = tap.latest_any(binding.cc) else {
            continue;
        };
        let Some(spec) = registry.get(&binding.param_id) else {
            continue;
        };
        if spec.class != ParamClass::Signal {
            continue;
        }
        let resolved = scale_cc_value(spec, value);
        if values
            .get(&binding.param_id)
            .is_some_and(|current| *current == resolved)
        {
            continue;
        }
        values.insert(binding.param_id.clone(), resolved);
        changed.push(binding.param_id.clone());
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_control::midi::MidiMsg;
    use owb_graph::{Graph, Node};

    fn graph() -> Graph {
        let mut g = Graph::new();
        let text = g.add_node(Node::new("text", "text").with_text("A"));
        let fit = g.add_node(Node::new("fit", "fit"));
        let scan = g.add_node(Node::new("scan", "scan"));
        g.connect((text, 0), (fit, 0));
        g.connect((fit, 0), (scan, 0));
        g
    }

    fn cc_msg(channel: u8, cc: u8, value: u8) -> MidiMsg {
        MidiMsg::ControlChange { channel, cc, value }
    }

    // ---- serde shape ------------------------------------------------------------

    #[test]
    fn cc_binding_serde_shape_matches_the_instrument_entry() {
        // Flat snake_case fields (`cc`, `param_id`), no rename — the same JSON as the
        // instrument's state `options.cc_bindings` entry.
        let binding: CcBinding =
            serde_json::from_str(r#"{"cc":74,"param_id":"xform.tx"}"#).expect("parses");
        assert_eq!(binding, CcBinding::new(74, "xform.tx"));
        assert_eq!(
            serde_json::to_string(&binding).expect("serialises"),
            r#"{"cc":74,"param_id":"xform.tx"}"#
        );

        // A camelCase spelling and unknown fields are refused.
        let err = serde_json::from_str::<CcBinding>(r#"{"cc":74,"paramId":"xform.tx"}"#)
            .expect_err("camelCase is not the schema");
        assert!(err.to_string().contains("paramId"), "{err}");
        let err = serde_json::from_str::<CcBinding>(r#"{"cc":74,"param_id":"xform.tx","x":1}"#)
            .expect_err("unknown fields are refused");
        assert!(err.to_string().contains("`x`"), "{err}");

        // `cc` is a u8 at the serde layer; values above 127 are validation's job.
        assert!(serde_json::from_str::<CcBinding>(r#"{"cc":200,"param_id":"xform.tx"}"#).is_ok());
        assert!(serde_json::from_str::<CcBinding>(r#"{"cc":300,"param_id":"xform.tx"}"#).is_err());
    }

    // ---- validation -------------------------------------------------------------

    #[test]
    fn cc_binding_validation_refuses_reserved_out_of_range_and_unknown() {
        let who = "oscillation \"intro\"";

        // cc > 127 is out of range.
        let err = CcBinding::new(200, "xform.tx")
            .validate(who)
            .expect_err("cc 200 is not 7-bit");
        assert!(err.contains("out of range"), "{err}");
        assert!(err.contains("200"), "{err}");
        assert!(err.contains("cc binding"), "{err}");

        // CC 20-23 are reserved for the mixer, refused with the reservation named.
        for cc in [20u8, 21, 22, 23] {
            let err = CcBinding::new(cc, "xform.tx")
                .validate(who)
                .expect_err("a mixer-reserved CC must be refused");
            assert!(err.contains("reserved"), "cc {cc}: {err}");
            assert!(err.contains("mixer"), "cc {cc}: {err}");
            assert!(err.contains("CC 20-23"), "cc {cc}: {err}");
            assert!(err.contains(&cc.to_string()), "cc {cc}: {err}");
        }
        // The neighbours of the reservation stay legal for a signal parameter.
        for cc in [0u8, 19, 24, 127] {
            assert!(
                CcBinding::new(cc, "xform.tx").validate(who).is_ok(),
                "cc {cc} must be legal"
            );
        }

        // Unknown ids are refused, naming the id.
        let err = CcBinding::new(74, "xform.nope")
            .validate(who)
            .expect_err("an unknown id must be refused");
        assert!(err.contains("xform.nope"), "{err}");
        assert!(err.contains("not a registry parameter"), "{err}");
        let err = CcBinding::new(74, "")
            .validate(who)
            .expect_err("an empty id must be refused");
        assert!(err.contains("not a registry parameter"), "{err}");

        // Signal-class ids are accepted — automatable ones, the non-automatable graph
        // ids (`source.height`, `morph.mode`) and the mixer rows alike.
        for id in [
            "xform.tx",
            "motion.preset",
            "source.height",
            "morph.mode",
            "mix.gain_a",
            "mix.xfade",
            "mix.law",
        ] {
            assert!(
                CcBinding::new(74, id).validate(who).is_ok(),
                "{id} is a signal-class id"
            );
        }
    }

    #[test]
    fn cc_bindings_refuse_screen_and_verb_ids() {
        let who = "oscillation \"intro\"";
        for id in [
            "look.exposure",
            "look.bloom",
            "look.halo",
            "look.persistence",
            "look.kind",
            "render.preview_fps",
            "render.raster",
            "scan.blanking",
            "profile.kind",
        ] {
            let err = CcBinding::new(40, id)
                .validate(who)
                .expect_err("a screen-class id is preview-only");
            assert!(err.contains("screen-class"), "{id}: {err}");
            assert!(err.contains("signal-class"), "{id}: {err}");
            assert!(err.contains(id), "{id}: {err}");
        }
        for id in [
            "show.scene",
            "show.next",
            "show.prev",
            "show.go",
            "show.hold",
            "show.resume",
        ] {
            let err = CcBinding::new(40, id)
                .validate(who)
                .expect_err("a verb id is an action, not a value");
            assert!(err.contains("verb-class"), "{id}: {err}");
            assert!(err.contains("signal-class"), "{id}: {err}");
            assert!(err.contains(id), "{id}: {err}");
        }
    }

    // ---- document round-trip ----------------------------------------------------

    #[test]
    fn osc_cc_bindings_round_trip_and_old_documents_stay_byte_identical() {
        // The shipped example predates the field: it has no key and must keep none.
        let old = include_str!("../../../examples/apex-live-showcase/opener.osc");
        let osc = crate::parse_osc(old).expect("the example document parses");
        assert!(
            osc.cc_bindings.is_empty(),
            "the old document carries no bindings"
        );
        let json = crate::to_osc_json(&osc).expect("the parsed document serialises");
        assert!(
            !json.contains("\"cc_bindings\""),
            "an empty binding list must not serialise a key: {json}"
        );
        let back = crate::parse_osc(&json).expect("its own output parses");
        assert_eq!(back, osc);
        assert_eq!(
            crate::to_osc_json(&back).unwrap(),
            json,
            "serialising an old document is byte-identical run to run"
        );

        // A defaulted oscillation writes no key either.
        let plain = crate::to_osc_json(&crate::Oscillation::new("no-cc", graph())).unwrap();
        assert!(!plain.contains("\"cc_bindings\""), "{plain}");
        assert_eq!(
            crate::to_osc_json(&crate::parse_osc(&plain).unwrap()).unwrap(),
            plain
        );

        // A binding list round-trips with the instrument's exact field names.
        let mut osc = crate::Oscillation::new("intro", graph());
        osc.cc_bindings = vec![
            CcBinding::new(74, "xform.tx"),
            CcBinding::new(1, "motion.preset"),
            CcBinding::new(127, "mix.xfade"),
        ];
        let json = crate::to_osc_json(&osc).expect("the bound oscillation serialises");
        assert!(json.contains("\"cc_bindings\""), "{json}");
        assert!(json.contains("\"cc\": 74"), "{json}");
        assert!(json.contains("\"param_id\": \"xform.tx\""), "{json}");
        assert!(!json.contains("paramId"), "no camelCase rename: {json}");
        let back = crate::parse_osc(&json).expect("its own output parses");
        assert_eq!(back.cc_bindings, osc.cc_bindings);
        assert_eq!(back, osc);
        assert_eq!(crate::to_osc_json(&back).unwrap(), json);
    }

    #[test]
    fn osc_validation_refuses_bad_cc_bindings_naming_the_oscillation() {
        let mut osc = crate::Oscillation::new("intro", graph());
        osc.cc_bindings = vec![CcBinding::new(21, "xform.tx")];
        let err = osc.validate().expect_err("cc 21 is reserved for the mixer");
        assert!(err.contains("oscillation \"intro\""), "{err}");
        assert!(err.contains("reserved"), "{err}");
        assert!(err.contains("mixer"), "{err}");
        assert!(
            crate::to_osc_json(&osc).is_err(),
            "to_osc_json validates first"
        );

        // A screen-class id refuses at parse time with the oscillation named.
        let mut doc = serde_json::json!({
            "format": "owb.osc/1",
            "name": "intro",
            "graph": {
                "nodes": [
                    {"id": "t", "kind": "text", "params": [], "text": "A"},
                    {"id": "s", "kind": "scan", "params": []}
                ],
                "edges": [{"from": [0, 0], "to": [1, 0]}]
            },
            "cc_bindings": [{"cc": 40, "param_id": "look.exposure"}]
        });
        let src = serde_json::to_string(&doc).unwrap();
        let err = crate::parse_osc(&src).expect_err("a screen id is preview-only");
        assert!(err.contains("oscillation \"intro\""), "{err}");
        assert!(err.contains("look.exposure"), "{err}");
        assert!(err.contains("screen-class"), "{err}");

        // Duplicate cc in one oscillation: one CC drives one parameter.
        doc["cc_bindings"] = serde_json::json!([
            {"cc": 74, "param_id": "xform.tx"},
            {"cc": 74, "param_id": "xform.ty"}
        ]);
        let src = serde_json::to_string(&doc).unwrap();
        let err = crate::parse_osc(&src).expect_err("duplicate cc must fail");
        assert!(err.contains("duplicate cc 74"), "{err}");
        assert!(err.contains("oscillation \"intro\""), "{err}");

        // Duplicate cc across two oscillations is fine (one table per oscillation).
        let mut other = crate::Oscillation::new("verse", graph());
        other.cc_bindings = vec![CcBinding::new(74, "xform.tx")];
        let mut project = crate::Project::new("dup-ok");
        let mut intro = crate::Oscillation::new("intro", graph());
        intro.cc_bindings = vec![CcBinding::new(74, "xform.tx")];
        project.oscillations = vec![intro, other];
        project.cues = vec![crate::Cue::new("intro", 1.0, crate::Transition::cut())];
        assert!(project.validate().is_ok(), "{:?}", project.validate());

        // An unknown field inside a binding is a clean serde error.
        let mut bad_key = doc.clone();
        bad_key["cc_bindings"] = serde_json::json!([
            {"cc": 74, "param_id": "xform.tx", "bogus": 1}
        ]);
        let src = serde_json::to_string(&bad_key).unwrap();
        let err = crate::parse_osc(&src).expect_err("an unknown binding field must fail");
        assert!(err.contains("bogus"), "{err}");
    }

    // ---- apply_cc_overrides -----------------------------------------------------

    #[test]
    fn apply_cc_overrides_maps_endpoints_and_midpoint_linearly() {
        let registry = owb_params::table::registry();
        let spec = *registry
            .get("xform.tx")
            .expect("xform.tx is a registry row");
        assert_eq!((spec.min, spec.max), (-8.0, 8.0));
        let bindings = vec![CcBinding::new(74, "xform.tx")];
        let tap = CcTap::new();
        let mut values = BTreeMap::new();

        // 0 -> min.
        tap.absorb(&cc_msg(0, 74, 0));
        assert_eq!(
            apply_cc_overrides(&mut values, &bindings, &tap),
            vec!["xform.tx".to_string()]
        );
        assert_eq!(values["xform.tx"], spec.min);

        // 127 -> max.
        tap.absorb(&cc_msg(0, 74, 127));
        assert_eq!(
            apply_cc_overrides(&mut values, &bindings, &tap),
            vec!["xform.tx".to_string()]
        );
        assert_eq!(values["xform.tx"], spec.max);

        // 64 -> the linear midpoint (about 0 on -8..8), by exact formula.
        tap.absorb(&cc_msg(0, 74, 64));
        assert_eq!(
            apply_cc_overrides(&mut values, &bindings, &tap),
            vec!["xform.tx".to_string()]
        );
        let expected = spec.min + (spec.max - spec.min) * 64.0 / 127.0;
        assert_eq!(values["xform.tx"], expected);
        assert!(
            (values["xform.tx"] - 0.0).abs() < 0.1,
            "CC 64 is near the midpoint, got {}",
            values["xform.tx"]
        );

        // Re-applying the same CC value reports nothing and rewrites nothing.
        assert!(apply_cc_overrides(&mut values, &bindings, &tap).is_empty());
        assert_eq!(values["xform.tx"], expected);

        // A [0, 1] id hits the same linear rule: 64/127.
        let morph_bindings = vec![CcBinding::new(1, "morph.t")];
        let morph_tap = CcTap::new();
        morph_tap.absorb(&cc_msg(0, 1, 64));
        let mut morph_values = BTreeMap::new();
        assert_eq!(
            apply_cc_overrides(&mut morph_values, &morph_bindings, &morph_tap),
            vec!["morph.t".to_string()]
        );
        assert_eq!(morph_values["morph.t"], 64.0 / 127.0);
        assert!((morph_values["morph.t"] - 0.5).abs() < 0.01);

        // The min endpoint of a range that does not contain 0 maps exactly too.
        let gain_bindings = vec![CcBinding::new(2, "mix.gain_a")];
        let gain_tap = CcTap::new();
        gain_tap.absorb(&cc_msg(0, 2, 0));
        let mut gain_values = BTreeMap::new();
        apply_cc_overrides(&mut gain_values, &gain_bindings, &gain_tap);
        assert_eq!(gain_values["mix.gain_a"], -60.0);
        gain_tap.absorb(&cc_msg(0, 2, 127));
        apply_cc_overrides(&mut gain_values, &gain_bindings, &gain_tap);
        assert_eq!(gain_values["mix.gain_a"], 12.0);
    }

    #[test]
    fn apply_cc_overrides_reads_any_midi_channel() {
        // Bindings ignore the channel: the most recent write on any channel wins.
        let bindings = vec![CcBinding::new(74, "xform.tx")];
        let tap = CcTap::new();
        let mut values = BTreeMap::new();

        tap.absorb(&cc_msg(9, 74, 127));
        assert_eq!(
            apply_cc_overrides(&mut values, &bindings, &tap),
            vec!["xform.tx".to_string()]
        );
        assert_eq!(values["xform.tx"], 8.0);

        tap.absorb(&cc_msg(15, 74, 0));
        assert_eq!(
            apply_cc_overrides(&mut values, &bindings, &tap),
            vec!["xform.tx".to_string()]
        );
        assert_eq!(values["xform.tx"], -8.0);
    }

    #[test]
    fn apply_cc_overrides_rounds_stepped_parameters_and_clamps() {
        // `motion.preset`: stepped index 0..=13 over the 14 named presets.
        let bindings = vec![CcBinding::new(30, "motion.preset")];
        let tap = CcTap::new();
        let mut values = BTreeMap::new();

        tap.absorb(&cc_msg(0, 30, 0));
        apply_cc_overrides(&mut values, &bindings, &tap);
        assert_eq!(values["motion.preset"], 0.0);

        tap.absorb(&cc_msg(0, 30, 127));
        let changed = apply_cc_overrides(&mut values, &bindings, &tap);
        assert_eq!(changed, vec!["motion.preset".to_string()]);
        assert_eq!(values["motion.preset"], 13.0);

        // 64 -> 13 * 64 / 127 = 6.551..., rounded to the nearest index 7.
        tap.absorb(&cc_msg(0, 30, 64));
        apply_cc_overrides(&mut values, &bindings, &tap);
        assert_eq!(values["motion.preset"], 7.0);

        // Every CC value lands on an integral index inside the range (step clamp).
        for value in 0..=127u8 {
            tap.absorb(&cc_msg(0, 30, value));
            apply_cc_overrides(&mut values, &bindings, &tap);
            let got = values["motion.preset"];
            assert!(
                got.fract() == 0.0 && (0.0..=13.0).contains(&got),
                "CC {value} mapped to {got}, not an index in 0..=13"
            );
        }

        // A stepped selector whose range does not start at 0 clamps to its own min/max.
        let law_bindings = vec![CcBinding::new(31, "mix.law")];
        let law_tap = CcTap::new();
        let mut law_values = BTreeMap::new();
        law_tap.absorb(&cc_msg(0, 31, 0));
        apply_cc_overrides(&mut law_values, &law_bindings, &law_tap);
        assert_eq!(law_values["mix.law"], 0.0);
        law_tap.absorb(&cc_msg(0, 31, 127));
        apply_cc_overrides(&mut law_values, &law_bindings, &law_tap);
        assert_eq!(law_values["mix.law"], 2.0);
    }

    #[test]
    fn apply_cc_overrides_without_bindings_leaves_values_untouched() {
        let tap = CcTap::new();
        tap.absorb(&cc_msg(0, 74, 127));
        let mut values = BTreeMap::new();
        values.insert("xform.tx".to_string(), 3.5);
        values.insert("motion.preset".to_string(), 4.0);
        let before = values.clone();

        // No bindings at all: no report, no write.
        assert!(apply_cc_overrides(&mut values, &[], &tap).is_empty());
        assert_eq!(values, before);

        // Bindings whose CCs were never seen: no report, no write.
        let unseen = CcTap::new();
        let bindings = vec![CcBinding::new(74, "xform.tx"), CcBinding::new(1, "morph.t")];
        assert!(apply_cc_overrides(&mut values, &bindings, &unseen).is_empty());
        assert_eq!(values, before);

        // A seen binding whose resolved value matches the stored one is not reported.
        let mut same = BTreeMap::new();
        same.insert("xform.tx".to_string(), 8.0);
        let bindings = vec![CcBinding::new(74, "xform.tx")];
        assert!(apply_cc_overrides(&mut same, &bindings, &tap).is_empty());
        assert_eq!(same["xform.tx"], 8.0);

        // A fresh id (absent from the map) is written and reported.
        let mut fresh = BTreeMap::new();
        assert_eq!(
            apply_cc_overrides(&mut fresh, &bindings, &tap),
            vec!["xform.tx".to_string()]
        );
        assert_eq!(fresh["xform.tx"], 8.0);
    }

    #[test]
    fn apply_cc_overrides_skips_reserved_non_signal_and_unknown_bindings() {
        // Hand-built bindings that never passed validation are skipped, never applied:
        // CC 21 (reserved for the mixer), a screen-class id and an unknown id.
        let tap = CcTap::new();
        tap.absorb(&cc_msg(0, 21, 127));
        tap.absorb(&cc_msg(0, 40, 127));
        tap.absorb(&cc_msg(0, 41, 127));
        let bindings = vec![
            CcBinding::new(21, "xform.tx"),
            CcBinding::new(40, "look.exposure"),
            CcBinding::new(41, "xform.nope"),
        ];
        let mut values = BTreeMap::new();
        assert!(apply_cc_overrides(&mut values, &bindings, &tap).is_empty());
        assert!(values.is_empty());
    }
}
