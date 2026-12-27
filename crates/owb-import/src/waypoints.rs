//! CSV waypoint trajectory importer.
//!
//! Grammar — one waypoint per line, comma separated, surrounding whitespace
//! tolerated:
//!
//! ```text
//! # comment                      <- '#' at the start of a trimmed line: skipped
//! x,y                            <- 2D point, z = 0
//! x,y,z                          <- 3D point
//! x,y,z,feed                     <- 3D point + feed
//! ```
//!
//! Columns past the fourth are ignored outright (trailing labels/metadata are
//! not validated).
//!
//! * Blank lines are ignored.
//! * A line whose **first** field is not a number is a header/label line and is
//! skipped (`x,y,z,feed`, `time,value`, …).
//! * A line whose first field **is** a number but whose remaining fields are
//! not is malformed: `Err(ImportError)` with the line number. Nothing is
//! silently dropped from a numeric row.
//! * `z` is `0.0` when the third column is absent. All coordinates must be
//! finite (NaN / ±inf -> `Err`).
//! * A file that is not text at all (invalid UTF-8 or NUL bytes) and holds no numeric
//! row is an `Err` naming the problem: a binary file renamed `.csv` is a parse error,
//! not an empty waypoint list (issue #86). Text without data rows (`x,y` only) is
//! still `Ok(empty)`.
//! * Fewer than two points produce an empty `Geo` (an open polyline needs at
//! least one segment); a header-only or empty file is therefore `Ok(empty)`.
//!
//! Result: exactly one **open** stroke (`closed = false`, `id = StrokeId(0)`,
//! `group = 0`, `version = 1`), in file order.
//!
//! Weight: `Stroke` carries one weight for the whole polyline, so the file gets
//! one file-level weight:
//!
//! * no feed column -> `1.0`;
//! * feed column    -> `1000 / feed` (time per unit distance; half the feed
//! costs twice the scan budget). Feed must be finite and > 0 — a zero or
//! negative feed would give an infinite/negative weight, so it is an `Err`
//! rather than a silent substitution.
//! * Feed is a per-file setting here. If rows disagree, the **first** feed in
//! the file wins (documented, not accidental: the stroke has a single
//! weight; per-point feed would need a `Stroke` contract change).
//!
//! `ImportOptions` does not apply: a waypoint list is already a polyline, so
//! there is nothing to flatten, heighten or tessellate. Invalid UTF-8 is
//! decoded lossily — no decoding path can panic.

use crate::{ImportError, ImportOptions, ImportResult};
use owb_core::geo::{Geo, GeoBuilder};

/// Weight of a stroke whose file carries no feed column.
const DEFAULT_WEIGHT: f32 = 1.0;

/// `weight = FEED_SCALE / feed` (see the module docs).
const FEED_SCALE: f64 = 1000.0;

/// An open polyline needs a segment; below this the file yields an empty `Geo`.
const MIN_POINTS: usize = 2;

/// Layer / tool identity of the single waypoint stroke.
const GROUP: u16 = 0;

/// One parsed data row.
struct Row {
    point: [f64; 3],
    feed: Option<f64>,
}

