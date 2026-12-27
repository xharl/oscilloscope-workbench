//! DXF importer: 2D CAD entities -> `Geo` strokes.
//!
//! Supported entities: `LINE`, `LWPOLYLINE` (bulges are tessellated into arc
//! segments), `POLYLINE` (2D and 3D), `CIRCLE`, `ARC`, `ELLIPSE`, `SPLINE`.
//! Everything else (text, dimensions, hatches, block inserts, polygon meshes)
//! is skipped: blocks are not resolved, so a drawing that lives entirely in
//! block references imports as empty.
//!
//! # Layers and groups
//!
//! Every layer name that appears in the file — declared in the `LAYER` table
//! or referenced by an entity — is collected, sorted lexicographically and
//! mapped to a `u16` group index by its position in that sorted list. The
//! mapping is therefore stable for a given drawing and independent of entity
//! order; `SelectByGroup` can filter a single layer afterwards.
//!
//! # Tolerance
//!
//! `ImportOptions::tolerance` is interpreted in **DXF drawing units**: the
//! coordinates are imported as-is, so geometry and tolerance share one unit.
//! Circular arcs and bulges are tessellated so the chord sagitta of every
//! segment is at most `tolerance`; splines are sampled densely and then
//! simplified with Ramer–Douglas–Peucker at the same tolerance.
//!
//! The segment count is derived from the sagitta rule in a form that stays
//! accurate when `tolerance / radius` underflows the `1 - cos` identity (a
//! radius of `1e17` at the default `0.002` tolerance), and it is clamped to
//! [`MAX_SEGMENTS`]: an unreachably fine tolerance draws the cap instead of
//! allocating an unbounded polyline.
//!
//! # Extreme angles
//!
//! `ARC` start/end angles (degrees) and `ELLIPSE` start/end parameters
//! (radians) are reduced modulo one turn to a sweep in `(0, TAU]` — a curve
//! whose end equals its start is a full turn, not an empty one. An angle whose
//! magnitude exceeds [`MAX_ANGLE_RAD`] cannot be placed on a circle at all
//! (`ulp` of the angle is then wider than a full turn), so that entity carries
//! no importable geometry and is skipped, exactly like a zero-radius circle.
//!
//! # Z and order
//!
//! 2D entities import with `z = 0`; a 3D `POLYLINE` keeps its vertex `z`
//! (depth). Strokes appear in the `ENTITIES` visit order — DXF carries no
//! travel order, and the scan order solver is a later stage.

use std::collections::{BTreeMap, BTreeSet};
use std::f64::consts::TAU;
use std::io::Cursor;

use dxf::entities::{EntityType, Spline};
use dxf::{Drawing, Point};
use owb_core::geo::{Geo, GeoBuilder, P3};

use crate::{ImportError, ImportOptions, ImportResult};

/// Hard cap on the segments a single curve is split into (memory guard).
const MAX_SEGMENTS: usize = 65_536;

/// Largest angle magnitude (radians) `f64` can still place on a circle: the
/// `ulp` of the value is `2^-52 * |angle|`, which reaches a full turn at
/// `TAU * 2^52` (~2.83e16 rad, ~1.6e18 deg). Beyond it an angle cannot be
/// reduced modulo `TAU` at all — `1e20` degrees in radians is `1.7e18`, whose
/// `ulp` is ~256 rad — so an entity carrying one is skipped.
const MAX_ANGLE_RAD: f64 = 4.503_599_627_370_496e15 * TAU;

/// A bulge whose sagitta is below this fraction of the tolerance is emitted
/// as a straight chord instead of an arc.
const FLAT_BULGE_FRACTION: f64 = 0.5;

/// Coincident-point test used to drop duplicated generated points (DXF units).
const POINT_EPS: f64 = 1e-9;

/// `POLYLINE` flags for polygon mesh (64) and polyface mesh (128).
const POLYLINE_MESH_FLAGS: i32 = 64 | 128;

/// Parse a DXF byte slice into a `Geo`. Malformed input is an `ImportError`,
/// never a panic; an empty slice is an empty `Geo` (an empty file has no
/// geometry, and a valid drawing with no entities imports as empty as well).
pub fn import(bytes: &[u8], opts: &ImportOptions) -> ImportResult {
    if bytes.is_empty() {
        return Ok(Geo::new());
    }
    let mut reader = Cursor::new(bytes);
    let drawing = Drawing::load(&mut reader)
        .map_err(|e| ImportError(format!("dxf: cannot parse file: {e}")))?;
    Ok(convert(&drawing, opts))
}

fn convert(drawing: &Drawing, opts: &ImportOptions) -> Geo {
    let tol = tolerance(opts);
    let groups = layer_groups(drawing);
    let mut out = GeoBuilder::new();
    for entity in drawing.entities() {
        let group = groups.get(&entity.common.layer).copied().unwrap_or(0);
        emit_entity(&entity.specific, group, tol, &mut out);
    }
    out.build()
}

fn tolerance(opts: &ImportOptions) -> f64 {
    let t = opts.tolerance;
    if t.is_finite() && t > 0.0 {
        t
    } else {
        // Non-positive / NaN tolerance: as fine as the segment cap allows.
        1e-6
    }
}

/// Sorted layer-name -> group index map (see the module docs).
fn layer_groups(drawing: &Drawing) -> BTreeMap<String, u16> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for layer in drawing.layers() {
        names.insert(layer.name.clone());
    }
    for entity in drawing.entities() {
        names.insert(entity.common.layer.clone());
    }
    names
        .into_iter()
        .enumerate()
        .map(|(i, name)| (name, u16::try_from(i).unwrap_or(u16::MAX)))
        .collect()
}

