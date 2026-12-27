//! Morph between two geometries.
//!
//! PLAN (written before the code; keep in sync with the implementation).
//!
//! # Purpose
//!
//! `MorphPlan::build(a, b, mode)` solves the correspondence between two `Geo`s
//! **once**; `eval(t)` then costs O(K) per frame. Inputs are required to be
//! topologically static (architecture §9.3) — animate *after* the morph.
//!
//! # Pipeline
//!
//! 1. **Match strokes** (`MorphMode`):
//! - `Pair` — stroke `i` of `a` ↔ stroke `i` of `b`. If the stroke counts
//! differ the request is not a pairing, so the plan falls back to `Auto`.
//! - `Auto` — greedy nearest-centroid matching over all `(i, j)` candidate
//! pairs, sorted by (squared centroid distance, i, j) so ties resolve to the
//! lower indices. Every matched pair is kept; the surplus `a` strokes are
//! *collapsed to a point* (they shrink to their own centroid). Surplus `b`
//! strokes have no `a` stroke to attach to and therefore cannot appear in
//! the output, whose topology is `a`'s; they are dropped (documented
//! limitation, see "Topology" below).
//! - `Single` — each side is concatenated (stroke visit order; closed members
//! repeat their first point so the loop is drawn before the jump) into one
//! open stroke, then the two single strokes are matched. A side that is
//! already a single stroke keeps it verbatim, including its `closed` flag.
//!
//! 2. **Equalise point counts.** Per matched pair,
//! `K_pair = max(points in a's stroke, points in b's stroke)`; both sides are
//! arc-length resampled to `K_pair` points. `points()` = `K` = `Σ K_pair`,
//! i.e. the total point count of the plan. `K ≥ max(total points of a, total
//! points of b)`, with equality when one side dominates in every pair.
//! - Resampling convention: an **open** stroke of `k` points samples
//! `s_j = j·L/(k-1)` (both endpoints included); a **closed** stroke samples
//! `s_j = j·L/k` (`k` distinct points, the closing segment implied).
//! A stroke that is already uniformly spaced in arc length therefore
//! survives resampling unchanged, which is what makes `eval(0) == a` and
//! `eval(1) == b` exact rather than approximate for such input. A **closed
//! two-point** stroke is a retrace (`Stroke::length` counts no closing
//! segment for it), so it is resampled with the open convention; treating
//! it as a loop would sample its midpoint and halve the stroke.
//!
//! 3. **Align each pair.** Direction (`forward` / `reversed`) and — for pairs
//! that are closed on both sides — a cyclic start offset are searched at a
//! coarse stride (`max(1, K_pair/32)`) and then refined at stride 1 around the
//! winning coarse candidate. The cost is `Σ_i |a_i − b_σ(i)|²` with
//! `σ(i) = start + dir·i (mod k)`. Candidates are visited in a fixed order
//! (forward before reversed, ascending offset) and only a *strictly* smaller
//! residual replaces the incumbent, so ties resolve to the first candidate and
//! the result is deterministic. Open pairs have no meaningful cyclic offset
//! (a shift would invent a join segment), so only reversal is tried.
//!
//! 4. **Procrustes (optional).** For the chosen alignment a similarity
//! `T(p) = s·R·p + t` (uniform scale, proper rotation `R` with
//! `det(R) = +1`, translation) maps `b`'s aligned points onto `a`'s.
//! - **Planar fast path.** When the aligned `a` and `b` points are planar
//! in the sense the old code always assumed — every `z` of each side
//! equals its first `z` bit-exactly (no epsilon) — the historical 2D
//! closed form runs unchanged: from the centred cross moment
//! `z = Σ u·conj(v)` (`u` = `a`-centred, `v` = `b`-centred),
//! `T(p) = w·p + t` in `xy` with `w = z / Σ|v|²`, `t = c_a − w·c_b`,
//! and `z` passed through untouched. Planar (`z = 0`) morphs therefore
//! stay bit-identical to the old output.
//! - **3D solve (Horn).** Otherwise Horn's unit-quaternion method solves
//! the similarity in closed form over the centred cross-covariance
//! `S = Σ u vᵀ`: assemble Horn's 4×4 symmetric matrix `N`, take the unit
//! eigenvector of its largest algebraic eigenvalue as the quaternion of
//! `R`, then `s = Σ u·(R v) / Σ|v|²` and `t = c_a − s·R·c_b`. A
//! quaternion always encodes a proper rotation, so a reflection is
//! never fitted. The 4×4 symmetric eigenproblem is solved with
//! deterministic Jacobi sweeps. The 3D solver needs at least 3 points;
//! fewer on this path keep no similarity.
//! - A similarity is kept only if all of its numbers are finite and it
//! strictly lowers the residual (`after < before·(1 − 1e−12)`);
//! otherwise `sim == None` and `eval` is a plain lerp.
//!
//! 5. **Store + evaluate.** The plan stores `a`'s resampled array (`from`), `b`'s
//! resampled array in **b's own order** (`to`), the alignment
//! (`start`, `rev`) and the optional similarity. `eval(t)` clamps `t` to
//! `[0, 1]`, returns `from` at `t = 0`, `to` at `t = 1`, and otherwise the
//! lerp along the aligned correspondence. The output `Geo` carries `a`'s
//! stroke structure (`id`, `weight`, `group`, `closed`, stroke order) and
//! `a.version + 1`.
//!
//! # Endpoint invariant vs. Procrustes
//!
//! Baking `T` into the stored `b` array would make `eval(1)` return `T(b)`, not
//! `b`, violating the contract. Instead the similarity is undone by a
//! parameter-dependent similarity family `S(t)` with `S(0) = I` and
//! `S(1) = T⁻¹`:
//!
//! ```text
//! p(t)      = S(t) · lerp(a_i, T(b_σ(i)), t)
//! S(t)(x)   = sc(t) · R(axis, −t·θ) · x + t · t_inv
//! sc(t)     = 1 + t·(1/s − 1)
//! t_inv     = −(1/s) · Rᵀ · t
//! ```
//!
//! Scale and translation interpolate linearly; the rotation runs along the
//! same axis at angle `−t·θ`, so the family is continuous and `S(1)` is
//! exactly `T⁻¹` (scale `1/s`, rotation `Rᵀ = R(axis, −θ)`, translation
//! `−(1/s)Rᵀt`). The planar path uses the same family with `θ` the planar
//! angle on `xy` and `z` untouched. Thus `p(0) = a`, `p(1) = T⁻¹T b = b`,
//! and the intermediate frames follow the aligned correspondence — which is
//! exactly what the rotation/scale alignment is for: a square and the same
//! square rotated 90° interpolate as a rotation of the square rather than as
//! a collapse through the middle. When no similarity is kept (`sim == None`,
//! the common case) `p(t)` is a plain lerp. `eval` also special-cases the
//! endpoints, so they are bit-exact, not just continuous.
//!
//! # Topology and edge cases
//!
//! - The output has exactly `a`'s strokes: `b`-only strokes cannot be shown
//! without inventing geometry, so `Auto` drops them. `Single` deliberately
//! changes topology to one stroke (that is the mode's contract).
//! - Either input empty (or an empty `Single` side) ⇒ empty plan; `eval` returns
//! an empty `Geo` (no panic, no placeholder body).
//! - Strokes with 0/1 points, zero length, or non-finite coordinates never
//! panic: they resample to repeats of their first point (or the origin).
//! - Degenerate Procrustes pairs are total and never panic or leak NaN into a
//! finite output:
//! - fewer than 3 points: the 3D solver declines (`sim == None`, plain
//! lerp); the planar fast path keeps the old 2D behaviour (which does fit
//! a 2-point pair);
//! - collinear pairs leave the rotation about the shared line free; Horn's
//! largest eigenvector still gives a deterministic proper rotation, kept
//! only when it lowers the residual;
//! - zero-variance pairs (`Σ|v|² = 0`, e.g. all points identical) and
//! identical point sets keep no similarity (there is no strict residual
//! decrease; for identical sets the fit would be the identity), so `eval`
//! is a plain lerp;
//! - non-finite coordinates reject the fit (`sim == None`); for finite
//! inputs every stored transform parameter is finite.
//! - `t` = NaN is treated as 0; ±∞ clamps to 0/1.
//! - Everything is `f64`, deterministic, allocation-only (no RNG, no clock, no
//! new dependencies).
//!
//! # Complexity
//!
//! Build is `O(K_pair · (2·K_pair/stride + 2·stride))` per pair for the search
//! (≈ `O(K_pair)` with stride `K_pair/32`), plus one Procrustes pass (the 3D
//! solve adds a constant-size 4×4 Jacobi eigensolve); `eval` is `O(K)` plus
//! `O(strokes)` for the per-pair trig, which is resolved once per pair per
//! `eval` rather than once per point (issue #55).
use owb_core::geo::{Geo, Stroke, StrokeId, P3};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MorphMode {
    /// Same stroke topology: stroke i of a -> stroke i of b.
    Pair,
    /// Nearest-centroid stroke matching (default).
    Auto,
    /// Concatenate each side into one stroke first.
    Single,
}

impl Default for MorphMode {
    /// The mode used when a caller names none: [`MorphMode::Auto`], the nearest-centroid
    /// matching the mode's own doc marks as the default.
    fn default() -> Self {
        Self::Auto
    }
}

/// A built correspondence: equal point counts on both sides, start points and
/// directions aligned, optional Procrustes alignment.
#[derive(Debug, Clone)]
pub struct MorphPlan {
    pairs: Vec<PairPlan>,
    /// Version stamped on every `eval` result (`a.version + 1`, saturated).
    version: u64,
}

/// One matched stroke pair: `k` points on each side plus the alignment.
#[derive(Debug, Clone)]
struct PairPlan {
    /// `a`-side points, resampled to `k`, never transformed.
    from: Vec<P3>,
    /// `b`-side points, resampled to `k`, in `b`'s own order.
    to: Vec<P3>,
    /// Index of the `b` point that corresponds to `from[0]`.
    start: usize,
    /// The correspondence runs through `b` backwards.
    rev: bool,
    /// Similarity mapping `b` onto `a`, undone across `t` (see module docs).
    sim: Option<Sim2>,
    /// Output stroke metadata, taken from `a`.
    id: StrokeId,
    weight: f32,
    group: u16,
    closed: bool,
}

impl PairPlan {
    /// `b` index corresponding to `from[i]`.
    fn b_index(&self, i: usize) -> usize {
        b_index(self.from.len(), self.start, self.rev, i)
    }
}

/// Per-pair similarity `p -> scale·R·p + t` mapping `b` onto `a`.
///
/// Structurally this is the historical 2D form when `rot3` is `None`:
/// `p -> scale·R(theta)·p + (tx, ty)` with `z` left alone (the planar fast
/// path, kept bit-identical). Non-planar pairs set `rot3` (axis-angle; `theta`
/// is then unused) and transform all three coordinates with `(tx, ty, tz)`.
#[derive(Debug, Clone, Copy)]
struct Sim2 {
    scale: f64,
    theta: f64,
    tx: f64,
    ty: f64,
    tz: f64,
    rot3: Option<Rot3>,
}

/// A 3D rotation stored as unit `axis` + `angle` (radians, `[0, π]`).
///
/// Horn's quaternion eigenvector is converted to axis-angle because the
/// unwind family `S(t)` must rotate about the *same* axis by `−t·angle`.
#[derive(Debug, Clone, Copy)]
struct Rot3 {
    axis: [f64; 3],
    angle: f64,
}

impl Rot3 {
    /// Rodrigues rotation `R(axis, angle) · p`.
    fn rotate(&self, p: P3) -> P3 {
        let (sin, cos) = self.angle.sin_cos();
        rotate_axis_angle(self.axis, sin, cos, p)
    }
}