pub fn import(bytes: &[u8], opts: &ImportOptions) -> ImportResult {
    // A waypoint CSV is already a polyline: tolerance, height, feature angle and
    // rapid handling have nothing to act on.
    let _ = opts;

    let raw = String::from_utf8_lossy(bytes);
    // A UTF-8 BOM would otherwise poison the first field.
    let text = raw.trim_start_matches('\u{feff}');

    let mut pts: Vec<[f64; 3]> = Vec::new();
    let mut feed: Option<f64> = None;
    let mut skipped = 0usize;

    for (idx, line) in text.lines().enumerate() {
        let lineno = idx + 1;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(row) = parse_row(line, lineno)? {
            if feed.is_none() {
                feed = row.feed;
            }
            pts.push(row.point);
        } else {
            // `None` = header / label line: skipped on purpose.
            skipped += 1;
        }
    }

    // A binary file renamed `.csv` (a PNG, an archive, a database) has no numeric rows at
    // all: every line looked like a header, and `< MIN_POINTS` returned an empty `Geo`, so
    // `owb convert` said "holds no geometry: the csv importer produced no strokes" — as if
    // the importer had read the file fine and found it empty (issue #86). Text that simply
    // holds no data rows stays `Ok(empty)`; content that is not text is a parse error that
    // names the problem.
    let not_text = std::str::from_utf8(bytes).is_err() || bytes.contains(&0);
    if pts.is_empty() && skipped > 0 && not_text {
        return Err(ImportError(
            "waypoints: no numeric rows: the file is not text (invalid UTF-8 or NUL bytes), \
             so no line reads as x,y[,z][,feed]"
                .to_string(),
        ));
    }

    if pts.len() < MIN_POINTS {
        return Ok(Geo::new());
    }

    let weight = match feed {
        None => DEFAULT_WEIGHT,
        Some(f) => {
            let w = (FEED_SCALE / f) as f32;
            if !w.is_finite() || w <= 0.0 {
                return Err(ImportError(format!(
                    "waypoints: feed {f} gives an unusable stroke weight {w}"
                )));
            }
            w
        }
    };

    let mut builder = GeoBuilder::new();
    builder.stroke(pts, weight, GROUP);
    Ok(builder.build())
}

