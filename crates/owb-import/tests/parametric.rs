//! The `parametric` text-spec grammar.
//!
//! `owb_import::parametric::from_spec` is the one parser behind the `import-parametric`
//! graph node (spec on `Node::text`) and `owb convert`'s `.param` files (spec is the
//! file's line), so the grammar has its own contract tests here, next to the committed
//! fixture in `tests/data/parametric/`. The three generators' maths is tested in
//! `src/parametric.rs`; this file pins the *encoding*: defaults, order-independence,
//! error messages and the fixture.

use owb_core::geo::Geo;
use owb_import::parametric::{self, from_spec, MAX_SPEC_SAMPLES};

/// The committed fixture, resolved from the crate root so it works under `cargo test`.
const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/data/parametric/lissajous.param"
);

/// Total points of a one-stroke curve.
fn points(geo: &Geo) -> usize {
    geo.strokes.iter().map(|s| s.pts.len()).sum()
}

#[test]
fn parametric_spec_defaults_match_the_documented_table() {
    // A bare generator name is a complete spec: `a=1 b=2 phase=0 n=512`, etc.
    assert_eq!(
        from_spec("lissajous"),
        Ok(parametric::lissajous(1.0, 2.0, 0.0, 512))
    );
    assert_eq!(
        from_spec("harmonograph"),
        Ok(parametric::harmonograph(1.0, 2.0, 3.0, 4.0, 0.002, 2048))
    );
    assert_eq!(
        from_spec("superformula"),
        Ok(parametric::superformula(5.0, 1.0, 7.0, 7.0, 1024))
    );

    assert_eq!(points(&from_spec("lissajous").expect("ok")), 512);
    assert_eq!(points(&from_spec("harmonograph").expect("ok")), 2048);
    assert_eq!(points(&from_spec("superformula").expect("ok")), 1024);
}

#[test]
fn parametric_spec_pairs_are_order_independent_and_case_insensitive() {
    let canonical = parametric::lissajous(2.0, 3.0, 0.4, 720);
    assert_eq!(
        from_spec("lissajous a=2 b=3 phase=0.4 n=720"),
        Ok(canonical.clone())
    );
    assert_eq!(
        from_spec("  LISSAJOUS   n=720 phase=0.4 b=3 a=2  "),
        Ok(canonical.clone())
    );
    assert_eq!(
        from_spec("Lissajous B=3 A=2 Phase=0.4 N=720"),
        Ok(canonical)
    );

    // Every generator takes its own keys, in any order.
    assert_eq!(
        from_spec("harmonograph n=200 damping=0.05 f4=4 f3=3 f2=2 f1=1"),
        Ok(parametric::harmonograph(1.0, 2.0, 3.0, 4.0, 0.05, 200))
    );
    assert_eq!(
        from_spec("superformula n3=0.3 n2=0.3 n1=0.3 m=5 n=720"),
        Ok(parametric::superformula(5.0, 0.3, 0.3, 0.3, 720))
    );
}

#[test]
fn parametric_spec_fixture_is_the_documented_curve() {
    let body = std::fs::read_to_string(FIXTURE)
        .unwrap_or_else(|e| panic!("{FIXTURE} must be committed and readable: {e}"));
    assert_eq!(
        body.trim(),
        "lissajous a=2 b=3 phase=0 n=720",
        "the fixture is one documented spec line"
    );

    // A trailing newline is whitespace, not a token: the file parses as its line.
    let geo = from_spec(&body).expect("the fixture spec parses");
    assert_eq!(geo, parametric::lissajous(2.0, 3.0, 0.0, 720));
    assert_eq!(geo.strokes.len(), 1, "one-stroke curve");
    assert!(geo.strokes[0].closed, "integer a, b close the curve");
    assert_eq!(points(&geo), 720);
    for stroke in &geo.strokes {
        assert_eq!(stroke.weight, 1.0);
        assert_eq!(stroke.group, 0);
        for p in &stroke.pts {
            assert!(p.iter().all(|v| v.is_finite()), "{p:?}");
            assert_eq!(p[2], 0.0, "2D geometry");
        }
    }
}

#[test]
fn parametric_spec_errors_name_the_problem_and_never_guess() {
    let cases: [(&str, &str); 7] = [
        ("", "empty spec"),
        ("   \n\t", "empty spec"),
        ("spiral n=10", "unknown generator"),
        ("lissajous radius=2", "unknown key"),
        ("lissajous a", "key=value"),
        ("lissajous a=wide", "needs a number"),
        ("lissajous a=NaN", "finite"),
    ];
    for (spec, needle) in cases {
        let err = match from_spec(spec) {
            Ok(_) => panic!("{spec:?} must not parse"),
            Err(err) => err.to_string(),
        };
        assert!(
            err.contains(needle),
            "{spec:?}: error {err:?} must mention {needle:?}"
        );
    }

    // Unknown keys and generators say what was expected, so a user can fix the line.
    let err = from_spec("spiral n=10").unwrap_err().to_string();
    assert!(
        err.contains("lissajous") && err.contains("harmonograph") && err.contains("superformula"),
        "the generators are listed: {err}"
    );
    let err = from_spec("lissajous radius=2").unwrap_err().to_string();
    assert!(
        err.contains("a, b, phase, n"),
        "the allowed keys are listed: {err}"
    );
    let err = from_spec("harmonograph d=0.1").unwrap_err().to_string();
    assert!(
        err.contains("damping"),
        "the harmonograph key is `damping`: {err}"
    );

    // Duplicates are refused rather than silently resolved.
    let err = from_spec("lissajous a=1 a=2").unwrap_err().to_string();
    assert!(err.contains("duplicate"), "{err}");
}

#[test]
fn parametric_spec_n_is_a_bounded_whole_number() {
    // Out of range or fractional: an error, not an allocation.
    for spec in [
        "lissajous n=0",
        "lissajous n=-4",
        "lissajous n=512.5",
        "lissajous n=1e9",
    ] {
        let err = from_spec(spec).unwrap_err().to_string();
        assert!(err.contains("n must be a whole number"), "{spec}: {err}");
    }

    // The documented bound is inclusive and the generators' own `n < 3 -> 3` clamp
    // still applies to small values (it is not an error to ask for 1 point).
    let big = from_spec(&format!("superformula n={MAX_SPEC_SAMPLES}")).expect("the bound parses");
    assert_eq!(points(&big), MAX_SPEC_SAMPLES as usize);
    for n in 1..3 {
        let geo = from_spec(&format!("lissajous n={n}")).expect("small n parses");
        assert_eq!(points(&geo), 3, "n={n} is raised to 3 by the generator");
    }
}

#[test]
fn parametric_spec_is_deterministic() {
    for spec in [
        "lissajous a=2 b=3 phase=0 n=720",
        "harmonograph f1=1 f2=2 f3=3 f4=4 damping=0.02 n=400",
        "superformula m=5 n1=0.3 n2=0.3 n3=0.3 n=300",
    ] {
        assert_eq!(from_spec(spec), from_spec(spec), "{spec} must be pure");
    }
}
