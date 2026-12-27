//! raster importer.
//!
//! Bitmap → closed contour strokes (architecture §9.2: "threshold + marching
//! squares contours"; a raster is a 2D *source*, not a display mode).
//!
//! Pipeline:
//! 1. decode with the `image` crate and convert to luminance;
//! 2. binarise at the 0.5 iso-level (a pixel counts as ink when
//! `luma / 255 >= 0.5`, an inclusive rule at the boundary);
//! 3. run cell-based marching squares on that binary field. The field is
//! sampled at pixel centres and surrounded by one zero-valued sample ring,
//! so every contour is a closed loop, including shapes that touch the image
//! border. Because the field is binary, the level crossing on each cell edge
//! is exactly the midpoint of the two samples, which keeps the topology
//! exact (no floating-point edge matching) and makes the result
//! deterministic;
//! 4. simplify each loop with Ramer–Douglas–Peucker at `opts.tolerance`;
//! 5. map into `[-1, 1]²` — square aspect (`2 / max(w, h)`), centred, `y` up —
//! with one group (`0`) and unit weight.
//!
//! Known artefact of the 0.5 iso-level on binary data: the diagonal cell
//! chamfers every convex right-angle corner by half a sample, so a rectangle
//! comes out with eight vertices instead of four. The chamfer vertex sits
//! ~0.5 px off the chord that simplification measures it against, so any
//! pixel tolerance above ~0.5 removes it — in normalised units that is
//! ~`1 / max(w, h)`, which means source images of more than ~500 px get sharp
//! corners at the 0.002 default and only tiny images keep the artefact.

use crate::{ImportError, ImportOptions, ImportResult};
use owb_core::geo::GeoBuilder;
use std::collections::HashMap;

/// Luminance iso-level separating ink from paper, in `[0, 1]`.
const LEVEL: f64 = 0.5;
/// Time weight of every traced contour.
const WEIGHT: f32 = 1.0;
/// A raster is one layer.
const GROUP: u16 = 0;

/// Decode `bytes` as an image and trace its 0.5-level contours into a `Geo`.
///
/// Malformed bytes are an `ImportError`; an all-black (or empty) image is an
/// empty `Geo`; a 1×1 image is handled without special-casing.
pub fn import(bytes: &[u8], opts: &ImportOptions) -> ImportResult {
    let img = image::load_from_memory(bytes)
        .map_err(|e| ImportError(format!("raster: cannot decode image: {e}")))?;
    let luma = img.to_luma8();
    let (w, h) = (luma.width() as usize, luma.height() as usize);
    let mut b = GeoBuilder::new();
    if w == 0 || h == 0 {
        return Ok(b.build());
    }

    // `opts.tolerance` is in normalised units; simplification is done in pixel
    // units, so convert once. A negative or non-finite tolerance means "keep
    // the exact contour".
    let scale = 2.0 / w.max(h) as f64;
    let tol = if opts.tolerance.is_finite() {
        opts.tolerance.max(0.0)
    } else {
        0.0
    };
    let tol_px = tol / scale;
    let (cx, cy) = (w as f64 * 0.5, h as f64 * 0.5);

    for raw in trace(&luma) {
        let mut pts = simplify_closed(&raw, tol_px);
        pts = drop_collinear(&pts, tol_px);
        if pts.len() < 3 {
            continue;
        }
        let xy: Vec<[f64; 3]> = pts
            .iter()
            .map(|&(x, y)| [(x - cx) * scale, (cy - y) * scale, 0.0])
            .collect();
        b.stroke_closed(xy, WEIGHT, GROUP);
    }
    Ok(b.build())
}