/// Parse one non-blank, non-comment line.
///
/// `Ok(None)` means "not a data row" (header / label line). `Ok(Some(row))` is a
/// point. `Err` is a numeric row that does not hold together — the caller
/// reports the line number it already knows.
fn parse_row(line: &str, lineno: usize) -> Result<Option<Row>, ImportError> {
    let mut fields = line.split(',');
    let first = fields.next().unwrap_or("").trim();

    // Non-numeric first column: header / label line, not an error.
    let x: f64 = match first.parse() {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };

    // At most three leading fields matter after `x`: y, z, feed. Anything past
    // the fourth column is ignored outright (trailing labels/metadata are not
    // validated — document this, do not silently "fix" it).
    let rest: Vec<&str> = fields.take(3).map(str::trim).collect();
    if rest.is_empty() {
        return Err(ImportError(format!(
            "waypoints line {lineno}: expected x,y[,z][,feed], found one column"
        )));
    }

    let mut nums: Vec<f64> = Vec::with_capacity(rest.len());
    for (k, field) in rest.iter().enumerate() {
        let v: f64 = field.parse().map_err(|_| {
            ImportError(format!(
                "waypoints line {lineno}: column {} is not a number: {:?}",
                k + 2,
                field
            ))
        })?;
        nums.push(v);
    }

    // `rest` is non-empty, so `nums[0]` exists: it is y.
    let y = nums[0];
    let z = nums.get(1).copied().unwrap_or(0.0);
    let point = [x, y, z];
    if point.iter().any(|v| !v.is_finite()) {
        return Err(ImportError(format!(
            "waypoints line {lineno}: non-finite coordinate in {line:?}"
        )));
    }

    let feed = match nums.get(2).copied() {
        None => None,
        Some(f) => {
            if !f.is_finite() || f <= 0.0 {
                return Err(ImportError(format!(
                    "waypoints line {lineno}: feed must be a finite positive number, got {f}"
                )));
            }
            Some(f)
        }
    };

    Ok(Some(Row { point, feed }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::StrokeId;

    fn opts() -> ImportOptions {
        ImportOptions::default()
    }

    fn import_str(text: &str) -> ImportResult {
        import(text.as_bytes(), &opts())
    }

    #[test]
    fn waypoints_three_rows_give_three_point_open_stroke() {
        let geo = import_str("0,0\n1,1\n2,0\n").expect("valid csv");
        assert_eq!(geo.strokes.len(), 1, "one stroke per file");
        let s = &geo.strokes[0];
        assert_eq!(s.pts.len(), 3, "3 rows -> 3 points");
        assert_eq!(s.pts[0], [0.0, 0.0, 0.0]);
        assert_eq!(s.pts[1], [1.0, 1.0, 0.0]);
        assert_eq!(s.pts[2], [2.0, 0.0, 0.0]);
        assert!(!s.closed, "waypoint stroke is open");
        assert_eq!(s.weight, 1.0, "no feed column -> weight 1.0");
        assert_eq!(s.id, StrokeId(0));
        assert_eq!(s.group, 0);
        assert_eq!(geo.version, 1);
    }

    #[test]
    fn waypoints_feed_column_sets_weight_1000_over_feed() {
        let geo = import_str("0,0,0,500\n1,0,0,500\n2,0,0,500\n").expect("valid csv");
        assert_eq!(geo.strokes[0].pts.len(), 3);
        assert_eq!(geo.strokes[0].weight, 2.0, "1000 / 500 = 2");

        let geo = import_str("0,0,0,250\n1,0,0,250\n").expect("valid csv");
        assert_eq!(geo.strokes[0].weight, 4.0, "1000 / 250 = 4");

        // Non-round feed: 1000 / 300 = 3.3333... (f32).
        let geo = import_str("0,0,0,300\n1,0,0,300\n").expect("valid csv");
        let w = geo.strokes[0].weight;
        assert!((w - 1000.0 / 300.0).abs() < 1e-5, "weight {w}");

        // The stroke has a single weight: the first feed in the file wins.
        let geo = import_str("0,0,0,500\n1,0,0,1000\n").expect("valid csv");
        assert_eq!(geo.strokes[0].weight, 2.0);
    }

    #[test]
    fn waypoints_header_and_comment_lines_are_ignored() {
        let text = concat!(
            "# waypoint trajectory\n",
            "x,y,z,feed\n",
            "\n",
            "   \n",
            "  # indented comment\n",
            "0,0,0,1000\n",
            "1,0,0,1000\n",
            "2,1,0,1000\n",
        );
        let geo = import_str(text).expect("valid csv");
        assert_eq!(geo.strokes.len(), 1);
        assert_eq!(
            geo.strokes[0].pts.len(),
            3,
            "header/comment rows are skipped"
        );
        assert_eq!(geo.strokes[0].weight, 1.0, "1000 / 1000");
        assert_eq!(geo.strokes[0].pts[2], [2.0, 1.0, 0.0]);
    }

    #[test]
    fn waypoints_fewer_than_two_points_is_empty_geo() {
        for text in ["", "\n\n", "# only a comment\n", "x,y\n", "1,2\n"] {
            let geo = import_str(text).expect("not an error");
            assert!(geo.is_empty(), "no stroke for {text:?}");
        }
        // A single numeric column is a malformed numeric row, not a point.
        assert!(import_str("7\n").is_err());
    }

    #[test]
    fn waypoints_z_column_is_kept() {
        let geo = import_str("0,0,5\n1,2,-3.5\n").expect("valid csv");
        let pts = &geo.strokes[0].pts;
        assert_eq!(pts[0], [0.0, 0.0, 5.0]);
        assert_eq!(pts[1], [1.0, 2.0, -3.5]);
        assert_eq!(geo.strokes[0].weight, 1.0, "3 columns: no feed");
    }

    #[test]
    fn waypoints_tolerates_spaces_and_crlf() {
        let geo = import_str(" 0 , 0 \r\n\t1 , 2 \r\n").expect("valid csv");
        let pts = &geo.strokes[0].pts;
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[0], [0.0, 0.0, 0.0]);
        assert_eq!(pts[1], [1.0, 2.0, 0.0]);
    }

    #[test]
    fn waypoints_malformed_numeric_row_is_err() {
        let err = import_str("0,0\n1,oops\n").expect_err("bad second field");
        let msg = err.to_string();
        assert!(msg.contains("line 2"), "message names the line: {msg}");
        assert!(msg.contains("oops"), "message names the field: {msg}");

        // Numeric first column, missing y.
        assert!(import_str("0,0\n3\n").is_err(), "one column is malformed");
        // Empty trailing field.
        assert!(
            import_str("0,0\n1,\n").is_err(),
            "empty column is malformed"
        );
    }

    #[test]
    fn waypoints_nonpositive_feed_is_err() {
        for text in ["0,0,0,0\n1,0,0,0\n", "0,0,0,-5\n1,0,0,-5\n"] {
            let err = import_str(text).expect_err("feed must be > 0");
            assert!(err.to_string().contains("feed"), "{err}");
        }
    }

    #[test]
    fn waypoints_non_finite_coordinate_is_err() {
        assert!(import_str("0,0\nNaN,1\n").is_err(), "NaN x");
        assert!(import_str("0,0,0,1\n1,inf,0,1\n").is_err(), "inf y");
    }

    #[test]
    fn waypoints_extra_columns_are_ignored() {
        let geo = import_str("0,0,0,400,ignored\n1,0,0,400,also\n").expect("valid csv");
        assert_eq!(geo.strokes[0].pts.len(), 2);
        assert_eq!(geo.strokes[0].weight, 2.5, "1000 / 400");
    }

    #[test]
    fn waypoints_arbitrary_bytes_do_not_panic() {
        let junk: Vec<u8> = (0u8..=255).cycle().take(1024).collect();
        // Either outcome is fine; the point is that it never panics.
        let _ = import(&junk, &opts());
        let _ = import(&[0xff, 0xfe, 0x00, b'\n', b'1', b',', b'2'], &opts());
    }

    #[test]
    fn waypoints_bom_and_lossy_utf8_still_parse() {
        let geo = import_str("\u{feff}0,0\n1,1\n").expect("valid csv");
        assert_eq!(geo.strokes[0].pts.len(), 2);

        // Invalid UTF-8 in a comment line must not break the data rows.
        let bytes = b"# caf\xe9\n0,0\n1,1\n";
        let geo = import(bytes, &opts()).expect("lossy decode keeps data rows");
        assert_eq!(geo.strokes[0].pts.len(), 2);
    }

    // ---- issue #86: a binary file renamed .csv is a parse error, not an empty CSV ----

    #[test]
    fn issue_86_binary_input_is_a_parse_error() {
        // `cp r16.png bin.csv && owb convert bin.csv --out z.png` said "bin.csv holds no
        // geometry: the csv importer produced no strokes" — claiming a CSV had been read
        // and found empty (issue #86). Content that is not text at all names the problem.
        let png = [
            0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H',
            b'D', b'R', 0xff, 0x00, 0x80, 0x7f, 0xfe,
        ];
        let err = import(&png, &opts()).expect_err("a PNG renamed .csv must not import");
        let msg = err.to_string();
        assert!(
            msg.contains("no numeric rows"),
            "the message names the parse problem: {msg}"
        );
        assert!(
            msg.contains("not text"),
            "the message says the file is not text: {msg}"
        );

        // NUL bytes without invalid UTF-8 are binary too.
        assert!(
            import(b"col\x00umn\na\x00b\n", &opts()).is_err(),
            "NUL bytes and no numeric row is binary"
        );

        // Text with no data rows keeps the documented empty result: a header-only or
        // blank file really is empty, and `owb convert` says so with exit 1.
        for text in ["", "\n\n", "# only a comment\n", "x,y\n", "x,y,z,feed\n"] {
            let geo = import_str(text).unwrap_or_else(|e| panic!("{text:?} must be empty: {e}"));
            assert!(geo.is_empty(), "no stroke for {text:?}");
        }
    }
}
