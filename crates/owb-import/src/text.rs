//! Hershey single-stroke text — the classic oscilloscope look (`import-text`).
//!
//! # Font data
//!
//! The vendored font is `crates/owb-import/data/hershey/futural.json` (Hershey
//! Sans 1-stroke, a.k.a. *futural*), embedded with [`include_str!`] and parsed
//! once into a [`Font`]. Provenance, source URL and the public-domain statement
//! live in the `provenance` object at the top of that file.
//!
//! JSON schema:
//!
//! ```json
//! {
//! "name": "futural",
//! "cap_height": 21,       // design cap height, glyph units (baseline -> cap top)
//! "ascender": 25,         // tallest ink ('#', '$', brackets); informational
//! "descender": -7,        // lowest ink ('g', 'p', ','); informational
//! "line_height": 34,      // baseline-to-baseline distance, glyph units
//! "provenance": { "...": "free-form attribution; ignored by the loader" },
//! "glyphs": {
//! "A": { "advance": 18, "strokes": [[12, 21, 4, 0], [12, 21, 20, 0], [7, 7, 17, 7]] },
//! " ": { "advance": 12, "strokes": [] }
//! }
//! }
//! ```
//!
//! * `glyphs` maps a single character to its metric and its ink.
//! * `advance` is the pen advance in glyph units (cap height = `cap_height`).
//! * `strokes` is one flat `[x0, y0, x1, y1, …]` array per polyline — one
//! polyline becomes one [`Stroke`](owb_core::geo::Stroke). A glyph with no
//! strokes is blank (space) and only advances the pen.
//! * Coordinates are in the classic Hershey integer grid: x grows right from the
//! glyph origin, y grows **up** from the baseline, cap height 21, descender −7.
//!
//! # Layout
//!
//! The pen starts at `(0, 0)`. Each glyph is drawn at the pen, then the pen
//! advances by `advance`. `\n` returns the pen to `x = 0` and drops it by
//! `line_height`; `\r` is ignored; `\t` advances four spaces. Space advances
//! without emitting strokes. The whole block is scaled by
//! `opts.height / cap_height`, so the cap height of the output equals
//! `opts.height` (`hershey("A")` is exactly `opts.height` tall).
//!
//! Every stroke is group `0`, weight `1.0`, open, `z = 0`, and ids are handed
//! out sequentially from 0, so the result is deterministic.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use owb_core::geo::GeoBuilder;

use crate::{ImportError, ImportOptions, ImportResult};

/// Vendored font, see the module docs for the schema and the provenance note.
const FONT_JSON: &str = include_str!("../data/hershey/futural.json");

/// A tab is worth this many spaces.
const TAB_SPACES: f64 = 4.0;

/// One glyph: its metric and its ink, in glyph units.
#[derive(Debug, Clone)]
struct Glyph {
    /// Pen advance after drawing the glyph.
    advance: f64,
    /// One polyline per stroke (`y` up from the baseline).
    strokes: Vec<Vec<[f64; 2]>>,
}

/// A parsed single-stroke font.
#[derive(Debug)]
struct Font {
    /// Distance from the baseline to the top of a capital letter.
    cap_height: f64,
    /// Baseline-to-baseline distance for `\n`.
    line_height: f64,
    glyphs: BTreeMap<char, Glyph>,
}

impl Font {
    fn glyph(&self, c: char) -> Option<&Glyph> {
        self.glyphs.get(&c)
    }

    /// Advance for a single space; falls back to 0.4 × cap height if the font
    /// ships no space glyph.
    fn space_advance(&self) -> f64 {
        self.glyph(' ').map_or(0.4 * self.cap_height, |g| g.advance)
    }
}