/// Marching squares on the binary 0.5-level field.
///
/// Returns the closed loops in pixel coordinates, `(x, y)` with the origin at
/// the image's top-left corner, `x` right and `y` down, spanning `[0, w]` ×
/// `[0, h]`. Every returned loop is closed and has at least three distinct
/// points; loops are ordered by their first segment in raster scan order.
fn trace(img: &image::GrayImage) -> Vec<Vec<(f64, f64)>> {
    let w = img.width() as usize;
    let h = img.height() as usize;
    let mut out: Vec<Vec<(f64, f64)>> = Vec::new();
    if w == 0 || h == 0 {
        return out;
    }

    // Sample field: one zero ring around the image so contours close at the
    // border. Sample (i, j) sits at pixel position (i - 0.5, j - 0.5), i.e.
    // sample 1 is the centre of pixel 0.
    let sw = w + 2;
    let mut field = vec![0u8; sw * (h + 2)];
    for y in 0..h {
        let row = (y + 1) * sw;
        for x in 0..w {
            if f64::from(img.get_pixel(x as u32, y as u32)[0]) / 255.0 >= LEVEL {
                field[row + x + 1] = 1;
            }
        }
    }

    // Edge ids double as vertex ids: horizontal edge H(i, j) joins samples
    // (i, j)-(i+1, j) and vertical edge V(i, j) joins (i, j)-(i, j+1). Both
    // cells that share an edge compute the same id, so linking is exact.
    let hn = (h + 2) * (w + 1);
    let h_edge = |i: usize, j: usize| j * (w + 1) + i;
    let v_edge = |i: usize, j: usize| hn + j * (w + 2) + i;
    let pos = |id: usize| -> (f64, f64) {
        if id < hn {
            let j = id / (w + 1);
            let i = id % (w + 1);
            (i as f64, j as f64 - 0.5)
        } else {
            let k = id - hn;
            let j = k / (w + 2);
            let i = k % (w + 2);
            (i as f64 - 0.5, j as f64)
        }
    };

    let mut segs: Vec<[usize; 2]> = Vec::new();
    for cj in 0..=h {
        for ci in 0..=w {
            let a = field[cj * sw + ci];
            let b = field[cj * sw + ci + 1];
            let c = field[(cj + 1) * sw + ci + 1];
            let d = field[(cj + 1) * sw + ci];
            let k = (a << 3) | (b << 2) | (c << 1) | d;
            let e = [
                h_edge(ci, cj),     // N
                v_edge(ci + 1, cj), // E
                h_edge(ci, cj + 1), // S
                v_edge(ci, cj),     // W
            ];
            for &(p, q) in cell_segments(k) {
                segs.push([e[p as usize], e[q as usize]]);
            }
        }
    }
    if segs.is_empty() {
        return out;
    }

    // Each crossing has degree 2 (two adjacent cells, one segment each), so the
    // segments form disjoint simple cycles.
    let mut adj: HashMap<usize, [usize; 2]> = HashMap::with_capacity(segs.len() * 2);
    for (si, s) in segs.iter().enumerate() {
        for &v in s {
            adj.entry(v)
                .and_modify(|slot| {
                    if slot[1] == usize::MAX {
                        slot[1] = si;
                    }
                })
                .or_insert([si, usize::MAX]);
        }
    }

    let mut used = vec![false; segs.len()];
    for s0 in 0..segs.len() {
        if used[s0] {
            continue;
        }
        used[s0] = true;
        let start = segs[s0][0];
        let mut cur = segs[s0][1];
        let mut seg = s0;
        let mut pts: Vec<(f64, f64)> = Vec::with_capacity(16);
        pts.push(pos(start));
        loop {
            pts.push(pos(cur));
            let next = match adj.get(&cur).copied() {
                Some([a, b]) => {
                    if a != seg && !used[a] {
                        Some(a)
                    } else if b != usize::MAX && b != seg && !used[b] {
                        Some(b)
                    } else {
                        None
                    }
                }
                None => None,
            };
            let Some(t) = next else { break };
            used[t] = true;
            let [ta, tb] = segs[t];
            let nxt = if ta == cur { tb } else { ta };
            seg = t;
            if nxt == start {
                out.push(pts);
                break;
            }
            cur = nxt;
        }
    }
    out
}