//------------------------------------------------------------------------------
// Entities
//------------------------------------------------------------------------------

/// A polyline vertex: position plus the bulge of the segment that starts here.
#[derive(Clone, Copy)]
struct Vert {
    x: f64,
    y: f64,
    z: f64,
    bulge: f64,
}

impl Vert {
    fn pos(&self, keep_z: bool) -> P3 {
        [self.x, self.y, if keep_z { self.z } else { 0.0 }]
    }
}

fn emit_entity(e: &EntityType, group: u16, tol: f64, out: &mut GeoBuilder) {
    match e {
        EntityType::Line(l) => {
            emit_open(
                vec![[l.p1.x, l.p1.y, 0.0], [l.p2.x, l.p2.y, 0.0]],
                group,
                out,
            );
        }
        EntityType::LwPolyline(p) => {
            let verts: Vec<Vert> = p
                .vertices
                .iter()
                .map(|v| Vert {
                    x: v.x,
                    y: v.y,
                    z: 0.0,
                    bulge: v.bulge,
                })
                .collect();
            emit_polyline(&verts, p.is_closed(), false, tol, group, out);
        }
        EntityType::Polyline(p) => {
            if p.flags & POLYLINE_MESH_FLAGS != 0 {
                return; // polygon / polyface meshes are not curves
            }
            let keep_z = p.is_3d_polyline();
            let verts: Vec<Vert> = p
                .vertices()
                .map(|v| Vert {
                    x: v.location.x,
                    y: v.location.y,
                    z: v.location.z,
                    bulge: v.bulge,
                })
                .collect();
            emit_polyline(&verts, p.is_closed(), keep_z, tol, group, out);
        }
        EntityType::Circle(c) => emit_circle(&c.center, c.radius, tol, group, out),
        EntityType::Arc(a) => emit_arc(
            &a.center,
            a.radius,
            a.start_angle,
            a.end_angle,
            tol,
            group,
            out,
        ),
        EntityType::Ellipse(el) => emit_ellipse(el, tol, group, out),
        EntityType::Spline(s) => emit_spline(s, tol, group, out),
        _ => {}
    }
}

fn emit_open(pts: Vec<P3>, group: u16, out: &mut GeoBuilder) {
    let pts = dedupe(pts);
    if pts.len() >= 2 {
        out.stroke(pts, 1.0, group);
    }
}

fn emit_closed(pts: Vec<P3>, group: u16, out: &mut GeoBuilder) {
    // A closed stroke implies the closing segment; drop a duplicated end point.
    let mut pts = dedupe(pts);
    if pts.len() > 2 && same(pts[pts.len() - 1], pts[0]) {
        pts.pop();
    }
    match pts.len() {
        0 | 1 => {}
        2 => {
            out.stroke(pts, 1.0, group);
        }
        _ => {
            out.stroke_closed(pts, 1.0, group);
        }
    }
}

fn emit_polyline(
    verts: &[Vert],
    closed: bool,
    keep_z: bool,
    tol: f64,
    group: u16,
    out: &mut GeoBuilder,
) {
    if verts.len() < 2 {
        return;
    }
    let n = verts.len();
    let mut pts: Vec<P3> = Vec::with_capacity(n + 8);
    push_pt(&mut pts, verts[0].pos(keep_z));
    let segs = if closed { n } else { n - 1 };
    for i in 0..segs {
        let a = verts[i];
        let b = verts[(i + 1) % n];
        let pa = a.pos(keep_z);
        let pb = b.pos(keep_z);
        if a.bulge.is_finite() && a.bulge != 0.0 {
            append_bulge_arc(&mut pts, pa, pb, a.bulge, tol);
        } else {
            push_pt(&mut pts, pb);
        }
    }
    if closed {
        emit_closed(pts, group, out)
    } else {
        emit_open(pts, group, out)
    }
}

/// Append the arc described by `bulge` from `a` to `b`, excluding `a` and
/// ending exactly on `b`. Positive bulge is a counter-clockwise arc (DXF
/// group code 42), so with a left-to-right chord it dips below the chord.
fn append_bulge_arc(out: &mut Vec<P3>, a: P3, b: P3, bulge: f64, tol: f64) {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let chord = (dx * dx + dy * dy).sqrt();
    if !(chord.is_finite() && chord > 0.0) {
        push_pt(out, b);
        return;
    }
    // A shallow bulge deviates less than half a tolerance: keep the chord.
    let sagitta = (chord / 2.0) * bulge.abs();
    if !sagitta.is_finite() || sagitta <= FLAT_BULGE_FRACTION * tol {
        push_pt(out, b);
        return;
    }
    let theta = 4.0 * bulge.atan(); // signed included angle
    let h = (chord / 2.0) / (theta / 2.0).tan(); // chord midpoint -> centre
    let (ux, uy) = (dx / chord, dy / chord);
    let (nx, ny) = (-uy, ux); // left normal of the chord
    let cx = (a[0] + b[0]) / 2.0 + nx * h;
    let cy = (a[1] + b[1]) / 2.0 + ny * h;
    let r = ((a[0] - cx).powi(2) + (a[1] - cy).powi(2)).sqrt();
    if !(cx.is_finite() && cy.is_finite() && r.is_finite() && r > 0.0) || !theta.is_finite() {
        push_pt(out, b);
        return;
    }
    let a0 = (a[1] - cy).atan2(a[0] - cx);
    let n = arc_segments(r, theta, tol).max(1);
    let z = b[2];
    for i in 1..=n {
        let t = a0 + theta * (i as f64) / (n as f64);
        push_pt(out, [cx + r * t.cos(), cy + r * t.sin(), z]);
    }
    if let Some(last) = out.last_mut() {
        *last = b; // snap exactly onto the vertex
    }
}