/// Rodrigues rotation of `p` about unit `axis` with pre-resolved `sin`/`cos`.
fn rotate_axis_angle(axis: [f64; 3], sin: f64, cos: f64, p: P3) -> P3 {
    let dot = axis[0] * p[0] + axis[1] * p[1] + axis[2] * p[2];
    let cx = axis[1] * p[2] - axis[2] * p[1];
    let cy = axis[2] * p[0] - axis[0] * p[2];
    let cz = axis[0] * p[1] - axis[1] * p[0];
    let omc = 1.0 - cos;
    [
        p[0] * cos + cx * sin + axis[0] * dot * omc,
        p[1] * cos + cy * sin + axis[1] * dot * omc,
        p[2] * cos + cz * sin + axis[2] * dot * omc,
    ]
}

impl Sim2 {
    /// `p -> scale·R·p + t`, trig per call — the reference form. `eval`'s
    /// per-point path uses [`SimParams`] instead, which resolves the trig once
    /// per pair (issue #55); both compute the point identically, bit for bit.
    fn apply(&self, p: P3) -> P3 {
        if let Some(rot) = self.rot3 {
            let q = rot.rotate(p);
            return [
                self.scale * q[0] + self.tx,
                self.scale * q[1] + self.ty,
                self.scale * q[2] + self.tz,
            ];
        }
        let (sin, cos) = self.theta.sin_cos();
        [
            self.scale * (cos * p[0] - sin * p[1]) + self.tx,
            self.scale * (sin * p[0] + cos * p[1]) + self.ty,
            p[2],
        ]
    }

    /// Every part of [`Sim2::apply`] and of the unwind family `S(t)` that is
    /// constant for a whole frame, resolved once per stroke pair (issue #55).
    ///
    /// `S(t)`: the identity at `t = 0`, `self⁻¹` at `t = 1`, with scale, angle
    /// and translation interpolated linearly. Composing it with [`Sim2::apply`]
    /// at `t = 1` returns the original point, which is what keeps
    /// `eval(1) == b` exact.
    ///
    /// Bit-identity (planar path): `sin_cos` is called on the same angle
    /// expressions as the per-point code (`theta`, `-t·theta`) and the
    /// transforms in [`SimParams`] keep the original multiply/add order, so
    /// only the recomputation goes.
    fn params(&self, t: f64) -> SimParams {
        if let Some(rot) = self.rot3 {
            let (sin, cos) = rot.angle.sin_cos();
            let sc = 1.0 + t * (1.0 / self.scale - 1.0);
            let (un_sin, un_cos) = (-t * rot.angle).sin_cos();
            // Translation of `self⁻¹`: `-(1/s)·Rᵀ·t`, faded in by `t`.
            let (isin, icos) = (-rot.angle).sin_cos();
            let it = rotate_axis_angle(rot.axis, isin, icos, [self.tx, self.ty, self.tz]);
            let active = self.scale.is_finite() && self.scale > 0.0;
            return SimParams {
                scale: self.scale,
                sin: 0.0,
                cos: 1.0,
                tx: 0.0,
                ty: 0.0,
                sc,
                un_sin: 0.0,
                un_cos: 1.0,
                t_itx: 0.0,
                t_ity: 0.0,
                t,
                active,
                rot3: Some(Sim3Params {
                    axis: rot.axis,
                    sin,
                    cos,
                    scale: self.scale,
                    tx: self.tx,
                    ty: self.ty,
                    tz: self.tz,
                    sc,
                    un_sin,
                    un_cos,
                    t_itx: t * (-it[0] / self.scale),
                    t_ity: t * (-it[1] / self.scale),
                    t_itz: t * (-it[2] / self.scale),
                    t,
                    active,
                }),
            };
        }
        let (sin, cos) = self.theta.sin_cos();
        let sc = 1.0 + t * (1.0 / self.scale - 1.0);
        let (un_sin, un_cos) = (-t * self.theta).sin_cos();
        // Translation of `self⁻¹`, faded in by `t`.
        let itx = -(cos * self.tx + sin * self.ty) / self.scale;
        let ity = -(-sin * self.tx + cos * self.ty) / self.scale;
        SimParams {
            scale: self.scale,
            sin,
            cos,
            tx: self.tx,
            ty: self.ty,
            sc,
            un_sin,
            un_cos,
            t_itx: t * itx,
            t_ity: t * ity,
            t,
            active: self.scale.is_finite() && self.scale > 0.0,
            rot3: None,
        }
    }
}

/// A [`Sim2`] resolved at one `t`: the hoisted form of the per-point transforms
/// (issue #55). Built once per stroke pair per `eval`, then applied per point.
#[derive(Debug, Clone, Copy)]
struct SimParams {
    /// `apply`: `scale·R(theta)·p + (tx, ty)` (planar path).
    scale: f64,
    sin: f64,
    cos: f64,
    tx: f64,
    ty: f64,
    /// `unwind`: `sc·R(-t·theta)·p + t·(itx, ity)`.
    sc: f64,
    un_sin: f64,
    un_cos: f64,
    t_itx: f64,
    t_ity: f64,
    /// The `t` these were resolved for (`unwind` is the identity at `t <= 0`).
    t: f64,
    /// `scale` is a usable positive finite similarity.
    active: bool,
    /// Resolved 3D transform when the pair took the 3D path.
    rot3: Option<Sim3Params>,
}

/// Hoisted 3D similarity parameters for one `t`.
#[derive(Debug, Clone, Copy)]
struct Sim3Params {
    axis: [f64; 3],
    /// Trig of `angle` (`apply`: `s·R(axis, angle)·p + t`).
    sin: f64,
    cos: f64,
    scale: f64,
    tx: f64,
    ty: f64,
    tz: f64,
    /// Trig and scale of `S(t)` (`sc·R(axis, -t·angle)·p + t·t_inv`).
    sc: f64,
    un_sin: f64,
    un_cos: f64,
    t_itx: f64,
    t_ity: f64,
    t_itz: f64,
    t: f64,
    active: bool,
}

impl SimParams {
    /// [`Sim2::apply`] with its trig already resolved.
    fn apply(&self, p: P3) -> P3 {
        if let Some(r) = self.rot3 {
            let q = rotate_axis_angle(r.axis, r.sin, r.cos, p);
            return [
                r.scale * q[0] + r.tx,
                r.scale * q[1] + r.ty,
                r.scale * q[2] + r.tz,
            ];
        }
        [
            self.scale * (self.cos * p[0] - self.sin * p[1]) + self.tx,
            self.scale * (self.sin * p[0] + self.cos * p[1]) + self.ty,
            p[2],
        ]
    }

    /// `S(t)`: `sc·R(-t·theta)·p + t·(itx, ity)` (planar) or
    /// `sc·R(axis, -t·angle)·p + t·t_inv` (3D), and the identity when the
    /// similarity is not usable or `t` is not positive (as before the hoist).
    fn unwind(&self, p: P3) -> P3 {
        if let Some(r) = self.rot3 {
            if r.t <= 0.0 || !r.active {
                return p;
            }
            let q = rotate_axis_angle(r.axis, r.un_sin, r.un_cos, p);
            return [
                r.sc * q[0] + r.t_itx,
                r.sc * q[1] + r.t_ity,
                r.sc * q[2] + r.t_itz,
            ];
        }
        if self.t <= 0.0 || !self.active {
            return p;
        }
        [
            self.sc * (self.un_cos * p[0] - self.un_sin * p[1]) + self.t_itx,
            self.sc * (self.un_sin * p[0] + self.un_cos * p[1]) + self.t_ity,
            p[2],
        ]
    }
}

impl MorphPlan {
    pub fn build(a: &Geo, b: &Geo, mode: MorphMode) -> MorphPlan {
        // An empty side has nothing to correspond to; an empty plan keeps every
        // operation total and panics nowhere.
        let mut pairs = if a.strokes.is_empty() || b.strokes.is_empty() {
            Vec::new()
        } else {
            match mode {
                MorphMode::Single => build_single(a, b),
                MorphMode::Pair if a.strokes.len() == b.strokes.len() => build_paired(a, b),
                // `Pair` with mismatched counts is not a pairing: fall back.
                MorphMode::Pair | MorphMode::Auto => build_auto(a, b),
            }
        };
        // A pair with no points is not geometry: `eval` must never emit a
        // zero-point stroke (issue #7).
        pairs.retain(|p| !p.from.is_empty());
        MorphPlan {
            pairs,
            version: a.version.saturating_add(1),
        }
    }

    /// Interpolate at t in [0, 1]; t = 0 -> a, t = 1 -> b. Topology comes from a.
    pub fn eval(&self, t: f64) -> Geo {
        let t = if t.is_nan() { 0.0 } else { t.clamp(0.0, 1.0) };
        let mut strokes = Vec::with_capacity(self.pairs.len());
        for p in &self.pairs {
            let k = p.from.len();
            let pts: Vec<P3> = if t <= 0.0 {
                p.from.clone()
            } else if t >= 1.0 {
                p.to.clone()
            } else {
                let mut out = Vec::with_capacity(k);
                match p.sim {
                    // `sim` and its trig are constant for the pair at this `t`, so
                    // they are resolved once here, not once per point (issue #55).
                    Some(sim) => {
                        let prm = sim.params(t);
                        for i in 0..k {
                            let b = p.to[p.b_index(i)];
                            out.push(prm.unwind(lerp(p.from[i], prm.apply(b), t)));
                        }
                    }
                    None => {
                        for i in 0..k {
                            let b = p.to[p.b_index(i)];
                            out.push(lerp(p.from[i], b, t));
                        }
                    }
                }
                out
            };
            strokes.push(Stroke {
                pts,
                weight: p.weight,
                id: p.id,
                group: p.group,
                closed: p.closed,
            });
        }
        Geo {
            strokes,
            version: self.version,
        }
    }

    /// Common point count K (== total points of the plan).
    pub fn points(&self) -> usize {
        self.pairs.iter().map(|p| p.from.len()).sum()
    }
}

// ---------------------------------------------------------------- plan builders

/// `Pair`: same index on both sides.
fn build_paired(a: &Geo, b: &Geo) -> Vec<PairPlan> {
    a.strokes
        .iter()
        .zip(b.strokes.iter())
        .map(|(sa, sb)| make_pair(sa, Some(sb)))
        .collect()
}

/// `Auto`: greedy nearest-centroid matching, surplus `a` strokes collapse.
fn build_auto(a: &Geo, b: &Geo) -> Vec<PairPlan> {
    let na = a.strokes.len();
    let nb = b.strokes.len();
    if na == 0 || nb == 0 {
        return Vec::new();
    }
    let ca: Vec<P3> = a.strokes.iter().map(|s| centroid(&s.pts)).collect();
    let cb: Vec<P3> = b.strokes.iter().map(|s| centroid(&s.pts)).collect();
    let mut cand: Vec<(f64, usize, usize)> = Vec::with_capacity(na * nb);
    for i in 0..na {
        for j in 0..nb {
            let d = dist(ca[i], cb[j]);
            cand.push((d * d, i, j));
        }
    }
    // (distance, i, j): ties go to the lower indices, and the order is total
    // even for non-finite distances.
    cand.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)).then(x.2.cmp(&y.2)));
    let mut used_a = vec![false; na];
    let mut used_b = vec![false; nb];
    let mut matched: Vec<Option<usize>> = vec![None; na];
    for &(_, i, j) in &cand {
        if !used_a[i] && !used_b[j] {
            used_a[i] = true;
            used_b[j] = true;
            matched[i] = Some(j);
        }
    }
    (0..na)
        .map(|i| make_pair(&a.strokes[i], matched[i].map(|j| &b.strokes[j])))
        .collect()
}