/// The two level-crossing edges of a marching-squares cell, by case.
///
/// Corners are `a` (top-left) `b` (top-right) `c` (bottom-right) `d`
/// (bottom-left); the case index is `a·8 + b·4 + c·2 + d`. Edge letters are
/// `N` (0), `E` (1), `S` (2), `W` (3). The two ambiguous cases (5 and 10) use
/// one consistent rule: diagonal inside corners stay separate, i.e. every
/// inside corner gets its own contour.
fn cell_segments(k: u8) -> &'static [(u8, u8)] {
    const N: u8 = 0;
    const E: u8 = 1;
    const S: u8 = 2;
    const W: u8 = 3;
    match k {
        0 | 15 => &[],
        1 => &[(S, W)],
        2 => &[(E, S)],
        3 => &[(E, W)],
        4 => &[(N, E)],
        5 => &[(N, E), (S, W)],
        6 => &[(N, S)],
        7 => &[(N, W)],
        8 => &[(N, W)],
        9 => &[(N, S)],
        10 => &[(N, W), (E, S)],
        11 => &[(N, E)],
        12 => &[(E, W)],
        13 => &[(E, S)],
        14 => &[(S, W)],
        _ => &[],
    }
}

/// Simplify a closed polygon with RDP.
///
/// A closed polygon has no natural start, so RDP is run on the two chains
/// between a pair of far-apart anchors (farthest point from `pts[0]`, then
/// farthest point from that). For convex shapes the anchors are real extremes,
/// which keeps the result symmetric and free of a seam vertex.
fn simplify_closed(pts: &[(f64, f64)], tol: f64) -> Vec<(f64, f64)> {
    let mut clean: Vec<(f64, f64)> = Vec::with_capacity(pts.len());
    for &p in pts {
        if clean.last() != Some(&p) {
            clean.push(p);
        }
    }
    while clean.len() > 1 && clean.first() == clean.last() {
        clean.pop();
    }
    let n = clean.len();
    if n <= 3 {
        return clean;
    }
    let a = farthest_index(&clean, 0);
    let b = farthest_index(&clean, a);
    if a == b || clean[a] == clean[b] {
        return vec![clean[a]];
    }
    let mut rot: Vec<(f64, f64)> = Vec::with_capacity(n);
    rot.extend_from_slice(&clean[a..]);
    rot.extend_from_slice(&clean[..a]);
    let nb = (b + n - a) % n;

    let mut out = rdp(&rot[..=nb], tol);
    let mut tail = rot[nb..].to_vec();
    tail.push(rot[0]);
    let tail_s = rdp(&tail, tol);
    out.extend_from_slice(&tail_s[1..tail_s.len() - 1]);
    out
}

/// Ramer–Douglas–Peucker on an open polyline, iterative (a contour can be
/// tens of thousands of points long, so recursion is not an option).
fn rdp(chain: &[(f64, f64)], tol: f64) -> Vec<(f64, f64)> {
    let n = chain.len();
    if n <= 2 {
        return chain.to_vec();
    }
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;
    let mut stack: Vec<(usize, usize)> = vec![(0, n - 1)];
    while let Some((s, e)) = stack.pop() {
        if e <= s + 1 {
            continue;
        }
        let mut dmax = -1.0;
        let mut idx = s;
        for i in (s + 1)..e {
            let d = perp_dist(chain[i], chain[s], chain[e]);
            if d > dmax {
                dmax = d;
                idx = i;
            }
        }
        if dmax > tol {
            keep[idx] = true;
            stack.push((s, idx));
            stack.push((idx, e));
        }
    }
    chain
        .iter()
        .zip(&keep)
        .filter(|&(_, &k)| k)
        .map(|(&p, _)| p)
        .collect()
}