fn emit_circle(center: &Point, radius: f64, tol: f64, group: u16, out: &mut GeoBuilder) {
    let r = radius.abs();
    if !r.is_finite() || r <= 0.0 {
        return;
    }
    let n = arc_segments(r, TAU, tol).max(4);
    let mut pts = Vec::with_capacity(n);
    for i in 0..n {
        let t = TAU * (i as f64) / (n as f64);
        pts.push([center.x + r * t.cos(), center.y + r * t.sin(), 0.0]);
    }
    emit_closed(pts, group, out);
}

/// `ARC` runs counter-clockwise from `start_deg` to `end_deg` (DXF spec).
fn emit_arc(
    center: &Point,
    radius: f64,
    start_deg: f64,
    end_deg: f64,
    tol: f64,
    group: u16,
    out: &mut GeoBuilder,
) {
    let r = radius.abs();
    if !r.is_finite() || r <= 0.0 {
        return;
    }
    let a0 = start_deg.to_radians();
    let Some(sweep) = turn_sweep(a0, end_deg.to_radians() - a0) else {
        return;
    };
    let n = arc_segments(r, sweep, tol).max(1);
    let mut pts = Vec::with_capacity(n + 1);
    for i in 0..=n {
        let t = a0 + sweep * (i as f64) / (n as f64);
        pts.push([center.x + r * t.cos(), center.y + r * t.sin(), 0.0]);
    }
    emit_open(pts, group, out);
}

fn emit_ellipse(el: &dxf::entities::Ellipse, tol: f64, group: u16, out: &mut GeoBuilder) {
    let (ax, ay) = (el.major_axis.x, el.major_axis.y);
    let a = (ax * ax + ay * ay).sqrt();
    let ratio = el.minor_axis_ratio;
    if !a.is_finite() || a <= 0.0 || !ratio.is_finite() {
        return;
    }
    // Minor axis = normal x major axis, scaled by the axis ratio (2D: normal z).
    let (bx, by) = (-ay * ratio, ax * ratio);
    let b = a * ratio.abs();
    let start = el.start_parameter;
    let Some(sweep) = turn_sweep(start, el.end_parameter - start) else {
        return;
    };
    let closed = sweep >= TAU - 1e-9;
    // Tightest curvature radius of an ellipse is b^2/a (at the minor axis end).
    let r_tight = if b > 0.0 { (b * b) / a.max(b) } else { a };
    let n = arc_segments(r_tight, sweep, tol).max(if closed { 4 } else { 1 });
    let steps = if closed { n } else { n + 1 };
    let mut pts = Vec::with_capacity(steps);
    for i in 0..steps {
        let t = start + sweep * (i as f64) / (n as f64);
        let (ct, st) = (t.cos(), t.sin());
        pts.push([
            el.center.x + ax * ct + bx * st,
            el.center.y + ay * ct + by * st,
            0.0,
        ]);
    }
    if closed {
        emit_closed(pts, group, out)
    } else {
        emit_open(pts, group, out)
    }
}

fn emit_spline(s: &Spline, tol: f64, group: u16, out: &mut GeoBuilder) {
    let pts = spline_points(s, tol);
    if s.is_closed() {
        emit_closed(pts, group, out)
    } else {
        emit_open(pts, group, out)
    }
}

//------------------------------------------------------------------------------
// Flattening
//------------------------------------------------------------------------------

/// Reduce a curve's signed sweep (radians) into `(0, TAU]`, in constant time.
///
/// `None` when the angle is unrepresentable — `start` itself, or the sweep,
/// beyond [`MAX_ANGLE_RAD`] (or non-finite). Such an entity is skipped: reducing
/// an angle that large modulo `TAU` yields pure rounding noise, so there is no
/// geometry to import. This replaces the old `while sweep <= 0.0 { sweep += TAU }`,
/// which never terminated once the ulp of `sweep` exceeded `TAU` (start `1e20`
/// degrees, end `0`: adding `TAU` cannot change the value).
fn turn_sweep(start: f64, raw: f64) -> Option<f64> {
    if !start.is_finite() || !raw.is_finite() {
        return None;
    }
    if start.abs() > MAX_ANGLE_RAD || raw.abs() > MAX_ANGLE_RAD {
        return None;
    }
    // A sweep that is a whole number of turns is one full turn: DXF arcs run
    // counter-clockwise from start to end, and ending where you started draws
    // the curve, not nothing.
    let reduced = raw.rem_euclid(TAU);
    Some(if reduced > 0.0 { reduced } else { TAU })
}

/// Number of chords of `sweep` radians at `radius` whose sagitta stays within
/// `tol`: a chord spanning `d` radians sags `r * (1 - cos(d/2))`.
fn arc_segments(radius: f64, sweep: f64, tol: f64) -> usize {
    let r = radius.abs();
    if !r.is_finite() || r <= 0.0 || !sweep.is_finite() || sweep == 0.0 {
        return 1;
    }
    // `1 - tol/r` rounds to exactly 1.0 once `tol/r` falls below the ulp of 1.0
    // (r = 1e17 at the default tolerance), and `acos(1) = 0` would collapse the
    // curve to a single segment. The small-angle expansion of the same rule,
    // `d ~ 2 * sqrt(2 tol / r)`, keeps full precision there.
    let step = if tol < r * 1e-4 {
        2.0 * (2.0 * tol / r).sqrt()
    } else {
        2.0 * (1.0 - (tol / r).clamp(-1.0, 1.0)).acos()
    };
    if !step.is_finite() || step <= 0.0 {
        return 1;
    }
    let n = (sweep.abs() / step).ceil();
    if !n.is_finite() {
        return MAX_SEGMENTS;
    }
    (n as usize).clamp(1, MAX_SEGMENTS)
}