/// `Single`: one stroke per side.
fn build_single(a: &Geo, b: &Geo) -> Vec<PairPlan> {
    let (Some((pa, ca)), Some((pb, cb))) = (concat_side(a), concat_side(b)) else {
        return Vec::new();
    };
    let meta = &a.strokes[0];
    let k = pa.len().max(pb.len());
    let from = resample(&pa, ca, k);
    let to = resample(&pb, cb, k);
    let (start, rev, sim) = align(&from, &to, ca && cb);
    vec![PairPlan {
        from,
        to,
        start,
        rev,
        sim,
        id: meta.id,
        weight: meta.weight,
        group: meta.group,
        closed: ca,
    }]
}

/// Visit-order concatenation of one side; `None` when the side has no points.
fn concat_side(geo: &Geo) -> Option<(Vec<P3>, bool)> {
    let mut pts: Vec<P3> = Vec::new();
    let mut closed = false;
    match geo.strokes.len() {
        0 => return None,
        // A side that is already a single stroke keeps it verbatim, including
        // its `closed` flag (even when it is empty — the emptiness check below
        // still applies).
        1 => {
            pts.extend_from_slice(&geo.strokes[0].pts);
            closed = geo.strokes[0].closed;
        }
        _ => {
            for s in &geo.strokes {
                if s.pts.is_empty() {
                    continue;
                }
                pts.extend_from_slice(&s.pts);
                // Close a loop before jumping to the next stroke.
                if s.closed && s.pts.len() > 2 {
                    pts.push(s.pts[0]);
                }
            }
        }
    }
    // Nothing to morph: an all-empty side is an empty plan, not a plan holding a
    // zero-point stroke (issue #7).
    if pts.is_empty() {
        return None;
    }
    Some((pts, closed))
}

/// Equalise one pair and align it. `sb == None` collapses `sa` to its centroid.
fn make_pair(sa: &Stroke, sb: Option<&Stroke>) -> PairPlan {
    let (from, to, start, rev, sim) = match sb {
        Some(sb) => {
            let k = sa.pts.len().max(sb.pts.len());
            let from = resample(&sa.pts, sa.closed, k);
            let to = resample(&sb.pts, sb.closed, k);
            // Cyclic start offsets only make sense when both sides are loops.
            let (start, rev, sim) = align(
                &from,
                &to,
                is_loop(&sa.pts, sa.closed) && is_loop(&sb.pts, sb.closed),
            );
            (from, to, start, rev, sim)
        }
        None => {
            let k = sa.pts.len();
            let from = resample(&sa.pts, sa.closed, k);
            (from, vec![centroid(&sa.pts); k], 0, false, None)
        }
    };
    PairPlan {
        from,
        to,
        start,
        rev,
        sim,
        id: sa.id,
        weight: sa.weight,
        group: sa.group,
        closed: sa.closed,
    }
}

// -------------------------------------------------------------------- alignment

/// `b` index for `from[i]` under a given alignment (`rev` runs backwards).
fn b_index(k: usize, start: usize, rev: bool, i: usize) -> usize {
    if k == 0 {
        return 0;
    }
    let kk = k as i64;
    let j = if rev {
        (kk - 1) - ((start as i64 + i as i64) % kk)
    } else {
        start as i64 + i as i64
    };
    j.rem_euclid(kk) as usize
}

/// `Σ |from_i − T(to_σ(i))|²`.
fn residual_sim(from: &[P3], to: &[P3], start: usize, rev: bool, sim: Option<Sim2>) -> f64 {
    let k = from.len();
    let mut sum = 0.0;
    for i in 0..k {
        let b = to[b_index(k, start, rev, i)];
        let b = match sim {
            Some(sim) => sim.apply(b),
            None => b,
        };
        let d = dist(from[i], b);
        sum += d * d;
    }
    sum
}

fn residual(from: &[P3], to: &[P3], start: usize, rev: bool) -> f64 {
    residual_sim(from, to, start, rev, None)
}

/// Pick direction + start offset (coarse stride, then step 1), then Procrustes.
fn align(from: &[P3], to: &[P3], cyclic: bool) -> (usize, bool, Option<Sim2>) {
    let k = from.len();
    if k < 2 || to.len() != k {
        return (0, false, None);
    }
    let stride = if cyclic { (k / 32).max(1) } else { k };
    let mut best = (f64::INFINITY, 0usize, false);
    for rev in [false, true] {
        let mut off = 0;
        while off < k {
            let r = residual(from, to, off, rev);
            if r < best.0 {
                best = (r, off, rev);
            }
            off += stride;
        }
    }
    if cyclic && stride > 1 {
        let (_, boff, brev) = best;
        for d in 1..stride {
            for sgn in [-1i64, 1i64] {
                let off = (boff as i64 + sgn * d as i64).rem_euclid(k as i64) as usize;
                let r = residual(from, to, off, brev);
                if r < best.0 {
                    best = (r, off, brev);
                }
            }
        }
    }
    let (_, start, rev) = best;
    let sim = procrustes(from, to, start, rev);
    (start, rev, sim)
}

/// Least-squares similarity mapping `to_σ` onto `from`, kept only when it
/// strictly lowers the residual (and is numerically sane).
///
/// Planar pairs (constant `z` on both sides, bit-exact) take the historical
/// 2D closed form unchanged; everything else takes Horn's 3D quaternion solve.
fn procrustes(from: &[P3], to: &[P3], start: usize, rev: bool) -> Option<Sim2> {
    let k = from.len();
    if k < 2 {
        return None;
    }
    if is_planar_pair(from, to, start, rev) {
        return procrustes_planar(from, to, start, rev);
    }
    procrustes_3d(from, to, start, rev)
}

/// True when the aligned pair is planar in the sense the old 2D code always
/// assumed: every `z` of `from` and every aligned `z` of `to` equals its
/// side's first `z` bit-exactly (no epsilon; NaN is therefore non-planar).
fn is_planar_pair(from: &[P3], to: &[P3], start: usize, rev: bool) -> bool {
    let k = from.len();
    if k == 0 || to.len() != k {
        return false;
    }
    let za = from[0][2];
    let zb = to[b_index(k, start, rev, 0)][2];
    from.iter().all(|p| p[2] == za) && (0..k).all(|i| to[b_index(k, start, rev, i)][2] == zb)
}

/// Least-squares 2D similarity (planar fast path): `T(p) = w·p + t` in `xy`
/// with `z` left untouched, kept only when it strictly lowers the residual.
fn procrustes_planar(from: &[P3], to: &[P3], start: usize, rev: bool) -> Option<Sim2> {
    let k = from.len();
    if k < 2 {
        return None;
    }
    let inv_k = 1.0 / k as f64;
    let mut ax = 0.0;
    let mut ay = 0.0;
    let mut bx = 0.0;
    let mut by = 0.0;
    for i in 0..k {
        let a = from[i];
        let b = to[b_index(k, start, rev, i)];
        ax += a[0];
        ay += a[1];
        bx += b[0];
        by += b[1];
    }
    ax *= inv_k;
    ay *= inv_k;
    bx *= inv_k;
    by *= inv_k;
    // z = Σ u·conj(v) with u = a − centroid(a), v = b − centroid(b); the
    // least-squares map is w·v + t with w = z / Σ|v|².
    let mut zr = 0.0;
    let mut zi = 0.0;
    let mut den = 0.0;
    for i in 0..k {
        let a = from[i];
        let b = to[b_index(k, start, rev, i)];
        let ux = a[0] - ax;
        let uy = a[1] - ay;
        let vx = b[0] - bx;
        let vy = b[1] - by;
        zr += ux * vx + uy * vy;
        zi += uy * vx - ux * vy;
        den += vx * vx + vy * vy;
    }
    if !(den > 0.0) || !den.is_finite() || !zr.is_finite() || !zi.is_finite() {
        return None;
    }
    let scale = zr.hypot(zi) / den;
    if !scale.is_finite() || !(1e-6..=1e6).contains(&scale) {
        return None;
    }
    let theta = zi.atan2(zr);
    let (sin, cos) = theta.sin_cos();
    // `w = scale·R(theta)` maps centred `b` onto centred `a`, so the translation
    // must carry `a`'s centroid onto `b`'s image: `t = c_a − w·c_b`.
    let tx = ax - scale * (cos * bx - sin * by);
    let ty = ay - scale * (sin * bx + cos * by);
    if !tx.is_finite() || !ty.is_finite() {
        return None;
    }
    let sim = Sim2 {
        scale,
        theta,
        tx,
        ty,
        tz: 0.0,
        rot3: None,
    };
    let before = residual(from, to, start, rev);
    let after = residual_sim(from, to, start, rev, Some(sim));
    if after.is_finite() && after < before * (1.0 - 1e-12) {
        Some(sim)
    } else {
        None
    }
}

/// Least-squares 3D similarity by Horn's unit-quaternion method, kept only
/// when it strictly lowers the residual (and is numerically sane).
///
/// Needs at least 3 points; fewer keep no similarity. Non-finite coordinates
/// reject the fit, so no NaN ever reaches the eigenproblem or the output.
fn procrustes_3d(from: &[P3], to: &[P3], start: usize, rev: bool) -> Option<Sim2> {
    let k = from.len();
    if k < 3 {
        return None;
    }
    for i in 0..k {
        let a = from[i];
        let b = to[b_index(k, start, rev, i)];
        if !a.iter().all(|c| c.is_finite()) || !b.iter().all(|c| c.is_finite()) {
            return None;
        }
    }
    let inv_k = 1.0 / k as f64;
    let mut ca = [0.0f64; 3];
    let mut cb = [0.0f64; 3];
    for i in 0..k {
        let a = from[i];
        let b = to[b_index(k, start, rev, i)];
        for c in 0..3 {
            ca[c] += a[c];
            cb[c] += b[c];
        }
    }
    for c in 0..3 {
        ca[c] *= inv_k;
        cb[c] *= inv_k;
    }
    // S_{jk} = Σ u_j·v_k for centred `u` (a) and `v` (b); den = Σ|v|².
    let mut s = [[0.0f64; 3]; 3];
    let mut den = 0.0;
    for i in 0..k {
        let a = from[i];
        let b = to[b_index(k, start, rev, i)];
        let u = [a[0] - ca[0], a[1] - ca[1], a[2] - ca[2]];
        let v = [b[0] - cb[0], b[1] - cb[1], b[2] - cb[2]];
        for j in 0..3 {
            for l in 0..3 {
                s[j][l] += u[j] * v[l];
            }
        }
        den += v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
    }
    if !(den > 0.0) || !den.is_finite() || !s.iter().flatten().all(|c| c.is_finite()) {
        return None;
    }
    let (sxx, sxy, sxz) = (s[0][0], s[0][1], s[0][2]);
    let (syx, syy, syz) = (s[1][0], s[1][1], s[1][2]);
    let (szx, szy, szz) = (s[2][0], s[2][1], s[2][2]);
    // Horn's 4×4 symmetric matrix (order w, x, y, z) for S = Σ u·vᵀ; its
    // largest-eigenvalue unit eigenvector q maximises Σ uᵀR(q)v.
    let n = [
        [sxx + syy + szz, szy - syz, sxz - szx, syx - sxy],
        [szy - syz, sxx - syy - szz, sxy + syx, sxz + szx],
        [sxz - szx, sxy + syx, -sxx + syy - szz, syz + szy],
        [syx - sxy, sxz + szx, syz + szy, -sxx - syy + szz],
    ];
    let q = largest_eigenvector_sym4(n)?;
    let qn = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if !(qn > 0.0) || !qn.is_finite() {
        return None;
    }
    let mut w = q[0] / qn;
    let mut x = q[1] / qn;
    let mut y = q[2] / qn;
    let mut z = q[3] / qn;
    // q and -q are the same rotation: pick w >= 0 (angle in [0, pi]).
    if w < 0.0 {
        w = -w;
        x = -x;
        y = -y;
        z = -z;
    }
    let vn = (x * x + y * y + z * z).sqrt();
    let (axis, angle) = if vn > 0.0 && vn.is_finite() {
        ([x / vn, y / vn, z / vn], 2.0 * vn.atan2(w))
    } else {
        ([1.0, 0.0, 0.0], 0.0)
    };
    if !angle.is_finite() || !axis.iter().all(|c| c.is_finite()) {
        return None;
    }
    let rot = Rot3 { axis, angle };
    let (sin, cos) = angle.sin_cos();
    // Optimal uniform scale: s = Σ u·(R v) / Σ|v|².
    let mut corr = 0.0;
    for i in 0..k {
        let a = from[i];
        let b = to[b_index(k, start, rev, i)];
        let u = [a[0] - ca[0], a[1] - ca[1], a[2] - ca[2]];
        let v = [b[0] - cb[0], b[1] - cb[1], b[2] - cb[2]];
        let rv = rotate_axis_angle(axis, sin, cos, v);
        corr += u[0] * rv[0] + u[1] * rv[1] + u[2] * rv[2];
    }
    let scale = corr / den;
    if !scale.is_finite() || !(1e-6..=1e6).contains(&scale) {
        return None;
    }
    // `t = c_a − s·R·c_b`.
    let rcb = rotate_axis_angle(axis, sin, cos, cb);
    let tx = ca[0] - scale * rcb[0];
    let ty = ca[1] - scale * rcb[1];
    let tz = ca[2] - scale * rcb[2];
    if !tx.is_finite() || !ty.is_finite() || !tz.is_finite() {
        return None;
    }
    let sim = Sim2 {
        scale,
        theta: 0.0,
        tx,
        ty,
        tz,
        rot3: Some(rot),
    };
    let before = residual(from, to, start, rev);
    let after = residual_sim(from, to, start, rev, Some(sim));
    if after.is_finite() && after < before * (1.0 - 1e-12) {
        Some(sim)
    } else {
        None
    }
}