/// Parse the embedded JSON font. Errors are strings; the caller turns them into
/// an [`ImportError`]. Nothing here can panic on malformed data.
fn parse_font(src: &str) -> Result<Font, String> {
    use serde_json::Value;

    fn number(v: &Value, what: &str) -> Result<f64, String> {
        v.as_f64()
            .filter(|x| x.is_finite())
            .ok_or_else(|| format!("hershey font: `{what}` must be a finite number"))
    }

    let root: Value =
        serde_json::from_str(src).map_err(|e| format!("hershey font: invalid JSON: {e}"))?;

    let cap_height = number(
        root.get("cap_height")
            .ok_or("hershey font: missing `cap_height`")?,
        "cap_height",
    )?;
    if cap_height <= 0.0 {
        return Err("hershey font: `cap_height` must be positive".to_string());
    }
    let line_height = number(
        root.get("line_height")
            .ok_or("hershey font: missing `line_height`")?,
        "line_height",
    )?;
    if line_height <= 0.0 {
        return Err("hershey font: `line_height` must be positive".to_string());
    }

    let glyphs_json = root
        .get("glyphs")
        .and_then(Value::as_object)
        .ok_or("hershey font: missing `glyphs` object")?;

    let mut glyphs = BTreeMap::new();
    for (key, entry) in glyphs_json {
        // Only single-character keys are glyphs; anything else is metadata.
        let mut chars = key.chars();
        let Some(ch) = chars.next() else { continue };
        if chars.next().is_some() {
            continue;
        }

        let advance = number(
            entry
                .get("advance")
                .ok_or_else(|| format!("hershey font: glyph {key:?} has no `advance`"))?,
            "advance",
        )?;
        if advance < 0.0 {
            return Err(format!(
                "hershey font: glyph {key:?} has a negative advance"
            ));
        }

        let strokes_json = entry
            .get("strokes")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("hershey font: glyph {key:?} has no `strokes` array"))?;

        let mut strokes = Vec::with_capacity(strokes_json.len());
        for stroke in strokes_json {
            let flat = stroke
                .as_array()
                .ok_or_else(|| format!("hershey font: glyph {key:?} has a non-array stroke"))?;
            if flat.len() % 2 != 0 {
                return Err(format!(
                    "hershey font: glyph {key:?} has a stroke with an odd coordinate count"
                ));
            }
            let mut pts = Vec::with_capacity(flat.len() / 2);
            for pair in flat.chunks_exact(2) {
                pts.push([number(&pair[0], "x")?, number(&pair[1], "y")?]);
            }
            // A single point has no length; drop it rather than emit a degenerate stroke.
            if pts.len() >= 2 {
                strokes.push(pts);
            }
        }

        glyphs.insert(ch, Glyph { advance, strokes });
    }

    if glyphs.is_empty() {
        return Err("hershey font: no glyphs".to_string());
    }

    Ok(Font {
        cap_height,
        line_height,
        glyphs,
    })
}

/// The font, parsed on first use (deterministic: one static parse, no I/O).
fn font() -> Result<&'static Font, ImportError> {
    static FONT: OnceLock<Result<Font, String>> = OnceLock::new();
    FONT.get_or_init(|| parse_font(FONT_JSON))
        .as_ref()
        .map_err(|e| ImportError(e.clone()))
}