//------------------------------------------------------------------------------
// Splines
//------------------------------------------------------------------------------

/// Flatten a `SPLINE`. Control points with knots/weights are evaluated with
/// de Boor's algorithm; a spline that only carries fit points is used as a
/// polyline (fit points lie on the curve).
fn spline_points(s: &Spline, tol: f64) -> Vec<P3> {
    let cp: Vec<P3> = s.control_points.iter().map(|p| [p.x, p.y, p.z]).collect();
    if cp.len() < 2 {
        let fit: Vec<P3> = s.fit_points.iter().map(|p| [p.x, p.y, 0.0]).collect();
        return simplify(&fit, tol);
    }
    let n = cp.len();
    let degree = (s.degree_of_curve.max(1) as usize).min(n - 1);
    let knots = if s.knot_values.len() == n + degree + 1 {
        s.knot_values.clone()
    } else {
        clamped_uniform_knots(n, degree)
    };
    let weights = if s.weight_values.len() == n
        && s.weight_values.iter().all(|w| w.is_finite() && *w > 0.0)
    {
        s.weight_values.clone()
    } else {
        vec![1.0; n]
    };
    let (u0, u1) = (knots[degree], knots[n]);
    if !u0.is_finite() || !u1.is_finite() || u1 <= u0 {
        return Vec::new();
    }
    let samples = (n * 16).clamp(32, 1024);
    let mut raw = Vec::with_capacity(samples + 1);
    for i in 0..=samples {
        let u = u0 + (u1 - u0) * (i as f64) / (samples as f64);
        raw.push(de_boor(&cp, &weights, &knots, degree, u));
    }
    simplify(&raw, tol)
}

/// Clamped uniform knot vector for `n` control points of the given degree.
fn clamped_uniform_knots(n: usize, degree: usize) -> Vec<f64> {
    let m = n + degree + 1;
    (0..m)
        .map(|i| {
            if i <= degree {
                0.0
            } else if i >= n {
                1.0
            } else {
                (i - degree) as f64 / (n - degree) as f64
            }
        })
        .collect()
}

/// Rational de Boor evaluation at parameter `u`.
fn de_boor(cp: &[P3], weights: &[f64], knots: &[f64], degree: usize, u: f64) -> P3 {
    let n = cp.len();
    if n == 0 {
        return [0.0; 3];
    }
    if n == 1 || degree == 0 {
        return cp[0];
    }
    // Knot span: largest k with knots[k] <= u, clamped to [degree, n - 1].
    let mut k = degree;
    while k + 1 < n && u >= knots[k + 1] {
        k += 1;
    }
    let mut d: Vec<[f64; 4]> = Vec::with_capacity(degree + 1);
    for j in 0..=degree {
        let idx = k - degree + j;
        let w = weights.get(idx).copied().unwrap_or(1.0);
        let p = cp[idx];
        d.push([p[0] * w, p[1] * w, p[2] * w, w]);
    }
    for r in 1..=degree {
        for j in (r..=degree).rev() {
            let lo = knots[k - degree + j];
            let denom = knots[k + 1 + j - r] - lo;
            let alpha = if denom.abs() > 0.0 {
                (u - lo) / denom
            } else {
                0.0
            };
            let prev = d[j - 1];
            let cur = d[j];
            d[j] = [
                (1.0 - alpha) * prev[0] + alpha * cur[0],
                (1.0 - alpha) * prev[1] + alpha * cur[1],
                (1.0 - alpha) * prev[2] + alpha * cur[2],
                (1.0 - alpha) * prev[3] + alpha * cur[3],
            ];
        }
    }
    let h = d[degree];
    if h[3].abs() > f64::MIN_POSITIVE {
        [h[0] / h[3], h[1] / h[3], h[2] / h[3]]
    } else {
        [0.0; 3]
    }
}

//------------------------------------------------------------------------------
// Point list helpers
//------------------------------------------------------------------------------

fn same(a: P3, b: P3) -> bool {
    (a[0] - b[0]).abs() <= POINT_EPS
        && (a[1] - b[1]).abs() <= POINT_EPS
        && (a[2] - b[2]).abs() <= POINT_EPS
}

fn push_pt(pts: &mut Vec<P3>, p: P3) {
    if !p.iter().all(|v| v.is_finite()) {
        return;
    }
    if pts.last().map_or(true, |last| !same(*last, p)) {
        pts.push(p);
    }
}

fn dedupe(pts: Vec<P3>) -> Vec<P3> {
    let mut out: Vec<P3> = Vec::with_capacity(pts.len());
    for p in pts {
        push_pt(&mut out, p);
    }
    out
}

/// Ramer–Douglas–Peucker simplification; endpoints are always kept.
fn simplify(pts: &[P3], tol: f64) -> Vec<P3> {
    let src = dedupe(pts.to_vec());
    if src.len() <= 2 {
        return src;
    }
    let mut keep = vec![false; src.len()];
    keep[0] = true;
    keep[src.len() - 1] = true;
    let mut stack: Vec<(usize, usize)> = vec![(0, src.len() - 1)];
    while let Some((i, j)) = stack.pop() {
        if j <= i + 1 {
            continue;
        }
        let (a, b) = (src[i], src[j]);
        let mut worst = 0.0;
        let mut at = i;
        for k in (i + 1)..j {
            let d = seg_dist(src[k], a, b);
            if d > worst {
                worst = d;
                at = k;
            }
        }
        if worst > tol {
            keep[at] = true;
            stack.push((i, at));
            stack.push((at, j));
        }
    }
    src.iter()
        .zip(keep)
        .filter(|(_, k)| *k)
        .map(|(p, _)| *p)
        .collect()
}