/// Unit eigenvector of the largest algebraic eigenvalue of a symmetric 4×4
/// matrix, by deterministic cyclic-max Jacobi rotations.
///
/// The pivot is always the largest off-diagonal magnitude (ties to the lowest
/// `(i, j)`); sweeps stop when it falls to `anorm · 1e-15` or after 64
/// rotations. Returns `None` for a non-finite or zero matrix.
fn largest_eigenvector_sym4(mut a: [[f64; 4]; 4]) -> Option<[f64; 4]> {
    let mut v = [[0.0f64; 4]; 4];
    for i in 0..4 {
        v[i][i] = 1.0;
    }
    let mut anorm = 0.0f64;
    for row in &a {
        for &x in row {
            if !x.is_finite() {
                return None;
            }
            anorm = anorm.max(x.abs());
        }
    }
    if !(anorm > 0.0) {
        return None;
    }
    let tol = anorm * 1e-15;
    for _ in 0..64 {
        let mut p = 0usize;
        let mut q = 1usize;
        let mut max = 0.0f64;
        for i in 0..4 {
            for j in (i + 1)..4 {
                let x = a[i][j].abs();
                if x > max {
                    max = x;
                    p = i;
                    q = j;
                }
            }
        }
        if !(max > tol) {
            break;
        }
        let app = a[p][p];
        let aqq = a[q][q];
        let apq = a[p][q];
        let tau = (aqq - app) / (2.0 * apq);
        let t = if tau >= 0.0 {
            1.0 / (tau + (1.0 + tau * tau).sqrt())
        } else {
            -1.0 / (-tau + (1.0 + tau * tau).sqrt())
        };
        let c = 1.0 / (1.0 + t * t).sqrt();
        let s = t * c;
        let mut b = a;
        for r in 0..4 {
            if r != p && r != q {
                let arp = a[r][p];
                let arq = a[r][q];
                let brp = c * arp - s * arq;
                let brq = s * arp + c * arq;
                b[r][p] = brp;
                b[p][r] = brp;
                b[r][q] = brq;
                b[q][r] = brq;
            }
        }
        b[p][p] = c * c * app - 2.0 * c * s * apq + s * s * aqq;
        b[q][q] = s * s * app + 2.0 * c * s * apq + c * c * aqq;
        b[p][q] = 0.0;
        b[q][p] = 0.0;
        a = b;
        for r in 0..4 {
            let vrp = v[r][p];
            let vrq = v[r][q];
            v[r][p] = c * vrp - s * vrq;
            v[r][q] = s * vrp + c * vrq;
        }
    }
    // Largest diagonal; ties resolve to the lowest index.
    let mut best = 0usize;
    for i in 1..4 {
        if a[i][i] > a[best][best] {
            best = i;
        }
    }
    let vec = [v[0][best], v[1][best], v[2][best], v[3][best]];
    if !vec.iter().all(|c| c.is_finite()) {
        return None;
    }
    Some(vec)
}

// ---------------------------------------------------------------- primitives