/// Render `text` with the vendored single-stroke font into strokes of `opts.height`.
///
/// Layout: the pen starts at the origin, glyphs advance left-to-right, `\n`
/// starts a new line, space and tab advance without drawing. Cap height is
/// scaled to `opts.height`; `y` is up and `z = 0`.
///
/// Empty text yields an empty [`Geo`](owb_core::geo::Geo). Characters the font
/// does not cover — anything non-ASCII, plus control characters other than
/// `\n`, `\r`, `\t` — are skipped without advancing, so they never shift the
/// rest of the line. A non-finite or non-positive `opts.height` is an
/// [`ImportError`], never a panic.
pub fn hershey(text: &str, opts: &ImportOptions) -> ImportResult {
    let mut builder = GeoBuilder::new();
    if text.is_empty() {
        return Ok(builder.build());
    }

    let height = opts.height;
    if !(height.is_finite() && height > 0.0) {
        return Err(ImportError(format!(
            "hershey: text height must be finite and positive, got {height}"
        )));
    }

    let font = font()?;
    let scale = height / font.cap_height;
    let space = font.space_advance() * scale;
    let line_step = font.line_height * scale;

    let mut pen_x = 0.0;
    let mut pen_y = 0.0;
    for ch in text.chars() {
        match ch {
            '\n' => {
                pen_x = 0.0;
                pen_y -= line_step;
            }
            '\r' => {}
            ' ' => pen_x += space,
            '\t' => pen_x += TAB_SPACES * space,
            _ => {
                // futural carries both cases; the uppercase fallback keeps a
                // capitals-only font usable for lowercase input.
                let glyph = font.glyph(ch).or_else(|| {
                    let upper = ch.to_ascii_uppercase();
                    if upper == ch {
                        None
                    } else {
                        font.glyph(upper)
                    }
                });
                let Some(glyph) = glyph else {
                    // Missing glyph (non-ASCII, exotic control code): skipped —
                    // no stroke, no advance — and noted here as the contract asks.
                    continue;
                };
                for stroke in &glyph.strokes {
                    let pts: Vec<(f64, f64)> = stroke
                        .iter()
                        .map(|&[gx, gy]| (pen_x + gx * scale, pen_y + gy * scale))
                        .collect();
                    builder.polyline(&pts, 1.0, 0);
                }
                pen_x += glyph.advance * scale;
            }
        }
    }

    Ok(builder.build())
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::Geo;

    fn opts(height: f64) -> ImportOptions {
        ImportOptions {
            height,
            ..ImportOptions::default()
        }
    }

    fn bbox(geo: &Geo) -> ([f64; 3], [f64; 3]) {
        geo.bbox().expect("expected non-empty geometry")
    }

    fn width(geo: &Geo) -> f64 {
        let (lo, hi) = bbox(geo);
        hi[0] - lo[0]
    }

    fn ink_height(geo: &Geo) -> f64 {
        let (lo, hi) = bbox(geo);
        hi[1] - lo[1]
    }

    #[test]
    fn text_font_json_parses_and_covers_printable_ascii() {
        let font = parse_font(FONT_JSON).expect("vendored font must parse");
        assert_eq!(font.cap_height, 21.0);
        assert!(font.line_height > font.cap_height);
        assert!(font.glyphs.len() >= 95, "got {} glyphs", font.glyphs.len());
        for code in 32u8..127u8 {
            let ch = code as char;
            let g = font
                .glyph(ch)
                .unwrap_or_else(|| panic!("glyph {ch:?} missing"));
            assert!(g.advance > 0.0, "glyph {ch:?} has no advance");
            for stroke in &g.strokes {
                assert!(stroke.len() >= 2, "glyph {ch:?} has a degenerate stroke");
                for p in stroke {
                    assert!(p[0].is_finite() && p[1].is_finite());
                }
            }
        }
        assert!(font.glyph(' ').expect("space glyph").strokes.is_empty());
        // Single-stroke futural: `A` is three strokes (two legs and the crossbar).
        assert_eq!(font.glyph('A').unwrap().strokes.len(), 3);
    }

    #[test]
    fn text_a_renders_one_glyph_at_requested_height() {
        let geo = hershey("A", &opts(1.0)).unwrap();
        assert!(!geo.is_empty(), "`A` must produce at least one stroke");

        let (lo, hi) = bbox(&geo);
        let h = hi[1] - lo[1];
        // Acceptance: bbox height within 20% of opts.height.
        assert!(
            (h - 1.0).abs() <= 0.2 * 1.0,
            "bbox height {h} is not within 20% of 1.0"
        );
        // The font is exact, so we can hold ourselves to a much tighter bound.
        assert!((h - 1.0).abs() < 1e-9, "bbox height {h} != 1.0");

        // 2D output: z stays 0 for every point.
        assert_eq!(lo[2], 0.0);
        assert_eq!(hi[2], 0.0);
        // The baseline is y = 0, so `A` sits on it.
        assert!((lo[1] - 0.0).abs() < 1e-9);
    }

    #[test]
    fn text_hello_has_more_strokes_than_a_and_is_wider_than_tall() {
        let a = hershey("A", &opts(1.0)).unwrap();
        let hello = hershey("HELLO", &opts(1.0)).unwrap();
        assert!(
            hello.strokes.len() > a.strokes.len(),
            "HELLO ({} strokes) must beat A ({} strokes)",
            hello.strokes.len(),
            a.strokes.len()
        );
        let (lo, hi) = bbox(&hello);
        assert!(
            hi[0] - lo[0] > hi[1] - lo[1],
            "HELLO must be wider than tall"
        );
        // Same height as a single capital.
        assert!((ink_height(&hello) - ink_height(&a)).abs() < 1e-9);
    }

    #[test]
    fn text_space_advances_without_drawing() {
        let tight = hershey("AA", &opts(1.0)).unwrap();
        let spaced = hershey("A A", &opts(1.0)).unwrap();
        assert_eq!(
            spaced.strokes.len(),
            tight.strokes.len(),
            "a space must not add strokes"
        );

        let font = parse_font(FONT_JSON).unwrap();
        let expected_gap = font.space_advance() / font.cap_height; // height 1.0
        let gap = width(&spaced) - width(&tight);
        assert!(gap > 0.0, "a space must widen the run");
        assert!(
            (gap - expected_gap).abs() < 1e-9,
            "space gap {gap} != font space advance {expected_gap}"
        );

        // Whitespace alone draws nothing.
        assert!(hershey(" ", &opts(1.0)).unwrap().is_empty());
        assert!(hershey("   ", &opts(1.0)).unwrap().is_empty());
    }

    #[test]
    fn text_tab_advances_like_four_spaces() {
        let with_tab = hershey("A\tA", &opts(1.0)).unwrap();
        let with_spaces = hershey("A    A", &opts(1.0)).unwrap();
        assert_eq!(with_tab.strokes.len(), with_spaces.strokes.len());
        // Same layout up to float rounding (`4 * space` vs `space + space + …`).
        let (tab_lo, tab_hi) = bbox(&with_tab);
        let (sp_lo, sp_hi) = bbox(&with_spaces);
        for k in 0..2 {
            assert!((tab_lo[k] - sp_lo[k]).abs() < 1e-12);
            assert!((tab_hi[k] - sp_hi[k]).abs() < 1e-12);
        }
        assert!(width(&with_tab) > width(&hershey("AA", &opts(1.0)).unwrap()));
    }

    #[test]
    fn text_is_deterministic() {
        let first = hershey("Hello, World! 0123456789", &opts(1.5)).unwrap();
        let second = hershey("Hello, World! 0123456789", &opts(1.5)).unwrap();
        assert_eq!(first, second);
        assert!(!first.is_empty());
    }

    #[test]
    fn text_empty_input_is_empty_geo() {
        let geo = hershey("", &opts(2.0)).unwrap();
        assert!(geo.is_empty());
        assert!(geo.bbox().is_none());
        assert_eq!(geo.version, 1);
    }

    #[test]
    fn text_newline_starts_a_new_line() {
        let one = hershey("AB", &opts(1.0)).unwrap();
        let two = hershey("AB\nAB", &opts(1.0)).unwrap();

        assert_eq!(two.strokes.len(), 2 * one.strokes.len());

        let font = parse_font(FONT_JSON).unwrap();
        let line_step = font.line_height / font.cap_height; // height 1.0
                                                            // Line one occupies [0, cap]; the two-line block is one line step taller.
        assert!((ink_height(&two) - (1.0 + line_step)).abs() < 1e-9);
        // x resets at the newline, so both lines are equally wide.
        assert!((width(&two) - width(&one)).abs() < 1e-9);
        let (lo, hi) = bbox(&two);
        assert!((hi[1] - 1.0).abs() < 1e-9);
        assert!((lo[1] + line_step).abs() < 1e-9);
    }

    #[test]
    fn text_missing_glyphs_are_skipped_without_shifting() {
        let plain = hershey("AB", &opts(1.0)).unwrap();
        let noisy = hershey("A\u{20ac}B", &opts(1.0)).unwrap(); // euro sign
        assert_eq!(noisy, plain, "an uncovered char must not shift the rest");

        assert!(hershey("\u{20ac}", &opts(1.0)).unwrap().is_empty());
        assert!(hershey("\u{1F600}\u{4e2d}", &opts(1.0)).unwrap().is_empty());

        // Control characters other than \n \r \t are skipped too.
        assert_eq!(hershey("A\u{0}B\u{7}", &opts(1.0)).unwrap(), plain);
    }

    #[test]
    fn text_lowercase_uses_the_lowercase_glyphs() {
        // x-height letters only: 'b', 'd', 'h', 'k', 'l' are ascenders.
        let lower = hershey("ace", &opts(1.0)).unwrap();
        let upper = hershey("ACE", &opts(1.0)).unwrap();
        assert!(!lower.is_empty());
        assert!(!upper.is_empty());
        assert!(
            ink_height(&lower) < ink_height(&upper),
            "lowercase ({}) must be shorter than uppercase ({})",
            ink_height(&lower),
            ink_height(&upper)
        );
        assert!(ink_height(&lower) > 0.0);
        // Descenders go below the baseline.
        let descender = hershey("gp", &opts(1.0)).unwrap();
        assert!(bbox(&descender).0[1] < 0.0);
    }

    #[test]
    fn text_strokes_are_open_unit_weight_group_zero() {
        let geo = hershey("Mix 42!", &opts(1.0)).unwrap();
        for (i, s) in geo.strokes.iter().enumerate() {
            assert_eq!(s.group, 0);
            assert_eq!(s.weight, 1.0);
            assert!(!s.closed);
            assert!(s.pts.len() >= 2);
            assert_eq!(s.id.0 as usize, i, "ids are sequential from 0");
            for p in &s.pts {
                assert_eq!(p[2], 0.0, "2D text keeps z = 0");
                assert!(p[0].is_finite() && p[1].is_finite());
            }
        }
    }

    #[test]
    fn text_height_scales_linearly() {
        let small = hershey("Hello", &opts(1.0)).unwrap();
        let big = hershey("Hello", &opts(2.5)).unwrap();
        assert!((ink_height(&big) - 2.5 * ink_height(&small)).abs() < 1e-9);
        assert!((width(&big) - 2.5 * width(&small)).abs() < 1e-9);
    }

    #[test]
    fn text_digits_and_punctuation_render() {
        for s in [
            "0123456789",
            ".,:;!?'\"-+*/=()[]{}<>#@&%$_|\\^~`",
            "The quick brown fox jumps over the lazy dog",
            "THE QUICK BROWN FOX JUMPS OVER THE LAZY DOG",
        ] {
            let geo = hershey(s, &opts(1.0)).unwrap();
            assert!(!geo.is_empty(), "{s:?} produced no strokes");
            assert!(geo.total_length() > 0.0, "{s:?} produced zero length");
        }
    }

    #[test]
    fn text_odd_input_never_panics() {
        for s in [
            "",
            " ",
            "\n",
            "\r\n",
            "\t\t",
            "\u{0}",
            "A\n\n\nB",
            "\u{301}\u{20ac}\u{200b}",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "\u{1F600}\u{1F601}\u{1F602}",
        ] {
            let geo = hershey(s, &opts(1.0)).expect("odd input must not error");
            for stroke in &geo.strokes {
                for p in &stroke.pts {
                    assert!(
                        p[0].is_finite() && p[1].is_finite(),
                        "{s:?} produced non-finite"
                    );
                }
            }
        }
        // Degenerate heights are an error, not a panic.
        for h in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                hershey("A", &opts(h)).is_err(),
                "height {h} must be rejected"
            );
        }
        // ... but empty text is empty geometry whatever the height says.
        assert!(hershey("", &opts(0.0)).unwrap().is_empty());
    }
}