/// Drop vertices that sit within `tol` of the chord between their neighbours
/// (removes the seam vertex RDP keeps unconditionally, and any vertex that
/// became redundant after a neighbour was dropped). Never goes below three
/// points, so a loop always stays a polygon.
fn drop_collinear(pts: &[(f64, f64)], tol: f64) -> Vec<(f64, f64)> {
    let n = pts.len();
    if n <= 3 {
        return pts.to_vec();
    }
    let mut keep = vec![true; n];
    for i in 0..n {
        let mut pi = (i + n - 1) % n;
        while !keep[pi] && pi != i {
            pi = (pi + n - 1) % n;
        }
        let mut ni = (i + 1) % n;
        while !keep[ni] && ni != i {
            ni = (ni + 1) % n;
        }
        if pi == i || ni == i {
            continue;
        }
        if perp_dist(pts[i], pts[pi], pts[ni]) <= tol {
            keep[i] = false;
        }
    }
    let out: Vec<(f64, f64)> = pts
        .iter()
        .zip(&keep)
        .filter(|&(_, &k)| k)
        .map(|(&p, _)| p)
        .collect();
    if out.len() >= 3 {
        out
    } else {
        pts.to_vec()
    }
}

/// Distance from `p` to the line through `a` and `b`.
fn perp_dist(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    if len2 <= f64::EPSILON {
        let (px, py) = (p.0 - a.0, p.1 - a.1);
        return (px * px + py * py).sqrt();
    }
    ((p.0 - a.0) * dy - (p.1 - a.1) * dx).abs() / len2.sqrt()
}