fn dist(a: P3, b: P3) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let dz = b[2] - a[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn lerp(a: P3, b: P3, t: f64) -> P3 {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// Mean point; the origin for an empty stroke.
fn centroid(pts: &[P3]) -> P3 {
    if pts.is_empty() {
        return [0.0; 3];
    }
    let inv = 1.0 / pts.len() as f64;
    let mut c = [0.0; 3];
    for p in pts {
        c[0] += p[0];
        c[1] += p[1];
        c[2] += p[2];
    }
    [c[0] * inv, c[1] * inv, c[2] * inv]
}

/// Vertex chain including the implied closing vertex (matches `Stroke::length`,
/// which only counts the closing segment for strokes with more than two points).
fn chain_of(pts: &[P3], closed: bool) -> Vec<P3> {
    let mut chain = pts.to_vec();
    if is_loop(pts, closed) {
        if let Some(&first) = pts.first() {
            chain.push(first);
        }
    }
    chain
}

/// `true` when the stroke is a real loop: closed *and* more than two distinct
/// vertices, i.e. one that has a closing segment (`Stroke::length` semantics).
/// A closed two-point stroke is a retrace and behaves like an open stroke.
fn is_loop(pts: &[P3], closed: bool) -> bool {
    closed && pts.len() > 2
}

/// `cum[i]` = arc length from `chain[0]` to `chain[i]`.
fn cumulative(chain: &[P3]) -> Vec<f64> {
    let mut cum = Vec::with_capacity(chain.len());
    let mut acc = 0.0;
    for (i, p) in chain.iter().enumerate() {
        if i > 0 {
            acc += dist(chain[i - 1], *p);
        }
        cum.push(acc);
    }
    cum
}

/// Point at arc length `s` along the chain (clamped to its ends, NaN-safe).
fn sample_at(chain: &[P3], cum: &[f64], s: f64) -> P3 {
    let n = chain.len();
    if n == 0 {
        return [0.0; 3];
    }
    if n == 1 || cum.len() != n {
        return chain[0];
    }
    let total = cum[n - 1];
    if !(s > 0.0) {
        return chain[0];
    }
    if s >= total {
        return chain[n - 1];
    }
    let i = cum.partition_point(|&c| c <= s).clamp(1, n - 1);
    let lo = cum[i - 1];
    let seg = cum[i] - lo;
    let t = if seg > 0.0 {
        ((s - lo) / seg).clamp(0.0, 1.0)
    } else {
        0.0
    };
    lerp(chain[i - 1], chain[i], t)
}

/// Arc-length resample to `k` points.
///
/// Open: `s_j = j·L/(k-1)` (both ends included). Closed: `s_j = j·L/k`, so the
/// result holds `k` distinct points and the closing segment is implied.
///
/// A closed stroke with only two points is not a loop — it is a retrace, and
/// `Stroke::length` counts no closing segment for it — so it is resampled with
/// the open convention. Sampling `j·L/k` over two vertices would land the second
/// sample halfway along the stroke and halve it (issue #1).
fn resample(pts: &[P3], closed: bool, k: usize) -> Vec<P3> {
    if k == 0 {
        return Vec::new();
    }
    if pts.is_empty() {
        return vec![[0.0; 3]; k];
    }
    if pts.len() == 1 || k == 1 {
        return vec![pts[0]; k];
    }
    let loop_ = is_loop(pts, closed);
    let chain = chain_of(pts, closed);
    let cum = cumulative(&chain);
    let total = cum[cum.len() - 1];
    if !(total > 0.0) || !total.is_finite() {
        return vec![pts[0]; k];
    }
    let denom = if loop_ { k } else { k - 1 } as f64;
    let mut out = Vec::with_capacity(k);
    for j in 0..k {
        out.push(sample_at(&chain, &cum, j as f64 * total / denom));
    }
    out
}

// ----------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::GeoBuilder;

    const TOL_EXACT: f64 = 1e-9;
    const TOL_RESAMPLE: f64 = 1e-6;

    fn geo_of(pts: Vec<P3>, closed: bool) -> Geo {
        let mut b = GeoBuilder::new();
        if closed {
            b.stroke_closed(pts, 1.0, 0);
        } else {
            b.stroke(pts, 1.0, 0);
        }
        b.build()
    }

    /// Closed circle of `k` points, uniform in angle — hence uniform in arc
    /// length, so it survives arc-length resampling unchanged.
    fn circle(k: usize) -> Geo {
        let pts = (0..k)
            .map(|i| {
                let th = std::f64::consts::TAU * i as f64 / k as f64;
                [th.cos(), th.sin(), 0.0]
            })
            .collect();
        geo_of(pts, true)
    }

    /// 10-vertex five-point star, resampled to `k` uniform-arc points so the
    /// expected endpoint is a fixed, reproducible array.
    fn star(k: usize) -> Geo {
        let mut v: Vec<[f64; 2]> = Vec::with_capacity(10);
        for j in 0..10 {
            let th = std::f64::consts::TAU * j as f64 / 10.0;
            let r = if j % 2 == 0 { 1.0 } else { 0.55 };
            v.push([r * th.cos(), r * th.sin()]);
        }
        let pts = arc_sample_oracle(&v, true, k)
            .into_iter()
            .map(|[x, y]| [x, y, 0.0])
            .collect();
        geo_of(pts, true)
    }

    /// An open circular arc, uniform in angle — uniform in arc length.
    fn arc(k: usize, t0: f64, t1: f64) -> Geo {
        let pts = (0..k)
            .map(|i| {
                let th = t0 + (t1 - t0) * i as f64 / (k - 1) as f64;
                [th.cos(), th.sin(), 0.0]
            })
            .collect();
        geo_of(pts, false)
    }

    fn map_geo(g: &Geo, f: impl Fn(P3) -> P3) -> Geo {
        let src = &g.strokes[0];
        let pts = src.pts.iter().map(|&p| f(p)).collect();
        let mut b = GeoBuilder::new();
        if src.closed {
            b.stroke_closed(pts, src.weight, src.group);
        } else {
            b.stroke(pts, src.weight, src.group);
        }
        b.build()
    }

    /// Independent equal-arc-length sampler used as the test oracle.
    fn arc_sample_oracle(pts: &[[f64; 2]], closed: bool, k: usize) -> Vec<[f64; 2]> {
        let mut chain = pts.to_vec();
        if closed {
            chain.push(pts[0]);
        }
        let mut cum = vec![0.0; chain.len()];
        for i in 1..chain.len() {
            let dx = chain[i][0] - chain[i - 1][0];
            let dy = chain[i][1] - chain[i - 1][1];
            cum[i] = cum[i - 1] + (dx * dx + dy * dy).sqrt();
        }
        let total = cum[chain.len() - 1];
        let den = if closed { k } else { k - 1 } as f64;
        (0..k)
            .map(|j| {
                let s = total * j as f64 / den;
                let mut i = 1;
                while i + 1 < chain.len() && cum[i] < s {
                    i += 1;
                }
                let seg = cum[i] - cum[i - 1];
                let f = if seg > 0.0 {
                    ((s - cum[i - 1]) / seg).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                [
                    chain[i - 1][0] + (chain[i][0] - chain[i - 1][0]) * f,
                    chain[i - 1][1] + (chain[i][1] - chain[i - 1][1]) * f,
                ]
            })
            .collect()
    }

    fn max_dev(x: &[P3], y: &[P3]) -> f64 {
        assert_eq!(x.len(), y.len(), "point counts differ");
        x.iter()
            .zip(y.iter())
            .map(|(a, b)| dist(*a, *b))
            .fold(0.0, f64::max)
    }

    /// Smallest `max |x_i − y_(i+s) mod k|` over all cyclic shifts `s`.
    fn best_cyclic_dev(x: &[P3], y: &[P3]) -> (f64, usize) {
        assert_eq!(x.len(), y.len(), "point counts differ");
        let k = x.len();
        let mut best = (f64::INFINITY, 0usize);
        for s in 0..k {
            let d = (0..k)
                .map(|i| dist(x[i], y[(i + s) % k]))
                .fold(0.0, f64::max);
            if d < best.0 {
                best = (d, s);
            }
        }
        best
    }

    // -------------------------------------------------------------- acceptance

    /// The enum's own doc marks `Auto` as the default, so `MorphMode::default()` is it —
    /// and a default-built plan is the nearest-centroid plan.
    #[test]
    fn morph_mode_default_is_auto() {
        assert_eq!(MorphMode::default(), MorphMode::Auto);
        assert_eq!(MorphMode::default(), MorphMode::default());
        let a = circle(64);
        let b = star(64);
        let from_default = MorphPlan::build(&a, &b, MorphMode::default());
        let from_auto = MorphPlan::build(&a, &b, MorphMode::Auto);
        assert_eq!(from_default.points(), from_auto.points());
        assert_eq!(from_default.eval(0.5).strokes, from_auto.eval(0.5).strokes);
    }

    /// Circle (360) -> star (360): endpoints reproduce the inputs, the midpoint
    /// keeps the plan's point count.
    #[test]
    fn morph_circle_to_star_endpoints() {
        let a = circle(360);
        let b = star(360);
        let plan = MorphPlan::build(&a, &b, MorphMode::Auto);
        assert_eq!(plan.points(), 360);

        let g0 = plan.eval(0.0);
        assert_eq!(g0.strokes.len(), 1);
        assert!(max_dev(&g0.strokes[0].pts, &a.strokes[0].pts) <= TOL_RESAMPLE);

        let g1 = plan.eval(1.0);
        assert_eq!(g1.strokes.len(), 1);
        assert_eq!(g1.strokes[0].pts.len(), 360);
        // `eval(1)` is `b` resampled and possibly started elsewhere: for a
        // closed loop only a cyclic shift of the sequence can differ.
        let (dev, shift) = best_cyclic_dev(&g1.strokes[0].pts, &b.strokes[0].pts);
        assert!(
            dev <= TOL_RESAMPLE,
            "eval(1) deviates by {dev} (shift {shift})"
        );
        // The anchor is deterministic: this pair aligns on the natural start.
        assert_eq!(shift, 0, "alignment anchor moved");

        let mid = plan.eval(0.5);
        assert_eq!(mid.strokes.len(), 1);
        assert!(mid.strokes[0].closed);
        assert_eq!(mid.strokes[0].pts.len(), 360);
        for p in &mid.strokes[0].pts {
            assert!(p.iter().all(|c| c.is_finite()));
        }
        // The midpoint must actually sit between the two shapes.
        assert!(
            max_dev(&mid.strokes[0].pts, &a.strokes[0].pts) > 0.05,
            "morph midpoint did not move away from a"
        );
        assert!(
            max_dev(&mid.strokes[0].pts, &b.strokes[0].pts) > 0.05,
            "morph midpoint did not move away from b"
        );
    }

    /// Identical inputs are a fixed point of the whole pipeline, in every mode.
    #[test]
    fn morph_identical_inputs_stay_put() {
        let a = circle(120);
        for mode in [MorphMode::Pair, MorphMode::Auto, MorphMode::Single] {
            let plan = MorphPlan::build(&a, &a, mode);
            assert_eq!(plan.points(), 120);
            for t in [0.0, 0.1, 0.25, 0.5, 0.75, 0.9, 1.0] {
                let g = plan.eval(t);
                assert_eq!(g.strokes.len(), 1);
                let dev = max_dev(&g.strokes[0].pts, &a.strokes[0].pts);
                assert!(dev <= TOL_EXACT, "mode {mode:?} t {t}: dev {dev}");
            }
        }
    }

    /// `Pair` with different stroke counts falls back to `Auto` without panic.
    #[test]
    fn morph_pair_falls_back_to_auto() {
        let mut ab = GeoBuilder::new();
        let circle_pts = circle(100).strokes[0].pts.clone();
        let square = vec![
            [3.0, 0.0, 0.0],
            [4.0, 0.0, 0.0],
            [4.0, 1.0, 0.0],
            [3.0, 1.0, 0.0],
        ];
        ab.stroke_closed(circle_pts, 1.0, 0);
        ab.stroke_closed(square, 0.5, 1);
        let a = ab.build();
        let b = circle(100);

        let plan = MorphPlan::build(&a, &b, MorphMode::Pair);
        // 100 points for the matched circle + 4 for the collapsed square.
        assert_eq!(plan.points(), 104);

        let g0 = plan.eval(0.0);
        assert_eq!(g0.strokes.len(), 2);
        assert_eq!(g0.strokes[1].id, a.strokes[1].id);
        assert!((g0.strokes[1].weight - 0.5).abs() < 1e-6);
        assert_eq!(g0.strokes[1].group, 1);

        // The surplus stroke has shrunk to its own centroid.
        let g1 = plan.eval(1.0);
        assert_eq!(g1.strokes.len(), 2);
        let centroid = [3.5, 0.5, 0.0];
        for p in &g1.strokes[1].pts {
            assert!(dist(*p, centroid) <= TOL_EXACT, "not collapsed: {p:?}");
        }
        // The matched circle survives untouched.
        assert!(max_dev(&g1.strokes[0].pts, &b.strokes[0].pts) <= TOL_RESAMPLE);
    }

    /// `Single` concatenates each side: one stroke out, `points()` == K.
    #[test]
    fn morph_single_mode_concatenates() {
        let mut ab = GeoBuilder::new();
        ab.stroke_closed(circle(90).strokes[0].pts.clone(), 1.0, 0);
        ab.stroke(
            vec![
                [3.0, 0.0, 0.0],
                [4.0, 0.0, 0.0],
                [4.0, 1.0, 0.0],
                [3.0, 1.0, 0.0],
            ],
            1.0,
            1,
        );
        let a = ab.build();
        let b = circle(60);

        let plan = MorphPlan::build(&a, &b, MorphMode::Single);
        // a concatenates to 90 + 1 (closing point) + 4 = 95 points, b has 60.
        assert_eq!(plan.points(), 95);
        for t in [0.0, 0.25, 0.5, 1.0] {
            let g = plan.eval(t);
            assert_eq!(g.strokes.len(), 1, "Single must yield exactly one stroke");
            assert_eq!(g.strokes[0].pts.len(), 95);
        }
        // The concatenation starts where `a` starts.
        let g0 = plan.eval(0.0);
        assert!(dist(g0.strokes[0].pts[0], a.strokes[0].pts[0]) <= TOL_EXACT);
        assert!(!g0.strokes[0].closed);
    }

    /// Empty / degenerate inputs are total: empty plan, empty `eval`.
    #[test]
    fn morph_empty_inputs_give_empty_plan() {
        let empty = Geo::new();
        for mode in [MorphMode::Pair, MorphMode::Auto, MorphMode::Single] {
            let plan = MorphPlan::build(&empty, &empty, mode);
            assert_eq!(plan.points(), 0);
            let g = plan.eval(0.5);
            assert!(g.strokes.is_empty());
            assert_eq!(g.version, empty.version + 1);
        }

        let a = circle(32);
        let plan = MorphPlan::build(&a, &empty, MorphMode::Pair);
        assert_eq!(plan.points(), 0);
        assert!(plan.eval(1.0).strokes.is_empty());

        // One-point stroke vs a 32-point circle: total, no panic.
        let mut b = GeoBuilder::new();
        b.stroke(vec![[1.0, 2.0, 0.0]], 1.0, 0);
        let plan = MorphPlan::build(&b.build(), &a, MorphMode::Auto);
        assert_eq!(plan.points(), 32);
        let g0 = plan.eval(0.0);
        for p in &g0.strokes[0].pts {
            assert!(dist(*p, [1.0, 2.0, 0.0]) <= TOL_EXACT);
        }
        assert_eq!(plan.eval(0.5).strokes[0].pts.len(), 32);
    }

    /// `Auto` matches what it can and never invents strokes: `b`-only strokes
    /// cannot appear in an output whose topology is `a`'s.
    #[test]
    fn morph_auto_ignores_extra_b_strokes() {
        let a = circle(30);
        let mut bb = GeoBuilder::new();
        bb.stroke_closed(circle(30).strokes[0].pts.clone(), 1.0, 0);
        bb.stroke_closed(
            vec![
                [3.0, 0.0, 0.0],
                [4.0, 0.0, 0.0],
                [4.0, 1.0, 0.0],
                [3.0, 1.0, 0.0],
            ],
            1.0,
            0,
        );
        bb.stroke(vec![[9.0, 9.0, 0.0], [9.5, 9.0, 0.0]], 1.0, 0);
        let b = bb.build();

        let plan = MorphPlan::build(&a, &b, MorphMode::Auto);
        assert_eq!(plan.points(), 30);
        for t in [0.0, 0.5, 1.0] {
            let g = plan.eval(t);
            assert_eq!(g.strokes.len(), 1);
            assert_eq!(g.strokes[0].pts.len(), 30);
        }
    }

    // ------------------------------------------------------------- alignment

    /// A pure rotation+scale+translation between open strokes is recovered by
    /// Procrustes, and the endpoint invariant still holds exactly.
    #[test]
    fn morph_procrustes_rotation_keeps_endpoints() {
        let a = arc(40, 0.15, 1.9);
        let angle = 30.0f64.to_radians();
        let scale = 1.3;
        let (sin, cos) = angle.sin_cos();
        let b = map_geo(&a, |p| {
            [
                scale * (cos * p[0] - sin * p[1]) + 0.2,
                scale * (sin * p[0] + cos * p[1]) - 0.1,
                p[2],
            ]
        });

        let plan = MorphPlan::build(&a, &b, MorphMode::Pair);
        assert_eq!(plan.points(), 40);
        assert_eq!(plan.pairs.len(), 1);
        assert!(!plan.pairs[0].rev, "a rotated copy must not be reversed");
        let sim = plan.pairs[0]
            .sim
            .expect("Procrustes should fire for a rotated copy");
        assert!(
            (sim.scale - 1.0 / scale).abs() < 1e-9,
            "scale {}",
            sim.scale
        );
        assert!((sim.theta + angle).abs() < 1e-9, "theta {}", sim.theta);

        // Endpoints are exact even though a similarity is in play.
        let g0 = plan.eval(0.0);
        assert!(max_dev(&g0.strokes[0].pts, &a.strokes[0].pts) <= TOL_EXACT);
        let g1 = plan.eval(1.0);
        assert!(max_dev(&g1.strokes[0].pts, &b.strokes[0].pts) <= TOL_EXACT);

        // The middle frame moves, and stays on the rotated/scaled path.
        let mid = plan.eval(0.5);
        assert_eq!(mid.strokes[0].pts.len(), 40);
        assert!(max_dev(&mid.strokes[0].pts, &a.strokes[0].pts) > 0.05);
        assert!(max_dev(&mid.strokes[0].pts, &b.strokes[0].pts) > 0.05);
        for p in &mid.strokes[0].pts {
            assert!(p.iter().all(|c| c.is_finite()));
        }
    }

    /// A cyclic shift of a closed stroke is found by the start-offset search:
    /// the correspondence is point-for-point, so the midpoint is the shape.
    #[test]
    fn morph_start_offset_alignment() {
        let a = circle(360);
        // Same circle, sequence started 90 points later.
        let pts: Vec<P3> = (0..360).map(|i| a.strokes[0].pts[(i + 90) % 360]).collect();
        let b = geo_of(pts, true);

        let plan = MorphPlan::build(&a, &b, MorphMode::Auto);
        let mid = plan.eval(0.5);
        assert!(
            max_dev(&mid.strokes[0].pts, &a.strokes[0].pts) <= TOL_RESAMPLE,
            "offset search failed: midpoint is not the circle"
        );
        // Both endpoints keep their own order.
        assert!(max_dev(&plan.eval(0.0).strokes[0].pts, &a.strokes[0].pts) <= TOL_EXACT);
        assert!(max_dev(&plan.eval(1.0).strokes[0].pts, &b.strokes[0].pts) <= TOL_EXACT);
    }

    /// A reversed open stroke is matched backwards; endpoints keep b's order.
    #[test]
    fn morph_reversed_open_stroke() {
        let a = arc(50, 0.1, 1.2);
        let pts: Vec<P3> = a.strokes[0].pts.iter().rev().copied().collect();
        let b = geo_of(pts, false);

        let plan = MorphPlan::build(&a, &b, MorphMode::Pair);
        assert!(plan.pairs[0].rev, "reversal was not detected");
        let mid = plan.eval(0.5);
        assert!(
            max_dev(&mid.strokes[0].pts, &a.strokes[0].pts) <= TOL_EXACT,
            "reversed pair midpoint should coincide with a"
        );
        assert!(max_dev(&plan.eval(0.0).strokes[0].pts, &a.strokes[0].pts) <= TOL_EXACT);
        assert!(max_dev(&plan.eval(1.0).strokes[0].pts, &b.strokes[0].pts) <= TOL_EXACT);
    }

    // ------------------------------------------------------ contract details

    /// `a`'s stroke structure and version survive; `t` is clamped; the plan is
    /// deterministic.
    #[test]
    fn morph_preserves_structure_and_is_deterministic() {
        let mut ab = GeoBuilder::new();
        ab.stroke(circle(40).strokes[0].pts.clone(), 2.5, 0);
        ab.stroke_closed(
            (0..24)
                .map(|i| {
                    let th = std::f64::consts::TAU * i as f64 / 24.0;
                    [2.0 + 0.5 * th.cos(), 0.5 * th.sin(), 0.0]
                })
                .collect(),
            0.25,
            3,
        );
        let a = ab.build();
        let mut bb = GeoBuilder::new();
        bb.stroke(circle(40).strokes[0].pts.clone(), 1.0, 0);
        // 30 points against a's 24: K_pair = 30 for this pair.
        bb.stroke_closed(
            (0..30)
                .map(|i| {
                    let th = std::f64::consts::TAU * i as f64 / 30.0;
                    [2.0 + 0.5 * th.cos(), 0.5 * th.sin(), 0.0]
                })
                .collect(),
            1.0,
            0,
        );
        let b = bb.build();

        let plan = MorphPlan::build(&a, &b, MorphMode::Pair);
        assert_eq!(plan.points(), 70);
        let g = plan.eval(0.37);
        assert_eq!(g.strokes.len(), a.strokes.len());
        for (i, (out, src)) in g.strokes.iter().zip(a.strokes.iter()).enumerate() {
            assert_eq!(out.id, src.id);
            assert_eq!(out.group, src.group);
            assert_eq!(out.weight, src.weight);
            assert_eq!(out.closed, src.closed);
            assert_eq!(out.pts.len(), src.pts.len().max(b.strokes[i].pts.len()));
        }
        assert_eq!(g.version, a.version + 1);

        // Clamping: t < 0 is a, t > 1 is b, NaN behaves like 0.
        assert_eq!(
            plan.eval(-3.0).strokes[0].pts,
            plan.eval(0.0).strokes[0].pts
        );
        assert_eq!(plan.eval(7.0).strokes[0].pts, plan.eval(1.0).strokes[0].pts);
        assert_eq!(
            plan.eval(f64::NAN).strokes[0].pts,
            plan.eval(0.0).strokes[0].pts
        );

        // Determinism: rebuilding yields bit-identical frames.
        let plan2 = MorphPlan::build(&a, &b, MorphMode::Pair);
        assert_eq!(
            plan.eval(0.37).strokes[0].pts,
            plan2.eval(0.37).strokes[0].pts
        );
    }

    /// The production resampler agrees with an independent equal-arc sampler and
    /// spaces points evenly along the curve.
    #[test]
    fn morph_resample_matches_oracle_and_length() {
        let a = star(97);
        let pts = resample(&a.strokes[0].pts, true, 128);
        assert_eq!(pts.len(), 128);
        let oracle = arc_sample_oracle(
            &a.strokes[0]
                .pts
                .iter()
                .map(|p| [p[0], p[1]])
                .collect::<Vec<_>>(),
            true,
            128,
        );
        let mut dev = 0.0f64;
        for (p, q) in pts.iter().zip(oracle.iter()) {
            dev = dev.max(dist(*p, [q[0], q[1], 0.0]));
        }
        assert!(dev < 1e-9, "resampler deviates from oracle by {dev}");

        // On a smooth closed curve equal arc length also means equal chords.
        let c = circle(64);
        let smooth = resample(&c.strokes[0].pts, true, 256);
        let steps: Vec<f64> = smooth.windows(2).map(|w| dist(w[0], w[1])).collect();
        let mean = steps.iter().sum::<f64>() / steps.len() as f64;
        let spread = steps.iter().fold(0.0f64, |m, &s| m.max((s - mean).abs()));
        assert!(spread < 1e-9, "steps not uniform: spread {spread}");
        // Resampling preserves the path length (chords of a polygon inscribed
        // in the samples cut the corners by O((L/256)³), far below this bound).
        let closed_len: f64 = smooth.windows(2).map(|w| dist(w[0], w[1])).sum::<f64>()
            + dist(smooth[smooth.len() - 1], smooth[0]);
        assert!((closed_len - c.total_length()).abs() < 1e-3);
    }

    // ------------------------------------------------------ regressions (#55)

    /// `eval`'s inner loop as it was **before** #55: both `sin_cos` calls (and the
    /// faded inverse translation) recomputed per point. Kept here verbatim as the
    /// bit-exact reference the hoisted path is pinned against.
    fn reference_eval_per_point_trig(plan: &MorphPlan, t: f64) -> Vec<Vec<P3>> {
        fn ref_apply(sim: &Sim2, p: P3) -> P3 {
            let (sin, cos) = sim.theta.sin_cos();
            [
                sim.scale * (cos * p[0] - sin * p[1]) + sim.tx,
                sim.scale * (sin * p[0] + cos * p[1]) + sim.ty,
                p[2],
            ]
        }
        fn ref_unwind(sim: &Sim2, p: P3, t: f64) -> P3 {
            if t <= 0.0 || !(sim.scale.is_finite() && sim.scale > 0.0) {
                return p;
            }
            let sc = 1.0 + t * (1.0 / sim.scale - 1.0);
            let (sin, cos) = (-t * sim.theta).sin_cos();
            let (t_sin, t_cos) = sim.theta.sin_cos();
            let itx = -(t_cos * sim.tx + t_sin * sim.ty) / sim.scale;
            let ity = -(-t_sin * sim.tx + t_cos * sim.ty) / sim.scale;
            [
                sc * (cos * p[0] - sin * p[1]) + t * itx,
                sc * (sin * p[0] + cos * p[1]) + t * ity,
                p[2],
            ]
        }
        plan.pairs
            .iter()
            .map(|p| {
                (0..p.from.len())
                    .map(|i| {
                        let b = p.to[p.b_index(i)];
                        let base = match p.sim {
                            Some(sim) => lerp(p.from[i], ref_apply(&sim, b), t),
                            None => lerp(p.from[i], b, t),
                        };
                        match p.sim {
                            Some(sim) => ref_unwind(&sim, base, t),
                            None => base,
                        }
                    })
                    .collect()
            })
            .collect()
    }

    /// Hoisting the per-pair `sin_cos` out of `eval`'s point loop (issue #55) must
    /// not move a single bit: every point of every pair, at several amounts, on
    /// every plan shape (rotated/scaled Procrustes pair, `rev`, `sim == None`,
    /// collapsed surplus stroke, multi-pair and `Single` plans).
    #[test]
    fn issue_55_eval_matches_reference_per_point_trig() {
        // `sim == Some`: a rotated + scaled copy of an open arc.
        let arc_a = arc(40, 0.15, 1.9);
        let angle = 30.0f64.to_radians();
        let scale = 1.3;
        let (sin, cos) = angle.sin_cos();
        let rotated = map_geo(&arc_a, |p| {
            [
                scale * (cos * p[0] - sin * p[1]) + 0.2,
                scale * (sin * p[0] + cos * p[1]) - 0.1,
                p[2],
            ]
        });
        // `rev == true`, no similarity: an open arc against its reversal.
        let rev_a = arc(50, 0.1, 1.2);
        let rev_b = geo_of(rev_a.strokes[0].pts.iter().rev().copied().collect(), false);
        // A surplus `a` stroke next to a matched one: a `sim == None` pair whose
        // `to` is a single repeated centroid.
        let mut ab = GeoBuilder::new();
        ab.stroke_closed(circle(100).strokes[0].pts.clone(), 1.0, 0);
        ab.stroke_closed(
            vec![
                [3.0, 0.0, 0.0],
                [4.0, 0.0, 0.0],
                [4.0, 1.0, 0.0],
                [3.0, 1.0, 0.0],
            ],
            0.5,
            1,
        );
        let mixed_a = ab.build();

        let circle_a = circle(120);
        let plans: [(&str, MorphPlan); 5] = [
            (
                "circle->star (Auto)",
                MorphPlan::build(&circle_a, &star(120), MorphMode::Auto),
            ),
            (
                "arc->rotated+scaled arc (Pair)",
                MorphPlan::build(&arc_a, &rotated, MorphMode::Pair),
            ),
            (
                "arc->reversed arc (Pair)",
                MorphPlan::build(&rev_a, &rev_b, MorphMode::Pair),
            ),
            (
                "circle+square->circle (Auto)",
                MorphPlan::build(&mixed_a, &circle(100), MorphMode::Auto),
            ),
            (
                "circle->resampled circle (Single)",
                MorphPlan::build(&circle_a, &circle(97), MorphMode::Single),
            ),
        ];

        let (mut saw_sim, mut saw_no_sim) = (false, false);
        let (mut saw_rev, mut saw_fwd) = (false, false);
        let mut checked = 0usize;
        for (label, plan) in &plans {
            assert!(plan.points() > 0, "{label}: empty plan");
            for p in &plan.pairs {
                match p.sim {
                    Some(_) => saw_sim = true,
                    None => saw_no_sim = true,
                }
                if p.rev {
                    saw_rev = true;
                } else {
                    saw_fwd = true;
                }
            }

            // The hoisted `apply` must agree with the per-point reference on the
            // plan's own stored points, too (the two copies of the formula).
            for (j, p) in plan.pairs.iter().enumerate() {
                let Some(sim) = p.sim else { continue };
                let prm = sim.params(0.5);
                for (i, &q) in p.from.iter().enumerate() {
                    let (x, y) = (sim.apply(q), prm.apply(q));
                    for c in 0..3 {
                        assert_eq!(
                            x[c].to_bits(),
                            y[c].to_bits(),
                            "{label}: pair {j} point {i} coord {c}: hoisted apply differs"
                        );
                    }
                    checked += 1;
                }
            }

            for t in [0.25, 0.5, 0.75, 0.37, 0.05, 0.95] {
                let got = plan.eval(t);
                let want = reference_eval_per_point_trig(plan, t);
                assert_eq!(got.strokes.len(), want.len(), "{label} t {t}: stroke count");
                for (s, (stroke, ref_pts)) in got.strokes.iter().zip(want.iter()).enumerate() {
                    assert_eq!(
                        stroke.pts.len(),
                        ref_pts.len(),
                        "{label} t {t}: pair {s} point count"
                    );
                    for (i, (g, w)) in stroke.pts.iter().zip(ref_pts.iter()).enumerate() {
                        for c in 0..3 {
                            assert_eq!(
                                g[c].to_bits(),
                                w[c].to_bits(),
                                "{label} t {t}: pair {s} point {i} coord {c}: \
                                 {g:?} != {w:?} — eval is not bit-identical"
                            );
                        }
                        checked += 1;
                    }
                }
            }
        }
        // The pin is only meaningful if the plans really cover both paths.
        assert!(saw_sim, "no plan carried a similarity");
        assert!(saw_no_sim, "no plan had sim == None");
        assert!(saw_rev && saw_fwd, "plans must cover rev true and false");
        assert!(checked > 1_000, "only {checked} points checked");
    }

    // ----------------------------------------------------- regressions (#1, #7)

    /// A closed two-point stroke is a retrace, not a loop: `eval` must return it
    /// unchanged in every mode instead of halving it.
    #[test]
    fn issue_1_closed_two_point_stroke_is_a_fixed_point() {
        let a = geo_of(vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0]], true);
        for mode in [MorphMode::Pair, MorphMode::Auto, MorphMode::Single] {
            let plan = MorphPlan::build(&a, &a, mode);
            assert_eq!(plan.points(), 2, "mode {mode:?}: point count");
            for t in [0.0, 0.5, 1.0] {
                let g = plan.eval(t);
                assert_eq!(g.strokes.len(), 1, "mode {mode:?} t {t}: stroke count");
                assert!(g.strokes[0].closed, "mode {mode:?} t {t}: closed flag");
                let pts = &g.strokes[0].pts;
                assert_eq!(pts.len(), 2, "mode {mode:?} t {t}: point count");
                assert!(
                    dist(pts[0], a.strokes[0].pts[0]) <= TOL_EXACT
                        && dist(pts[1], a.strokes[0].pts[1]) <= TOL_EXACT,
                    "mode {mode:?} t {t}: {pts:?} is not the 10-unit input"
                );
            }
        }

        // Closed 2-point side against a closed 5-point side: the 5-point side
        // comes back (cyclically intact) at t = 1.
        let pentagon: Vec<P3> = (0..5)
            .map(|i| {
                let th = std::f64::consts::TAU * i as f64 / 5.0;
                [th.cos(), th.sin(), 0.0]
            })
            .collect();
        let mut bb = GeoBuilder::new();
        bb.stroke_closed(pentagon.clone(), 1.0, 0);
        let b = bb.build();
        let plan = MorphPlan::build(&a, &b, MorphMode::Pair);
        let g1 = plan.eval(1.0);
        assert_eq!(g1.strokes.len(), 1);
        assert!(g1.strokes[0].closed, "closed side stays closed");
        assert_eq!(g1.strokes[0].pts.len(), 5, "5-point side keeps 5 points");
        assert!(
            max_dev(&g1.strokes[0].pts, &pentagon) <= TOL_RESAMPLE,
            "closed 5-point side was distorted at t = 1"
        );
        // And the 2-point side is only resampled along its line, never folded.
        let g0 = plan.eval(0.0);
        assert_eq!(g0.strokes[0].pts.len(), 5);
        for (i, p) in g0.strokes[0].pts.iter().enumerate() {
            assert!(p[1].abs() <= 1e-12, "collapsed off the input line: {p:?}");
            assert!(
                (0.0..=10.0).contains(&p[0]),
                "resampled outside the 10-unit stroke: {p:?}"
            );
            if i > 0 {
                assert!(
                    p[0] >= g0.strokes[0].pts[i - 1][0],
                    "resampled backwards along the stroke: {p:?}"
                );
            }
        }
        assert_eq!(g0.strokes[0].pts[0], a.strokes[0].pts[0]);
        assert_eq!(g0.strokes[0].pts[4], a.strokes[0].pts[1]);
    }

    /// All-empty-stroke input in `Single` mode yields an empty plan, never a
    /// stroke with zero points.
    #[test]
    fn issue_7_single_mode_all_empty_strokes_stay_empty() {
        let mut b = GeoBuilder::new();
        b.stroke(vec![], 1.0, 0);
        b.stroke(vec![], 1.0, 0);
        let g = b.build();
        for mode in [MorphMode::Single, MorphMode::Pair, MorphMode::Auto] {
            let plan = MorphPlan::build(&g, &g, mode);
            assert_eq!(plan.points(), 0, "mode {mode:?}: point count");
            for t in [0.0, 0.5, 1.0] {
                let out = plan.eval(t);
                assert!(
                    out.strokes.is_empty(),
                    "mode {mode:?} t {t}: emitted {} stroke(s) for empty input",
                    out.strokes.len()
                );
                assert!(out.strokes.iter().all(|s| !s.pts.is_empty()));
                assert_eq!(out.version, g.version + 1);
            }
        }

        // One empty side only: nothing to draw either.
        let real = circle(8);
        let plan = MorphPlan::build(&g, &real, MorphMode::Single);
        assert_eq!(plan.points(), 0);
        assert!(plan.eval(0.5).strokes.is_empty());
        assert!(plan.eval(0.0).strokes.iter().all(|s| !s.pts.is_empty()));
    }

    // -------------------------------------------------------- 3D Procrustes (s2b-05)

    /// 33-point non-planar staircase; every step is a unit coordinate step,
    /// giving exact integer cumulative lengths: resampling with
    /// `k = points` reproduces the input array bit-for-bit.
    fn staircase() -> Geo {
        let mut p = [0.0f64; 3];
        let mut pts = vec![p];
        let dirs: [[f64; 3]; 6] = [
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
        ];
        for i in 0..32 {
            let d = dirs[i % dirs.len()];
            for c in 0..3 {
                p[c] += d[c];
            }
            pts.push(p);
        }
        geo_of(pts, false)
    }

    /// Independent Rodrigues rotation about `axis` by `angle` radians.
    fn rotate_about(axis: [f64; 3], angle: f64, p: P3) -> P3 {
        let n = (axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2]).sqrt();
        let a = [axis[0] / n, axis[1] / n, axis[2] / n];
        let (s, c) = angle.sin_cos();
        let dot = a[0] * p[0] + a[1] * p[1] + a[2] * p[2];
        let cx = a[1] * p[2] - a[2] * p[1];
        let cy = a[2] * p[0] - a[0] * p[2];
        let cz = a[0] * p[1] - a[1] * p[0];
        let omc = 1.0 - c;
        [
            p[0] * c + cx * s + a[0] * dot * omc,
            p[1] * c + cy * s + a[1] * dot * omc,
            p[2] * c + cz * s + a[2] * dot * omc,
        ]
    }

    fn bits_eq(x: &[P3], y: &[P3]) -> bool {
        x.len() == y.len()
            && x.iter()
                .zip(y)
                .all(|(p, q)| (0..3).all(|c| p[c].to_bits() == q[c].to_bits()))
    }

    /// Golden planar frames captured from the pre-change (`main` @ `e0a1746`)
    /// 2D Procrustes path on the fixture below. Bit-for-bit constants.
    const GOLDEN_PLANAR_0_25: [P3; 12] = [
        [1.066681702731229, 0.324261099081373, 0.0],
        [1.0097646743185156, 0.4592280144005235, 0.0],
        [0.93502842025527, 0.5852046339880262, 0.0],
        [0.8438605121109232, 0.6998520451174727, 0.0],
        [0.73795359556288, 0.8010416759172052, 0.0],
        [0.6192739643229418, 0.8868948149562215, 0.0],
        [0.4900250534474031, 0.955817491860035, 0.0],
        [0.3526065298229537, 1.0065300713544465, 0.0],
        [0.20956973936443013, 1.038091011286977, 0.0],
        [0.06357033810263814, 1.0499143435287206, 0.0],
        [-0.0826810133749466, 1.041780553201921, 0.0],
        [-0.2264689767115289, 1.0138406542468774, 0.0],
    ];
    const GOLDEN_PLANAR_0_5: [P3; 12] = [
        [1.129540044411876, 0.4623936933183234, 0.0],
        [1.050327174822798, 0.5975942099751346, 0.0],
        [0.9534702985067334, 0.7207713341626213, 0.0],
        [0.8407676839153804, 0.8296381292705785, 0.0],
        [0.7143117953522771, 0.9221733477580332, 0.0],
        [0.5764504437688367, 0.9966589581293794, 0.0],
        [0.42974319673207445, 1.0517120423272641, 0.0],
        [0.27691385686722536, 1.0863104713274285, 0.0],
        [0.12079989107210692, 1.0998118822361282, 0.0],
        [-0.035700250587197835, 1.0919656045567094, 0.0],
        [-0.18968094820907322, 1.0629173141993487, 0.0],
        [-0.3382833585060241, 1.0132063288264792, 0.0],
    ];
    const GOLDEN_PLANAR_0_75: [P3; 12] = [
        [1.1660590881806774, 0.609287168756985, 0.0],
        [1.063603921755157, 0.7410593570038873, 0.0],
        [0.9441865614996476, 0.8576803876641594, 0.0],
        [0.8100241393277569, 0.9569850461632929, 0.0],
        [0.6636075475784845, 1.037129617926982, 0.0],
        [0.5076551924999189, 1.0966261192367837, 0.0],
        [0.34506252365405854, 1.134369923499716, 0.0],
        [0.17884827629217065, 1.1496602700157177, 0.0],
        [0.012098424777896383, 1.14221327447217, 0.0],
        [-0.1520911123674508, 1.112167199609472, 0.0],
        [-0.31067195204524634, 1.0600798882011884, 0.0],
        [-0.460699843605636, 0.9869184060086971, 0.0],
    ];

    /// A non-planar similarity `b = s·R·a + t` (120° about the tilted body
    /// diagonal `(1,1,1)`, scale 2, translation) is undone by the 3D Horn
    /// solve: residual ~0, endpoints bit-exact, midpoint on the aligned path.
    #[test]
    fn morph_procrustes_3d_recovers_a_known_similarity() {
        let a = staircase();
        // R = cyclic coordinate permutation (x, y, z) -> (y, z, x): a proper
        // rotation by 120° about the tilted axis (1,1,1), exact in f64, so
        // both endpoints survive resampling bit-exactly.
        let b = map_geo(&a, |p| {
            [2.0 * p[1] + 0.5, 2.0 * p[2] - 1.0, 2.0 * p[0] + 1.5]
        });
        let plan = MorphPlan::build(&a, &b, MorphMode::Pair);
        assert_eq!(plan.pairs.len(), 1);
        let pair = &plan.pairs[0];
        assert!(!pair.rev, "a rotated copy must not be reversed");
        let sim = pair
            .sim
            .expect("3D Procrustes should fire on a non-planar pair");
        assert!(sim.rot3.is_some(), "non-planar pair must take the 3D path");
        let before = residual(&pair.from, &pair.to, pair.start, pair.rev);
        let after = residual_sim(&pair.from, &pair.to, pair.start, pair.rev, Some(sim));
        assert!(before > 1.0, "unaligned residual is not large: {before}");
        assert!(
            after < 1e-12 && after < before * 1e-12,
            "aligned residual {after:e} is not ~0 (unaligned {before:e})"
        );
        assert!((sim.scale - 0.5).abs() < 1e-9, "scale {}", sim.scale);

        // Endpoints are bit-exact against the raw inputs.
        let g0 = plan.eval(0.0);
        let g1 = plan.eval(1.0);
        assert!(
            bits_eq(&g0.strokes[0].pts, &a.strokes[0].pts),
            "eval(0) is not bit-exact against a"
        );
        assert!(
            bits_eq(&g1.strokes[0].pts, &b.strokes[0].pts),
            "eval(1) is not bit-exact against b"
        );

        // t = 0.5 follows the aligned correspondence: T(b) == a, so
        // p(t) = S(t)(a) and every centroid radius scales by
        // sc = 1 + t(1/s - 1) = 1.5 — a similarity, not a collapse.
        let mid = plan.eval(0.5);
        let mid_pts = &mid.strokes[0].pts;
        let a_pts = &a.strokes[0].pts;
        let sc = 1.0 + 0.5 * (1.0 / sim.scale - 1.0);
        for i in [0, 5, 17, 32] {
            let ra = dist(a_pts[i], centroid(a_pts));
            let rm = dist(mid_pts[i], centroid(mid_pts));
            assert!(
                (rm - sc * ra).abs() < 1e-9,
                "mid frame point {i}: radius {rm} != {sc} * {ra}"
            );
        }
        assert!(
            max_dev(mid_pts, a_pts) > 0.05,
            "midpoint collapsed onto a instead of following S(t)(a)"
        );
    }

    /// 60° / 90° rotations about x, y and z of a non-planar shape interpolate
    /// as rotations (centroid radii preserved) with exact endpoints.
    #[test]
    fn morph_procrustes_3d_rotates_about_x_y_and_z() {
        let a = staircase();
        let a_pts = &a.strokes[0].pts;
        for (label, axis) in [
            ("x", [1.0, 0.0, 0.0]),
            ("y", [0.0, 1.0, 0.0]),
            ("z", [0.0, 0.0, 1.0]),
        ] {
            for deg in [60.0f64, 90.0] {
                let angle = deg.to_radians();
                let b = map_geo(&a, |p| rotate_about(axis, angle, p));
                let plan = MorphPlan::build(&a, &b, MorphMode::Pair);
                let pair = &plan.pairs[0];
                assert!(!pair.rev, "rot {label} {deg}: reversed");
                let sim = pair
                    .sim
                    .unwrap_or_else(|| panic!("rot {label} {deg}: no similarity kept"));
                assert!(sim.rot3.is_some(), "rot {label} {deg}: not on the 3D path");
                assert!(
                    (sim.scale - 1.0).abs() < 1e-9,
                    "rot {label} {deg}: scale {}",
                    sim.scale
                );
                let before = residual(&pair.from, &pair.to, pair.start, pair.rev);
                let after = residual_sim(&pair.from, &pair.to, pair.start, pair.rev, Some(sim));
                assert!(
                    after < before * 1e-12,
                    "rot {label} {deg}: residual {before:e} -> {after:e}"
                );

                let mid = plan.eval(0.5);
                let mid_pts = &mid.strokes[0].pts;
                for i in [0, 9, 17, 32] {
                    let ra = dist(a_pts[i], centroid(a_pts));
                    let rm = dist(mid_pts[i], centroid(mid_pts));
                    assert!(
                        (rm - ra).abs() <= 1e-9,
                        "rot {label} {deg} point {i}: radius {rm} vs {ra} (collapse)"
                    );
                }
                assert!(
                    max_dev(mid_pts, a_pts) > 0.1,
                    "rot {label} {deg}: midpoint did not move"
                );

                // `eval` special-cases the endpoints: bit-exact against the
                // stored resampled endpoints, and the inputs within resample
                // tolerance (b's rotated segments can round by an ulp before
                // resampling; a's unit staircase is exact).
                let g0 = plan.eval(0.0);
                let g1 = plan.eval(1.0);
                assert!(
                    bits_eq(&g0.strokes[0].pts, &pair.from),
                    "rot {label} {deg}: eval(0) != from bits"
                );
                assert!(
                    bits_eq(&g1.strokes[0].pts, &pair.to),
                    "rot {label} {deg}: eval(1) != to bits"
                );
                assert!(
                    bits_eq(&g0.strokes[0].pts, a_pts),
                    "rot {label} {deg}: eval(0) != a bits"
                );
                assert!(
                    max_dev(&pair.to, &b.strokes[0].pts) <= TOL_EXACT,
                    "rot {label} {deg}: to deviates from b"
                );
            }
        }
    }

    /// Cross-platform equality for the planar goldens: they were captured on
    /// Linux (glibc) and Windows' UCRT `sin_cos` rounds differently, which
    /// shifts a value by up to two ulp through resampling and the interpolated
    /// similarity. A change to the planar path moves points by orders of
    /// magnitude more than this (the 3D solver or a dropped translation shifts
    /// them by ~1e-3 or more), so 1e-12 relative still pins the 12 significant
    /// digits of every golden coordinate.
    fn golden_close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-12 * b.abs().max(1.0)
    }

    /// Planar (`z = 0`) pairs stay on the 2D closed form and produce frames
    /// equal to the pre-change code's goldens (bit-exact on Linux; within two
    /// ulp on Windows, where `sin_cos` rounds differently), at t = 0.25, 0.5
    /// and 0.75.
    #[test]
    fn morph_procrustes_coplanar_is_bit_identical_to_2d() {
        let a = arc(12, 0.2, 1.7);
        let angle = 30.0f64.to_radians();
        let scale = 1.3;
        let (sin, cos) = angle.sin_cos();
        let b = map_geo(&a, |p| {
            [
                scale * (cos * p[0] - sin * p[1]) + 0.2,
                scale * (sin * p[0] + cos * p[1]) - 0.1,
                p[2],
            ]
        });
        let plan = MorphPlan::build(&a, &b, MorphMode::Pair);
        let pair = &plan.pairs[0];
        let sim = pair.sim.expect("planar Procrustes should fire");
        assert!(sim.rot3.is_none(), "planar pair must use the 2D path");
        assert!(
            (sim.scale - 1.0 / scale).abs() < 1e-12,
            "scale {}",
            sim.scale
        );
        assert!((sim.theta + angle).abs() < 1e-12, "theta {}", sim.theta);

        for (t, golden) in [
            (0.25, &GOLDEN_PLANAR_0_25),
            (0.5, &GOLDEN_PLANAR_0_5),
            (0.75, &GOLDEN_PLANAR_0_75),
        ] {
            let got = plan.eval(t);
            let pts = &got.strokes[0].pts;
            assert_eq!(pts.len(), golden.len(), "t {t}: point count");
            for (i, (g, w)) in pts.iter().zip(golden.iter()).enumerate() {
                for c in 0..3 {
                    assert!(
                        golden_close(g[c], w[c]),
                        "t {t} point {i} coord {c}: {g:?} != {w:?} — planar path moved"
                    );
                }
            }
        }
    }

    /// Degenerate pairs are total: no panic, and every output coordinate is
    /// finite whenever the inputs were finite.
    #[test]
    fn morph_procrustes_degenerate_pairs_never_panic() {
        let check_finite = |label: &str, plan: &MorphPlan| {
            for t in [0.0, 0.25, 0.5, 0.75, 1.0] {
                let g = plan.eval(t);
                for (s, stroke) in g.strokes.iter().enumerate() {
                    for (i, p) in stroke.pts.iter().enumerate() {
                        assert!(
                            p.iter().all(|c| c.is_finite()),
                            "{label} t {t} stroke {s} point {i}: non-finite {p:?}"
                        );
                    }
                }
            }
        };

        // 2-point non-planar pair: the 3D solver needs 3 points, no sim kept.
        let a2 = geo_of(vec![[0.0, 0.0, 0.2], [1.0, 0.2, 1.0]], false);
        let b2 = map_geo(&a2, |p| rotate_about([1.0, 2.0, 3.0], 0.7, p));
        let plan = MorphPlan::build(&a2, &b2, MorphMode::Pair);
        assert!(plan.pairs[0].sim.is_none(), "3D solver must decline k = 2");
        check_finite("2-point non-planar", &plan);

        // 2-point planar pair: old 2D path handles it (total, no panic).
        let a2p = geo_of(vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]], false);
        let b2p = geo_of(vec![[0.5, 0.5, 0.0], [0.5, 1.5, 0.0]], false);
        let plan = MorphPlan::build(&a2p, &b2p, MorphMode::Pair);
        check_finite("2-point planar", &plan);

        // Identical / zero-variance points: zero residual is not strictly
        // lowered, so no similarity is kept and eval is a plain lerp.
        let same = geo_of(vec![[0.7, -0.2, 0.3]; 5], false);
        for mode in [MorphMode::Pair, MorphMode::Auto, MorphMode::Single] {
            let plan = MorphPlan::build(&same, &same, mode);
            assert!(
                plan.pairs.iter().all(|p| p.sim.is_none()),
                "mode {mode:?}: zero-variance pair kept a similarity"
            );
            check_finite("identical points", &plan);
        }

        // Collinear non-planar pair: Horn's problem is degenerate instead of
        // ill-posed; the result is total and finite (a deterministic proper
        // rotation if kept).
        let line: Vec<P3> = (0..8)
            .map(|i| {
                let u = i as f64 - 3.5;
                [u, 2.0 * u, -3.0 * u]
            })
            .collect();
        let a_line = geo_of(line, false);
        let b_line = map_geo(&a_line, |p| {
            let r = rotate_about([0.3, -1.0, 0.5], 0.8, p);
            [1.5 * r[0] - 0.4, 1.5 * r[1] + 0.3, 1.5 * r[2] - 0.2]
        });
        let plan = MorphPlan::build(&a_line, &b_line, MorphMode::Pair);
        if let Some(sim) = plan.pairs[0].sim {
            assert!(sim.scale.is_finite() && sim.scale > 0.0);
        }
        check_finite("collinear", &plan);

        // Non-finite coordinates: no panic, and no similarity is kept.
        let a_nan = geo_of(
            vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.5, 0.2],
                [f64::NAN, 1.0, 1.0],
                [2.0, -0.3, 1.5],
            ],
            false,
        );
        let b_nan = map_geo(&a_nan, |p| [p[1] + 0.1, p[2], p[0] - 0.2]);
        for (a, b) in [(&a_nan, &b_nan), (&b_nan, &a_nan)] {
            let plan = MorphPlan::build(a, b, MorphMode::Pair);
            assert!(plan.pairs[0].sim.is_none(), "NaN pair kept a similarity");
            for t in [0.0, 0.25, 0.5, 0.75, 1.0] {
                let _ = plan.eval(t); // must not panic
            }
        }
    }
}