fn seg_dist(p: P3, a: P3, b: P3) -> f64 {
    let ab = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let ap = [p[0] - a[0], p[1] - a[1], p[2] - a[2]];
    let len2 = ab[0] * ab[0] + ab[1] * ab[1] + ab[2] * ab[2];
    let t = if len2 > 0.0 {
        ((ap[0] * ab[0] + ap[1] * ab[1] + ap[2] * ab[2]) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = ap[0] - ab[0] * t;
    let dy = ap[1] - ab[1] * t;
    let dz = ap[2] - ab[2] * t;
    (dx * dx + dy * dy + dz * dz).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    //--- minimal ASCII DXF fixtures -----------------------------------------

    /// Wrap entity text into the smallest valid DXF (ENTITIES section + EOF).
    fn doc(entities: &str) -> Vec<u8> {
        format!("0\nSECTION\n2\nENTITIES\n{entities}0\nENDSEC\n0\nEOF\n").into_bytes()
    }

    /// Same, but with a LAYER table in front of the entities.
    fn doc_with_layers(layers: &[&str], entities: &str) -> Vec<u8> {
        let mut s = format!(
            "0\nSECTION\n2\nTABLES\n0\nTABLE\n2\nLAYER\n70\n{}\n",
            layers.len()
        );
        for name in layers {
            s.push_str(&format!(
                "0\nLAYER\n2\n{name}\n70\n0\n62\n7\n6\nCONTINUOUS\n"
            ));
        }
        s.push_str("0\nENDTAB\n0\nENDSEC\n");
        s.push_str(&format!(
            "0\nSECTION\n2\nENTITIES\n{entities}0\nENDSEC\n0\nEOF\n"
        ));
        s.into_bytes()
    }

    fn line(layer: &str, a: (f64, f64), b: (f64, f64)) -> String {
        format!(
            "0\nLINE\n8\n{layer}\n10\n{}\n20\n{}\n30\n0.0\n11\n{}\n21\n{}\n31\n0.0\n",
            a.0, a.1, b.0, b.1
        )
    }

    fn circle(layer: &str, c: (f64, f64), r: f64) -> String {
        format!(
            "0\nCIRCLE\n8\n{layer}\n10\n{}\n20\n{}\n30\n0.0\n40\n{r}\n",
            c.0, c.1
        )
    }

    fn arc(layer: &str, c: (f64, f64), r: f64, start: f64, end: f64) -> String {
        format!(
            "0\nARC\n8\n{layer}\n10\n{}\n20\n{}\n30\n0.0\n40\n{r}\n50\n{start}\n51\n{end}\n",
            c.0, c.1
        )
    }

    fn ellipse(
        layer: &str,
        c: (f64, f64),
        major: (f64, f64),
        ratio: f64,
        start: f64,
        end: f64,
    ) -> String {
        format!(
            "0\nELLIPSE\n8\n{layer}\n10\n{}\n20\n{}\n30\n0.0\n11\n{}\n21\n{}\n31\n0.0\n40\n{ratio}\n41\n{start}\n42\n{end}\n",
            c.0, c.1, major.0, major.1
        )
    }

    /// `verts` are `(x, y, bulge)`; the bulge starts at that vertex.
    fn lwpolyline(layer: &str, closed: bool, verts: &[(f64, f64, f64)]) -> String {
        let mut s = format!(
            "0\nLWPOLYLINE\n8\n{layer}\n90\n{}\n70\n{}\n",
            verts.len(),
            u8::from(closed)
        );
        for (x, y, b) in verts {
            s.push_str(&format!("10\n{x}\n20\n{y}\n42\n{b}\n"));
        }
        s
    }

    fn polyline(layer: &str, flags: i32, verts: &[(f64, f64, f64)]) -> String {
        let mut s = format!("0\nPOLYLINE\n8\n{layer}\n66\n1\n70\n{flags}\n");
        for (x, y, z) in verts {
            s.push_str(&format!(
                "0\nVERTEX\n8\n{layer}\n10\n{x}\n20\n{y}\n30\n{z}\n70\n32\n"
            ));
        }
        s.push_str(&format!("0\nSEQEND\n8\n{layer}\n"));
        s
    }

    fn spline(layer: &str, degree: i32, cps: &[(f64, f64)], knots: &[f64]) -> String {
        let n = cps.len();
        let mut s = format!(
            "0\nSPLINE\n8\n{layer}\n70\n8\n71\n{degree}\n72\n{}\n73\n{n}\n74\n0\n",
            knots.len()
        );
        for k in knots {
            s.push_str(&format!("40\n{k}\n"));
        }
        for (x, y) in cps {
            s.push_str(&format!("10\n{x}\n20\n{y}\n30\n0.0\n"));
        }
        s
    }

    fn opts(tol: f64) -> ImportOptions {
        ImportOptions {
            tolerance: tol,
            ..ImportOptions::default()
        }
    }

    fn geo_of(entities: &str) -> Geo {
        import(&doc(entities), &ImportOptions::default()).expect("dxf parses")
    }

    //--- acceptance ---------------------------------------------------------

    /// LINE (0,0)-(10,0) + CIRCLE centre (5,5) r=5: two strokes, length 10
    /// and ~2*pi*5 = 31.4.
    #[test]
    fn dxf_line_and_circle_give_two_strokes_with_expected_lengths() {
        let src = doc(&format!(
            "{}{}",
            line("0", (0.0, 0.0), (10.0, 0.0)),
            circle("0", (5.0, 5.0), 5.0)
        ));
        let geo = import(&src, &ImportOptions::default()).expect("parses");
        assert_eq!(geo.strokes.len(), 2);
        assert!((geo.stroke_length(0) - 10.0).abs() < 1e-12);
        let cl = geo.stroke_length(1);
        assert!((cl - 10.0 * PI).abs() < 0.05, "circle length {cl}");
        assert_eq!(geo.strokes[0].pts[0], [0.0, 0.0, 0.0]);
        assert_eq!(geo.strokes[0].pts[1], [10.0, 0.0, 0.0]);
        assert!(!geo.strokes[0].closed);
        assert!(geo.strokes[1].closed);
        assert_eq!(geo.strokes[0].id.0, 0);
        assert_eq!(geo.strokes[1].id.0, 1);
        assert_eq!(geo.strokes[0].group, 0);
        assert_eq!(geo.strokes[0].weight, 1.0);
        // every point of the circle lies on r = 5 around (5,5)
        for p in &geo.strokes[1].pts {
            let d = ((p[0] - 5.0).powi(2) + (p[1] - 5.0).powi(2)).sqrt();
            assert!((d - 5.0).abs() < 1e-9);
            assert_eq!(p[2], 0.0);
        }
    }

    #[test]
    fn dxf_two_layers_map_to_distinct_groups() {
        let src = doc(&format!(
            "{}{}",
            line("cut", (0.0, 0.0), (10.0, 0.0)),
            line("engrave", (0.0, 1.0), (10.0, 1.0))
        ));
        let geo = import(&src, &ImportOptions::default()).expect("parses");
        assert_eq!(geo.strokes.len(), 2);
        assert_ne!(geo.strokes[0].group, geo.strokes[1].group);
        // sorted layer order: "cut" -> 0, "engrave" -> 1
        assert_eq!(geo.strokes[0].group, 0);
        assert_eq!(geo.strokes[1].group, 1);
    }

    #[test]
    fn dxf_garbage_is_an_error() {
        assert!(import(
            b"this is not a dxf file at all\n",
            &ImportOptions::default()
        )
        .is_err());
        assert!(import(
            b"0\nSECTION\n2\nENTITIES\n0\nLINE\n10\nnot-a-number\n",
            &ImportOptions::default()
        )
        .is_err());
        assert!(import(&[0x00u8, 0xff, 0x03, 0x07], &ImportOptions::default()).is_err());
    }

    #[test]
    fn dxf_empty_input_is_an_empty_geo() {
        let geo = import(b"", &ImportOptions::default()).expect("empty slice");
        assert!(geo.is_empty());
        let geo = import(&doc(""), &ImportOptions::default()).expect("empty drawing");
        assert!(geo.is_empty());
    }

    //--- entities -----------------------------------------------------------

    #[test]
    fn dxf_lwpolyline_bulge_becomes_an_arc() {
        // bulge 1 is a semicircle of radius 1 from (0,0) to (2,0); a positive
        // bulge is counter-clockwise, so the arc dips below the chord.
        let geo = geo_of(&lwpolyline("0", false, &[(0.0, 0.0, 1.0), (2.0, 0.0, 0.0)]));
        assert_eq!(geo.strokes.len(), 1);
        let s = &geo.strokes[0];
        assert!(!s.closed);
        assert!(
            (s.length() - PI).abs() < 0.01,
            "semicircle length {}",
            s.length()
        );
        assert_eq!(s.pts[0], [0.0, 0.0, 0.0]);
        let last = s.pts[s.pts.len() - 1];
        assert!(last[0] - 2.0 < 1e-9 && last[1].abs() < 1e-9);
        let min_y = s.pts.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
        assert!((min_y + 1.0).abs() < 0.02, "min y {min_y}");
        let max_y = s.pts.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max);
        assert!(
            max_y.abs() < 1e-9,
            "arc must stay below the chord, got {max_y}"
        );
    }

    #[test]
    fn dxf_closed_lwpolyline_square_is_closed_perimeter() {
        let verts = [
            (0.0, 0.0, 0.0),
            (10.0, 0.0, 0.0),
            (10.0, 10.0, 0.0),
            (0.0, 10.0, 0.0),
        ];
        let geo = geo_of(&lwpolyline("0", true, &verts));
        assert_eq!(geo.strokes.len(), 1);
        assert!(geo.strokes[0].closed);
        assert_eq!(geo.strokes[0].pts.len(), 4);
        assert!((geo.stroke_length(0) - 40.0).abs() < 1e-9);
    }

    #[test]
    fn dxf_arc_is_a_counter_clockwise_quarter_circle() {
        let geo = geo_of(&arc("0", (0.0, 0.0), 10.0, 0.0, 90.0));
        assert_eq!(geo.strokes.len(), 1);
        let s = &geo.strokes[0];
        assert!(!s.closed);
        assert!((geo.stroke_length(0) - 5.0 * PI).abs() < 0.05);
        assert!(s.pts[0][0] - 10.0 < 1e-9 && s.pts[0][1].abs() < 1e-9);
        let e = s.pts[s.pts.len() - 1];
        assert!(e[0].abs() < 1e-9 && (e[1] - 10.0).abs() < 1e-9, "end {e:?}");
    }

    #[test]
    fn dxf_ellipse_half_perimeter() {
        let src = doc(&ellipse("0", (0.0, 0.0), (10.0, 0.0), 0.5, 0.0, PI));
        let geo = import(&src, &ImportOptions::default()).expect("parses");
        assert_eq!(geo.strokes.len(), 1);
        let s = &geo.strokes[0];
        assert!(!s.closed);
        // Ramanujan: half of the a=10, b=5 ellipse perimeter is ~24.22.
        let len = geo.stroke_length(0);
        assert!((len - 24.221).abs() < 0.2, "half ellipse length {len}");
        assert_eq!((s.pts[0][0], s.pts[0][1]), (10.0, 0.0));
        let max_y = s.pts.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max);
        assert!((max_y - 5.0).abs() < 0.05, "max y {max_y}");
    }

    #[test]
    fn dxf_3d_polyline_keeps_z() {
        let src = doc(&polyline("0", 8, &[(0.0, 0.0, 1.0), (10.0, 0.0, 2.0)]));
        let geo = import(&src, &ImportOptions::default()).expect("parses");
        assert_eq!(geo.strokes.len(), 1);
        let s = &geo.strokes[0];
        assert_eq!(s.pts.len(), 2);
        assert_eq!(s.pts[0], [0.0, 0.0, 1.0]);
        assert_eq!(s.pts[1], [10.0, 0.0, 2.0]);
        assert!((s.length() - 101.0f64.sqrt()).abs() < 1e-9);
    }

    #[test]
    fn dxf_2d_polyline_forces_z_zero() {
        let src = doc(&polyline("0", 0, &[(0.0, 0.0, 5.0), (10.0, 0.0, 5.0)]));
        let geo = import(&src, &ImportOptions::default()).expect("parses");
        assert_eq!(geo.strokes.len(), 1);
        assert!(geo.strokes[0].pts.iter().all(|p| p[2] == 0.0));
    }

    #[test]
    fn dxf_open_polyline_trailing_bulge_is_ignored() {
        // A bulge belongs to the segment that starts at its vertex, so the
        // bulge on the last vertex of an open polyline draws no arc.
        let src = doc(&polyline("0", 0, &[(0.0, 0.0, 0.0), (2.0, 0.0, 1.0)]));
        let geo = import(&src, &ImportOptions::default()).expect("parses");
        assert_eq!(geo.strokes.len(), 1);
        assert!((geo.stroke_length(0) - 2.0).abs() < 1e-12);
    }

    #[test]
    fn dxf_closed_polyline_wraps_the_last_bulge() {
        // Two vertices with opposite semicircle bulges: a full circle of r = 1.
        let verts = [(0.0, 0.0, 1.0), (2.0, 0.0, 1.0)];
        let src = doc(&lwpolyline("0", true, &verts));
        let geo = import(&src, &ImportOptions::default()).expect("parses");
        assert_eq!(geo.strokes.len(), 1);
        assert!(geo.strokes[0].closed);
        assert!(
            (geo.stroke_length(0) - 2.0 * PI).abs() < 0.02,
            "circle length {}",
            geo.stroke_length(0)
        );
    }

    #[test]
    fn dxf_spline_degree_one_is_a_straight_line() {
        let src = doc(&spline(
            "0",
            1,
            &[(0.0, 0.0), (10.0, 0.0)],
            &[0.0, 0.0, 1.0, 1.0],
        ));
        let geo = import(&src, &ImportOptions::default()).expect("parses");
        assert_eq!(geo.strokes.len(), 1);
        assert_eq!(geo.strokes[0].pts.len(), 2);
        assert!((geo.stroke_length(0) - 10.0).abs() < 1e-9);
    }

    #[test]
    fn dxf_spline_quadratic_hits_the_bezier_apex() {
        // Clamped degree-2 spline == quadratic Bezier through (0,0), (5,10), (10,0).
        let src = doc(&spline(
            "0",
            2,
            &[(0.0, 0.0), (5.0, 10.0), (10.0, 0.0)],
            &[0.0, 0.0, 0.0, 1.0, 1.0, 1.0],
        ));
        let geo = import(&src, &ImportOptions::default()).expect("parses");
        assert_eq!(geo.strokes.len(), 1);
        let s = &geo.strokes[0];
        // B(t) = (10t, 20t(1-t)): arc length = 10*int_0^1 sqrt(1+4v^2) dv ~= 14.79
        assert!((s.length() - 14.789).abs() < 0.05, "length {}", s.length());
        let mid = s.pts.iter().fold([0.0f64; 3], |best, p| {
            if (p[0] - 5.0).abs() < (best[0] - 5.0).abs() {
                *p
            } else {
                best
            }
        });
        assert!((mid[1] - 5.0).abs() < 0.05, "apex {mid:?}");
        assert_eq!((s.pts[0][0], s.pts[0][1]), (0.0, 0.0));
        let end = s.pts[s.pts.len() - 1];
        assert!((end[0] - 10.0).abs() < 1e-9 && end[1].abs() < 1e-9);
    }

    //--- structure ----------------------------------------------------------

    #[test]
    fn dxf_entity_order_is_file_order() {
        let src = doc(&format!(
            "{}{}{}",
            line("0", (0.0, 0.0), (1.0, 0.0)),
            line("0", (0.0, 1.0), (1.0, 1.0)),
            line("0", (0.0, 2.0), (1.0, 2.0))
        ));
        let geo = import(&src, &ImportOptions::default()).expect("parses");
        assert_eq!(geo.strokes.len(), 3);
        for (i, s) in geo.strokes.iter().enumerate() {
            assert_eq!(s.id.0, i as u32);
            assert!((s.pts[0][1] - i as f64).abs() < 1e-12);
        }
    }

    #[test]
    fn dxf_layer_table_contributes_group_indices() {
        let src = doc_with_layers(&["zeta", "alpha"], &line("alpha", (0.0, 0.0), (1.0, 0.0)));
        let geo = import(&src, &ImportOptions::default()).expect("parses");
        assert_eq!(geo.strokes.len(), 1);
        // sorted layer names: "alpha" -> 0, "zeta" -> 1
        assert_eq!(geo.strokes[0].group, 0);
    }

    #[test]
    fn dxf_tolerance_controls_circle_tessellation() {
        let src = doc(&circle("0", (0.0, 0.0), 5.0));
        let fine = import(&src, &opts(0.002)).expect("parses");
        let coarse = import(&src, &opts(0.5)).expect("parses");
        assert!(
            fine.strokes[0].pts.len() > coarse.strokes[0].pts.len(),
            "{} vs {}",
            fine.strokes[0].pts.len(),
            coarse.strokes[0].pts.len()
        );
        assert!((fine.stroke_length(0) - 10.0 * PI).abs() < 0.05);
        assert!((coarse.stroke_length(0) - 10.0 * PI).abs() < 2.0);
    }

    #[test]
    fn issue_4_arc_and_ellipse_with_huge_sweep_terminate() {
        // Regression for #4: `while sweep <= 0.0 { sweep += TAU }` never ends
        // once `|sweep|` is large enough that its ulp exceeds TAU (start 1e20
        // deg, end 0). The import must return a bounded result, never spin.
        let t0 = std::time::Instant::now();

        // Fixture from the issue: start angle 1e20 deg is beyond what f64 can
        // resolve modulo a turn.
        let src = doc(&arc("0", (0.0, 0.0), 1.0, 1e20, 0.0));
        let huge = import(&src, &ImportOptions::default()).expect("not an error");
        assert!(
            huge.strokes.len() <= 1,
            "at most one stroke, got {}",
            huge.strokes.len()
        );

        // 1e12 deg is resolvable (ulp(1.7e10 rad) ~ 2e-6 rad) but still needs
        // ~1e12 `+= TAU` steps in the old loop: it must import as a bounded arc.
        let src = doc(&arc("0", (0.0, 0.0), 1.0, 1e12, 0.0));
        let big = import(&src, &ImportOptions::default()).expect("not an error");
        assert_eq!(big.strokes.len(), 1, "a resolvable sweep still draws");
        assert!(
            big.strokes[0].pts.len() <= MAX_SEGMENTS + 1,
            "{} points exceeds the segment cap",
            big.strokes[0].pts.len()
        );

        // Same defect in ELLIPSE: group 41 = 1e20, group 42 = 0.0.
        let src = doc(&ellipse("0", (0.0, 0.0), (1.0, 0.0), 0.5, 1e20, 0.0));
        let el = import(&src, &ImportOptions::default()).expect("not an error");
        assert!(el.strokes.len() <= 1, "{}", el.strokes.len());

        for geo in [&huge, &big, &el] {
            for s in &geo.strokes {
                assert!(
                    s.pts.len() <= MAX_SEGMENTS + 1,
                    "{} points exceeds the cap",
                    s.pts.len()
                );
                assert!(
                    s.pts.iter().all(|p| p.iter().all(|v| v.is_finite())),
                    "no NaN/inf points"
                );
            }
        }

        let took = t0.elapsed();
        assert!(
            took < std::time::Duration::from_secs(2),
            "tessellation must be bounded, took {took:?}"
        );
    }

    #[test]
    fn issue_5_circle_with_huge_radius_hits_the_segment_cap() {
        // Regression for #5: `1.0 - tol/r` rounds to 1.0 for r = 1e17, so
        // acos(1) = 0 collapsed the circle to the `.max(4)` floor. The segment
        // count must come from the sagitta rule (small-angle form) and clamp to
        // the documented cap.
        let src = doc(&circle("0", (0.0, 0.0), 1e17));
        let geo = import(&src, &ImportOptions::default()).expect("parses");
        assert_eq!(geo.strokes.len(), 1);
        assert!(geo.strokes[0].closed);
        let n = geo.strokes[0].pts.len();
        assert_eq!(n, MAX_SEGMENTS, "r=1e17 must hit the cap, got {n} points");

        // Still a circle: every vertex sits on r = 1e17 (checked relatively,
        // the absolute gap between vertices is ~9.6e12).
        let r = 1e17f64;
        for p in &geo.strokes[0].pts {
            let d = (p[0] * p[0] + p[1] * p[1]).sqrt();
            assert!((d - r).abs() <= r * 1e-12, "off-circle point distance {d}");
        }
    }

    #[test]
    fn dxf_degenerate_and_unsupported_entities_are_skipped() {
        let text = "0\nTEXT\n8\n0\n10\n0.0\n20\n0.0\n30\n0.0\n40\n1.0\n1\nhello\n";
        let src = doc(&format!(
            "{}{}{}",
            circle("0", (1.0, 1.0), 0.0), // zero radius: no geometry
            text,                         // unsupported entity type
            line("0", (0.0, 0.0), (10.0, 0.0))
        ));
        let geo = import(&src, &ImportOptions::default()).expect("parses");
        assert_eq!(geo.strokes.len(), 1);
        assert!((geo.stroke_length(0) - 10.0).abs() < 1e-12);
    }
}