/// Index of the point farthest (squared distance) from `pts[from]`.
fn farthest_index(pts: &[(f64, f64)], from: usize) -> usize {
    let o = pts[from];
    let mut best = 0usize;
    let mut best_d = -1.0;
    for (i, &p) in pts.iter().enumerate() {
        let (dx, dy) = (p.0 - o.0, p.1 - o.1);
        let d = dx * dx + dy * dy;
        if d > best_d {
            best_d = d;
            best = i;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::png::PngEncoder;
    use image::{ExtendedColorType, ImageEncoder};
    use owb_core::geo::{Geo, StrokeId};

    const EPS: f64 = 1e-9;

    /// Encode a greyscale image as PNG bytes in memory (no fixture files).
    fn png(img: &image::GrayImage) -> Vec<u8> {
        let mut buf = Vec::new();
        PngEncoder::new(&mut buf)
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                ExtendedColorType::L8,
            )
            .expect("encode png");
        buf
    }

    /// Black canvas with `white` set to 255.
    fn canvas(w: u32, h: u32, white: &[(u32, u32)]) -> image::GrayImage {
        let mut img = image::GrayImage::from_pixel(w, h, image::Luma([0]));
        for &(x, y) in white {
            img.put_pixel(x, y, image::Luma([255]));
        }
        img
    }

    /// Fill an axis-aligned rectangle of pixels `x0..x1` × `y0..y1` with white.
    fn rect(img: &mut image::GrayImage, x0: u32, x1: u32, y0: u32, y1: u32) {
        for y in y0..y1 {
            for x in x0..x1 {
                img.put_pixel(x, y, image::Luma([255]));
            }
        }
    }

    fn run(img: &image::GrayImage, tolerance: f64) -> Geo {
        let opts = ImportOptions {
            tolerance,
            ..ImportOptions::default()
        };
        import(&png(img), &opts).expect("import png")
    }

    fn assert_close(a: f64, b: f64, eps: f64, what: &str) {
        assert!((a - b).abs() <= eps, "{what}: {a} != {b} (eps {eps})");
    }

    fn assert_bbox(geo: &Geo, lo: [f64; 2], hi: [f64; 2]) {
        let (l, h) = geo.bbox().expect("bbox");
        assert_close(l[0], lo[0], EPS, "bbox lo x");
        assert_close(l[1], lo[1], EPS, "bbox lo y");
        assert_close(h[0], hi[0], EPS, "bbox hi x");
        assert_close(h[1], hi[1], EPS, "bbox hi y");
        assert_close(l[2], 0.0, EPS, "bbox lo z");
        assert_close(h[2], 0.0, EPS, "bbox hi z");
    }

    // A 16 px square centred in a 32 px black image spans pixels 8..24, so its
    // contour sits on x = 8 and x = 24 exactly; normalised (±0.5) that is the
    // rectangle [-0.5, 0.5]².
    #[test]
    fn raster_square_one_closed_contour_four_corners() {
        let mut img = canvas(32, 32, &[]);
        rect(&mut img, 8, 24, 8, 24);
        // 0.05 normalised = 0.8 px at this size: above the ~0.48 px offset of
        // the half-sample chamfer that marching squares cuts off each right
        // angle, so the loop collapses to its four corners.
        let geo = run(&img, 0.05);
        assert_eq!(geo.strokes.len(), 1, "one closed contour");
        let s = &geo.strokes[0];
        assert!(s.closed);
        assert_eq!(s.group, 0);
        assert_eq!(s.weight, 1.0);
        assert_eq!(s.id, StrokeId(0));
        assert_eq!(s.pts.len(), 4, "four corners after simplify: {:?}", s.pts);
        assert_bbox(&geo, [-0.5, -0.5], [0.5, 0.5]);

        // Each vertex is within one pixel of one distinct corner.
        let corners = [[-0.5, -0.5], [-0.5, 0.5], [0.5, -0.5], [0.5, 0.5]];
        let mut hit = [false; 4];
        for p in &s.pts {
            let mut best = usize::MAX;
            let mut best_d = f64::INFINITY;
            for (i, c) in corners.iter().enumerate() {
                let d = ((p[0] - c[0]).powi(2) + (p[1] - c[1]).powi(2)).sqrt();
                if d < best_d {
                    best_d = d;
                    best = i;
                }
            }
            assert!(best_d <= 0.07, "vertex {p:?} is {best_d} from any corner");
            assert!(!hit[best], "corner {best} produced twice");
            hit[best] = true;
        }
        assert!(hit.iter().all(|&h| h), "all four corners present");
    }

    #[test]
    fn raster_square_default_tolerance_is_closed_with_square_bbox() {
        let mut img = canvas(32, 32, &[]);
        rect(&mut img, 8, 24, 8, 24);
        let geo = run(&img, ImportOptions::default().tolerance);
        assert_eq!(geo.strokes.len(), 1);
        let s = &geo.strokes[0];
        assert!(s.closed);
        // At the default tolerance the exact contour (with its half-sample
        // corner chamfers) survives: eight vertices, one per side midpoint of
        // the chamfered rectangle.
        assert_eq!(s.pts.len(), 8, "points: {:?}", s.pts);
        assert_bbox(&geo, [-0.5, -0.5], [0.5, 0.5]);
        // The chamfer replaces each corner of the ideal perimeter 4 with a
        // diagonal: 4·(1 − 2c) + 4·c·√2, where c is the half-sample cut.
        let c = 0.5 * 2.0 / 32.0;
        let expect = 4.0 * (1.0 - 2.0 * c) + 4.0 * c * 2.0_f64.sqrt();
        let len = geo.total_length();
        assert!((len - expect).abs() < 1e-9, "length {len} vs {expect}");
    }

    #[test]
    fn raster_two_blobs_two_contours() {
        let mut img = canvas(32, 32, &[]);
        rect(&mut img, 2, 8, 2, 8);
        rect(&mut img, 20, 26, 20, 26);
        let geo = run(&img, 0.05);
        assert_eq!(geo.strokes.len(), 2, "two separate blobs -> two contours");
        for s in &geo.strokes {
            assert!(s.closed);
            let (lo, hi) = s.bbox().unwrap();
            // 6 px per side at 2/32 normalisation = 0.375.
            assert_close(hi[0] - lo[0], 0.375, EPS, "blob width");
            assert_close(hi[1] - lo[1], 0.375, EPS, "blob height");
        }
        // Top-left blob (pixels 2..8) is at -x and +y (y is flipped), the
        // bottom-right one (pixels 20..26) at +x and -y.
        assert_bbox(&geo, [-0.875, -0.625], [0.625, 0.875]);
        let ids: Vec<u32> = geo.strokes.iter().map(|s| s.id.0).collect();
        assert_eq!(ids, vec![0, 1]);
    }

    #[test]
    fn raster_all_black_is_empty_geo() {
        let img = canvas(32, 32, &[]);
        let geo = run(&img, ImportOptions::default().tolerance);
        assert!(geo.is_empty(), "all black -> empty Geo");
        assert_eq!(geo.strokes.len(), 0);
        assert_eq!(geo.version, 1);
        assert_eq!(geo.bbox(), None);
    }

    #[test]
    fn raster_malformed_bytes_is_err() {
        let opts = ImportOptions::default();
        let err = import(b"not an image at all", &opts);
        assert!(err.is_err(), "malformed bytes must be Err, got {err:?}");
        assert!(import(&[], &opts).is_err(), "empty bytes must be Err");
        // A truncated PNG (valid signature, no payload) is an error too.
        let img = canvas(4, 4, &[(1, 1)]);
        let bytes = png(&img);
        let cut = &bytes[..bytes.len() / 2];
        assert!(import(cut, &opts).is_err(), "truncated png must be Err");
    }

    #[test]
    fn raster_one_pixel_no_panic() {
        let opts = ImportOptions::default();
        // 1×1 black: nothing to trace.
        let black = canvas(1, 1, &[]);
        let geo = import(&png(&black), &opts).expect("1x1 black");
        assert!(geo.is_empty());

        // 1×1 white: a diamond around the single pixel, no panic.
        let white = canvas(1, 1, &[(0, 0)]);
        let geo = import(&png(&white), &opts).expect("1x1 white");
        assert_eq!(geo.strokes.len(), 1);
        assert!(geo.strokes[0].closed);
        assert!(geo.strokes[0].pts.len() >= 3);
        // The diamond spans ±0.5 sample around the pixel centre, which the
        // 2/1 normalisation turns into ±1.
        assert_bbox(&geo, [-1.0, -1.0], [1.0, 1.0]);
    }

    #[test]
    fn raster_full_white_is_the_image_rectangle() {
        let mut img = canvas(32, 32, &[]);
        rect(&mut img, 0, 32, 0, 32);
        let geo = run(&img, 0.05);
        assert_eq!(geo.strokes.len(), 1);
        assert!(geo.strokes[0].closed);
        assert_bbox(&geo, [-1.0, -1.0], [1.0, 1.0]);
    }

    #[test]
    fn raster_non_square_keeps_aspect_and_centres() {
        // 64×32 all white: the long axis spans [-1, 1], the short one half.
        let mut img = canvas(64, 32, &[]);
        rect(&mut img, 0, 64, 0, 32);
        let geo = run(&img, 0.05);
        assert_eq!(geo.strokes.len(), 1);
        assert_bbox(&geo, [-1.0, -0.5], [1.0, 0.5]);
    }

    #[test]
    fn raster_top_left_blob_keeps_y_up() {
        // Pixels 0..8 × 0..8 are the top-left of the image; with y flipped for
        // geometry they must land at -x / +y.
        let mut img = canvas(32, 32, &[]);
        rect(&mut img, 0, 8, 0, 8);
        let geo = run(&img, 0.05);
        assert_eq!(geo.strokes.len(), 1);
        assert_bbox(&geo, [-1.0, 0.5], [-0.5, 1.0]);
    }

    #[test]
    fn raster_tolerance_reduces_point_count() {
        // Filled disc: a long staircase contour that a coarse tolerance must
        // cut down without changing the topology.
        let img = image::GrayImage::from_fn(32, 32, |x, y| {
            let (dx, dy) = (f64::from(x) + 0.5 - 16.0, f64::from(y) + 0.5 - 16.0);
            if dx * dx + dy * dy <= 100.0 {
                image::Luma([255])
            } else {
                image::Luma([0])
            }
        });
        let fine = run(&img, 1e-6);
        let coarse = run(&img, 0.3);
        assert_eq!(fine.strokes.len(), 1);
        assert_eq!(coarse.strokes.len(), 1);
        assert!(fine.strokes[0].closed && coarse.strokes[0].closed);
        assert!(
            coarse.strokes[0].pts.len() < fine.strokes[0].pts.len(),
            "coarse {} !< fine {}",
            coarse.strokes[0].pts.len(),
            fine.strokes[0].pts.len()
        );
        assert!(coarse.strokes[0].pts.len() >= 3);
        // Both contain the disc: bbox is close to the radius on every side.
        let (lo, hi) = coarse.bbox().unwrap();
        assert_close(lo[0], -0.625, 0.02, "disc lo x");
        assert_close(hi[0], 0.625, 0.02, "disc hi x");
    }

    #[test]
    fn raster_ring_gives_outer_and_inner_contour() {
        // Square annulus: the hole must come back as a second, smaller loop.
        let mut img = canvas(32, 32, &[]);
        rect(&mut img, 8, 24, 8, 24);
        for y in 14..18 {
            for x in 14..18 {
                img.put_pixel(x, y, image::Luma([0]));
            }
        }
        let geo = run(&img, 0.05);
        assert_eq!(geo.strokes.len(), 2, "outer boundary + hole");
        let mut sizes: Vec<f64> = geo
            .strokes
            .iter()
            .map(|s| {
                assert!(s.closed);
                let (lo, hi) = s.bbox().unwrap();
                hi[0] - lo[0]
            })
            .collect();
        sizes.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_close(sizes[0], 0.25, EPS, "hole width");
        assert_close(sizes[1], 1.0, EPS, "outer width");
        // Two disjoint loops, not one self-touching stroke.
        assert_eq!(geo.strokes[0].id, StrokeId(0));
        assert_eq!(geo.strokes[1].id, StrokeId(1));
    }

    #[test]
    fn raster_checkerboard_loops_stay_closed_and_deterministic() {
        // 16×16 with 2 px cells: 32 isolated white blocks whose corners touch
        // diagonally, which exercises the ambiguous marching-squares cases.
        let img = image::GrayImage::from_fn(16, 16, |x, y| {
            let on = ((x / 2) + (y / 2)) % 2 == 0;
            if on {
                image::Luma([255])
            } else {
                image::Luma([0])
            }
        });
        let a = run(&img, 0.05);
        let b = run(&img, 0.05);
        assert_eq!(a, b, "the same bytes must import identically");
        assert_eq!(a.strokes.len(), 32, "one loop per isolated block");
        for s in &a.strokes {
            assert!(s.closed, "open stroke in a binary field");
            assert!(s.pts.len() >= 3);
            let (lo, hi) = s.bbox().unwrap();
            // Every block is 2 px = 0.25 normalised wide and never touches the
            // image border, so the contour stays inside the frame.
            assert_close(hi[0] - lo[0], 0.25, EPS, "block width");
            assert!(lo[0] >= -1.0 && hi[0] <= 1.0);
            assert!(lo[1] >= -1.0 && hi[1] <= 1.0);
        }
    }

    #[test]
    fn raster_large_image_default_tolerance_gives_four_corners() {
        // 512 px source: the half-sample chamfer is 0.5 px = 0.002 normalised,
        // which is just at the default tolerance, so the corners come out
        // sharp without tuning anything.
        let mut img = canvas(512, 512, &[]);
        rect(&mut img, 64, 448, 64, 448);
        let geo = run(&img, ImportOptions::default().tolerance);
        assert_eq!(geo.strokes.len(), 1);
        let s = &geo.strokes[0];
        assert!(s.closed);
        assert_eq!(s.pts.len(), 4, "corners at 512 px: {:?}", s.pts);
        assert_bbox(&geo, [-0.75, -0.75], [0.75, 0.75]);
        for p in &s.pts {
            let d = ((p[0].abs() - 0.75).powi(2) + (p[1].abs() - 0.75).powi(2)).sqrt();
            assert!(d <= 0.005, "vertex {p:?} is {d} from a corner");
        }
    }

    #[test]
    fn raster_noise_terminates_with_only_closed_loops() {
        // Structured pseudo-noise (fixed seed, no RNG crate) produces a huge
        // number of ambiguous cells: the cycle walk must terminate and every
        // loop must close.
        let mut state = 0x1234_5678u32;
        let img = image::GrayImage::from_fn(256, 256, |_, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if (state >> 16) & 1 == 0 {
                image::Luma([255])
            } else {
                image::Luma([0])
            }
        });
        let geo = run(&img, ImportOptions::default().tolerance);
        assert!(!geo.strokes.is_empty());
        for s in &geo.strokes {
            assert!(s.closed);
            assert!(s.pts.len() >= 3);
            for p in &s.pts {
                assert!(p[0].abs() <= 1.0 + EPS && p[1].abs() <= 1.0 + EPS);
            }
        }
        // Deterministic: same bytes, same geometry.
        assert_eq!(geo, run(&img, ImportOptions::default().tolerance));
    }

    #[test]
    fn raster_low_contrast_below_level_is_background() {
        // 127/255 = 0.498 < 0.5 -> background; 128/255 = 0.502 -> ink.
        let img = image::GrayImage::from_pixel(8, 8, image::Luma([127]));
        let geo = run(&img, 0.05);
        assert!(geo.is_empty(), "sub-threshold image is background");

        let img2 = image::GrayImage::from_pixel(8, 8, image::Luma([128]));
        let geo2 = run(&img2, 0.05);
        assert_eq!(geo2.strokes.len(), 1, "at-threshold image is ink");
        assert_bbox(&geo2, [-1.0, -1.0], [1.0, 1.0]);
    }

    #[test]
    fn raster_helpers_are_sane() {
        // RDP drops a point that lies exactly on the chord but keeps one that
        // deviates from the global chord, even at zero tolerance.
        let line = [(0.0, 0.0), (1.0, 0.0), (2.0, 0.0), (3.0, 1.0)];
        let s = rdp(&line, 0.0);
        assert_eq!(s, vec![(0.0, 0.0), (2.0, 0.0), (3.0, 1.0)]);
        // With a tolerance above that deviation the whole line collapses.
        assert_eq!(rdp(&line, 1.0), vec![(0.0, 0.0), (3.0, 1.0)]);

        // A closed unit square stays four points under a small tolerance, even
        // when its edges are densely sampled.
        let sq = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
        let mut many = Vec::new();
        for w in sq.windows(2) {
            for k in 0..4 {
                let t = k as f64 / 4.0;
                many.push((
                    w[0].0 + (w[1].0 - w[0].0) * t,
                    w[0].1 + (w[1].1 - w[0].1) * t,
                ));
            }
        }
        assert_eq!(simplify_closed(&many, 1e-9).len(), 4);

        // Degenerate input does not panic.
        assert!(simplify_closed(&[], 0.1).is_empty());
        assert_eq!(simplify_closed(&[(1.0, 2.0)], 0.1).len(), 1);
        assert_eq!(
            simplify_closed(&[(1.0, 2.0), (1.0, 2.0)], 0.1),
            vec![(1.0, 2.0)]
        );
        assert_eq!(drop_collinear(&[(0.0, 0.0), (1.0, 0.0)], 0.1).len(), 2);

        // cell_segments covers every case with at most two segments.
        for k in 0u8..16 {
            assert!(cell_segments(k).len() <= 2, "case {k}");
        }
        assert!(cell_segments(0).is_empty());
        assert!(cell_segments(15).is_empty());
    }
}
