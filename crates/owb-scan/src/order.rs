//! Stroke visit order — a cyclic tour over oriented strokes (issue #38).
//!
//! A frame is a closed loop (`scan.rs` emits one transition after *every* stroke, the
//! last one back to the first), so the objective is a **cyclic tour**: the closing edge
//! from the last stroke's exit to the first stroke's entry is part of `travel`, exactly
//! as the scan pays it. Every stroke is a two-point cluster — the beam may draw a line in
//! either direction at zero cost — so the tour carries an orientation per stroke and the
//! objective is the stacker-crane / two-point-cluster tour, not a fixed-direction TSP.
//!
//! The solver, all of it deterministic (no wall clock, no hashing order):
//!
//! 1. **Construction** — nearest-neighbour from stroke 0, choosing the nearer of an
//!    unvisited stroke's two endpoints (ties -> lower index, forward before reversed).
//! 2. **Local search** — a work queue over strokes; at each stroke the best improving
//!    move among its candidate endpoints (the `CANDIDATES` nearest other-stroke endpoints
//!    of each endpoint, built on a uniform grid) is applied and the touched boundary
//!    strokes are re-queued:
//!    - 2-opt on the cyclic tour: cutting two edges and reversing the arc between them
//!      *flips the orientation of every stroke in the arc*, which keeps every internal
//!      edge cost unchanged, so a move is priced by its two new boundary edges only;
//!    - Or-opt: relocating a chain of 1–3 strokes to another edge, forward or reversed;
//!    - single-stroke reversal (the length-1 2-opt case).
//! 3. **3-opt** — cut three edges, reorder and/or reverse the three segments. Reversing
//!    a segment flips its strokes, so again only the three boundary edges are priced.
//!    Candidate lists enumerate the moving triples; a triple is only evaluated when its
//!    two candidate edges are shorter than the three it would replace.
//! 4. **ILS** — double-bridge kicks followed by local search, keeping the best tour
//!    (fixed kick count and fixed seed: same geometry, same tour).
//!
//! Closed strokes are entered and left at `pts[0]` (the loop is drawn starting there and
//! returns to it), so their entry and exit coincide and they are never reversed. A stroke
//! with no points parks on the origin.
//!
//! `travel` / `travel_tour` score a tour. `solve` returns the tour; `solve_report` also
//! returns the travel after each stage (naive, NN, 2-opt, Or-opt, 3-opt, ILS) for the
//! benchmarks and tests of #38.

use std::collections::{HashMap, VecDeque};

use owb_core::geo::{Geo, Stroke, P3};

/// Candidate endpoints examined per tour endpoint (the `K` of the candidate lists).
const CANDIDATES: usize = 12;

/// Double-bridge perturbations run after the local optimum (#38 ILS).
const ILS_KICKS: usize = 16;

/// A move must beat this fraction of the current travel to count as an improvement: the
/// sum of ~n distances in `f64` drifts by a few ulps, so `1e-11` relative is far above
/// the rounding noise and far below any real boundary-edge gain.
const REL_EPS: f64 = 1e-11;

/// Guard on moves accepted per local-search call (and on 3-opt passes): the search
/// accepts only strictly improving moves, so this is a safety stop, not a working limit.
const MAX_SWEEPS: usize = 10_000;

/// Euclidean distance in user units (`f64` geometry, z included).
fn dist(a: P3, b: P3) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let dz = b[2] - a[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// Squared distance (candidate ranking only — avoids the `sqrt`).
fn dist2(a: P3, b: P3) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let dz = b[2] - a[2];
    dx * dx + dy * dy + dz * dz
}

/// Where the beam enters a stroke: `pts[0]`; the origin for a stroke with no points.
pub(crate) fn entry_of(s: &Stroke) -> P3 {
    s.pts.first().copied().unwrap_or([0.0; 3])
}

/// Where the beam leaves a stroke: its last point, or `pts[0]` for a closed stroke —
/// the loop starts at `pts[0]` and returns to it, so the entry and the exit coincide
/// (the closing transition leaves from the last sample, one step short of `pts[0]`).
pub(crate) fn exit_of(s: &Stroke) -> P3 {
    if s.closed {
        entry_of(s)
    } else {
        s.pts.last().copied().unwrap_or([0.0; 3])
    }
}

/// A stroke may be traversed backwards when it is an open polyline with at least two
/// points; a closed loop and a degenerate stroke are symmetric (`entry == exit`).
pub(crate) fn reversible(s: &Stroke) -> bool {
    !s.closed && s.pts.len() > 1
}

/// One resolved visit order: the stroke indices in visit order plus one direction flag
/// per visited stroke (`reversed[i]` is aligned with `order[i]`; `true` means the stroke
/// is drawn from its last point to its first).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Tour {
    pub order: Vec<usize>,
    pub reversed: Vec<bool>,
}

impl Tour {
    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
}

/// Travel after each stage of the #38 solver, for the benchmarks and tests.
#[derive(Debug, Clone, PartialEq)]
pub struct SolveReport {
    /// Import order, all strokes forward.
    pub naive: f64,
    /// After nearest-neighbour construction.
    pub nearest_neighbour: f64,
    /// After 2-opt (cyclic, orientation-flipping).
    pub two_opt: f64,
    /// After Or-opt (chains 1–3, both directions).
    pub or_opt: f64,
    /// After 3-opt (segments reordered / reversed).
    pub three_opt: f64,
    /// After the ILS double-bridge kicks (`solve` returns this tour).
    pub ils: f64,
    /// The final tour.
    pub tour: Tour,
}

/// Resolve the visit tour for `geo` with the full solver: nearest-neighbour, 2-opt,
/// Or-opt, 3-opt and ILS with candidate lists. Deterministic.
pub fn solve(geo: &Geo) -> Tour {
    solve_report(geo).tour
}

/// Resolve the tour and report the travel after every stage (#38 benchmarks / tests).
pub fn solve_report(geo: &Geo) -> SolveReport {
    let n = geo.strokes.len();
    if n == 0 {
        return SolveReport {
            naive: 0.0,
            nearest_neighbour: 0.0,
            two_opt: 0.0,
            or_opt: 0.0,
            three_opt: 0.0,
            ils: 0.0,
            tour: Tour::default(),
        };
    }

    let starts: Vec<P3> = geo.strokes.iter().map(entry_of).collect();
    let ends: Vec<P3> = geo.strokes.iter().map(exit_of).collect();
    let can_rev: Vec<bool> = geo.strokes.iter().map(reversible).collect();

    if n == 1 {
        let naive = dist(ends[0], starts[0]);
        return SolveReport {
            naive,
            nearest_neighbour: naive,
            two_opt: naive,
            or_opt: naive,
            three_opt: naive,
            ils: naive,
            tour: Tour {
                order: vec![0],
                reversed: vec![false],
            },
        };
    }

    let naive: Vec<usize> = (0..n).collect();
    let naive = travel(geo, &naive);
    let (nn_order, nn_rev) = nearest_neighbour(&starts, &ends, &can_rev);
    let mut st = State::new(nn_order, nn_rev, &starts, &ends);
    let nearest_neighbour_travel = st.total;

    let solver = Solver {
        starts: &starts,
        ends: &ends,
        can_rev: &can_rev,
        eps: EndpointSet::new(&starts, &ends, &can_rev),
    };

    // Stage 2a: 2-opt + single-stroke reversals only.
    solver.local_search(&mut st, false);
    let two_opt = st.total;

    // Stage 2b: Or-opt joins the move set.
    solver.local_search(&mut st, true);
    let or_opt = st.total;

    // Stage 3: 3-opt, then re-converge the cheaper moves.
    solver.three_opt_stage(&mut st);
    let three_opt = st.total;

    // Stage 4: ILS double-bridge kicks, then a final 3-opt/2-opt/Or-opt polish.
    solver.ils(&mut st);
    solver.three_opt_stage(&mut st);
    let ils = st.total;

    // Anchor the representation at stroke 0 (rotation is free on a cyclic tour and keeps
    // the emitted frame's first sample on the lowest-index stroke).
    let at = st.pos[0];
    let mut order = Vec::with_capacity(n);
    let mut reversed = Vec::with_capacity(n);
    for k in 0..n {
        let p = (at + k) % n;
        order.push(st.ord[p]);
        reversed.push(st.rev[p]);
    }

    SolveReport {
        naive,
        nearest_neighbour: nearest_neighbour_travel,
        two_opt,
        or_opt,
        three_opt,
        ils,
        tour: Tour { order, reversed },
    }
}

/// Total travel of a tour with every stroke forward (closed tour: the closing edge from
/// the last stroke's exit back to the first stroke's entry is included). Out-of-range
/// indices are skipped rather than panicking.
pub fn travel(geo: &Geo, order: &[usize]) -> f64 {
    let n = geo.strokes.len();
    let k = order.len();
    let mut total = 0.0;
    for t in 0..k {
        let a = order[t];
        let b = order[(t + 1) % k];
        if a >= n || b >= n {
            continue;
        }
        total += dist(exit_of(&geo.strokes[a]), entry_of(&geo.strokes[b]));
    }
    total
}

/// Total travel of an oriented tour (closing edge included). A reversed flag shorter
/// than `order` is read as `false`; out-of-range indices are skipped.
pub fn travel_tour(geo: &Geo, tour: &Tour) -> f64 {
    let n = geo.strokes.len();
    let k = tour.order.len();
    let mut total = 0.0;
    for t in 0..k {
        let a = tour.order[t];
        let b = tour.order[(t + 1) % k];
        if a >= n || b >= n {
            continue;
        }
        let sa = &geo.strokes[a];
        let sb = &geo.strokes[b];
        let ra = tour.reversed.get(t).copied().unwrap_or(false) && reversible(sa);
        let rb = tour.reversed.get((t + 1) % k).copied().unwrap_or(false) && reversible(sb);
        let exit = if ra { entry_of(sa) } else { exit_of(sa) };
        let entry = if rb { exit_of(sb) } else { entry_of(sb) };
        total += dist(exit, entry);
    }
    total
}

/// Nearest-neighbour construction from stroke 0, orientation-aware: at every step the
/// unvisited stroke whose nearer endpoint is closest is chosen (ties -> lower index,
/// forward before reversed).
fn nearest_neighbour(starts: &[P3], ends: &[P3], can_rev: &[bool]) -> (Vec<usize>, Vec<bool>) {
    let n = starts.len();
    let mut order = Vec::with_capacity(n);
    let mut reversed = Vec::with_capacity(n);
    let mut visited = vec![false; n];
    let mut at = 0usize;
    let mut at_rev = false;
    while order.len() < n {
        visited[at] = true;
        order.push(at);
        reversed.push(at_rev);
        if order.len() == n {
            break;
        }
        let from = if at_rev && can_rev[at] {
            starts[at]
        } else {
            ends[at]
        };
        let mut next = usize::MAX;
        let mut next_rev = false;
        let mut best = f64::INFINITY;
        for j in 0..n {
            if visited[j] {
                continue;
            }
            // Squared distances: the comparison is the same and avoids the `sqrt`.
            let mut d = dist2(from, starts[j]);
            let mut r = false;
            if can_rev[j] {
                let back = dist2(from, ends[j]);
                if back < d {
                    d = back;
                    r = true;
                }
            }
            // `next == usize::MAX` keeps the first unvisited index even when every
            // distance is NaN, so the loop always makes progress; strict `<` keeps the
            // lower index (and forward) on ties.
            if next == usize::MAX || d < best {
                best = d;
                next = j;
                next_rev = r;
            }
        }
        at = next;
        at_rev = next_rev;
    }
    (order, reversed)
}

/// A two-endpoint geometry view of the strokes: per stroke, its entry and exit endpoint
/// ids and the `CANDIDATES` nearest other-stroke endpoints of each endpoint.
struct EndpointSet {
    /// Endpoint id -> stroke index.
    stroke: Vec<usize>,
    /// Endpoint id -> side (0 = stroke start, 1 = stroke end; symmetric strokes have
    /// only side 0).
    side: Vec<u8>,
    start_ep: Vec<usize>,
    end_ep: Vec<usize>,
    /// Endpoint id -> candidate endpoint ids with distances, nearest first, ties by
    /// lower endpoint id. Same-stroke endpoints are excluded.
    cand: Vec<Vec<(usize, f64)>>,
}

impl EndpointSet {
    fn new(starts: &[P3], ends: &[P3], can_rev: &[bool]) -> Self {
        let k = starts.len();
        let mut pts = Vec::with_capacity(k * 2);
        let mut stroke = Vec::with_capacity(k * 2);
        let mut side = Vec::with_capacity(k * 2);
        let mut start_ep = vec![0usize; k];
        let mut end_ep = vec![0usize; k];
        for s in 0..k {
            let id = pts.len();
            pts.push(starts[s]);
            stroke.push(s);
            side.push(0);
            start_ep[s] = id;
            if can_rev[s] {
                let id = pts.len();
                pts.push(ends[s]);
                stroke.push(s);
                side.push(1);
                end_ep[s] = id;
            } else {
                end_ep[s] = start_ep[s];
            }
        }
        let cand = build_candidates(&pts, &stroke);
        Self {
            stroke,
            side,
            start_ep,
            end_ep,
            cand,
        }
    }

    fn symmetric(&self, stroke: usize) -> bool {
        self.start_ep[stroke] == self.end_ep[stroke]
    }

    fn entry_ep(&self, stroke: usize, rev: bool) -> usize {
        if self.symmetric(stroke) {
            self.start_ep[stroke]
        } else if rev {
            self.end_ep[stroke]
        } else {
            self.start_ep[stroke]
        }
    }

    fn exit_ep(&self, stroke: usize, rev: bool) -> usize {
        if self.symmetric(stroke) {
            self.start_ep[stroke]
        } else if rev {
            self.start_ep[stroke]
        } else {
            self.end_ep[stroke]
        }
    }

    /// Cut indices whose segment boundary is the endpoint `ep`, in the current tour:
    /// one cut for an asymmetric endpoint (before the stroke when it is the entry, after
    /// it when it is the exit), both adjacent cuts for a symmetric stroke.
    fn cuts_of_ep(&self, ep: usize, st: &State) -> ([usize; 2], usize) {
        let n = st.ord.len();
        let s = self.stroke[ep];
        let p = st.pos[s];
        if self.symmetric(s) {
            ([p, (p + n - 1) % n], 2)
        } else {
            let is_exit = (self.side[ep] == 1) != st.rev[p];
            let cut = if is_exit { p } else { (p + n - 1) % n };
            ([cut, cut], 1)
        }
    }
}

/// Candidate lists: for every endpoint, the `CANDIDATES` nearest endpoints of *other*
/// strokes, via a uniform grid over the endpoint bbox. Deterministic: the ring search is
/// fixed and the final order is `(distance², endpoint id)`.
fn build_candidates(pts: &[P3], stroke: &[usize]) -> Vec<Vec<(usize, f64)>> {
    let m = pts.len();
    let mut out = vec![Vec::new(); m];
    if m == 0 {
        return out;
    }

    let mut lo = pts[0];
    let mut hi = pts[0];
    for p in pts {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    let span = [hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]];
    let max_span = span[0].max(span[1]).max(span[2]);
    if !(max_span > 0.0) || !max_span.is_finite() {
        // Every endpoint coincides: the next K endpoint ids are the deterministic answer.
        for (i, slot) in out.iter_mut().enumerate() {
            let mut d = 1;
            while slot.len() < CANDIDATES && d < m {
                let j = (i + d) % m;
                if stroke[j] != stroke[i] {
                    slot.push((j, 0.0));
                }
                d += 1;
            }
        }
        return out;
    }

    let cells = (m as f64).sqrt().ceil() as i32;
    let cells = cells.clamp(1, 128);
    let inv: [f64; 3] = [
        if span[0] > 0.0 {
            cells as f64 / span[0]
        } else {
            0.0
        },
        if span[1] > 0.0 {
            cells as f64 / span[1]
        } else {
            0.0
        },
        if span[2] > 0.0 {
            cells as f64 / span[2]
        } else {
            0.0
        },
    ];
    let cell_of = |p: P3| -> (i32, i32, i32) {
        let f = |v: f64, lo: f64, inv: f64| -> i32 {
            if inv == 0.0 {
                0
            } else {
                (((v - lo) * inv) as i32).clamp(0, cells - 1)
            }
        };
        (
            f(p[0], lo[0], inv[0]),
            f(p[1], lo[1], inv[1]),
            f(p[2], lo[2], inv[2]),
        )
    };
    let mut grid: HashMap<(i32, i32, i32), Vec<usize>> = HashMap::new();
    for (i, p) in pts.iter().enumerate() {
        grid.entry(cell_of(*p)).or_default().push(i);
    }

    let max_ring = cells.min(8);
    for (i, slot) in out.iter_mut().enumerate() {
        let ci = cell_of(pts[i]);
        let mut collected: Vec<(usize, f64)> = Vec::new();
        let mut r = 0i32;
        loop {
            for dx in -r..=r {
                for dy in -r..=r {
                    for dz in -r..=r {
                        if dx.abs().max(dy.abs()).max(dz.abs()) != r {
                            continue;
                        }
                        if let Some(bucket) = grid.get(&(ci.0 + dx, ci.1 + dy, ci.2 + dz)) {
                            for &j in bucket {
                                if j != i && stroke[j] != stroke[i] {
                                    collected.push((j, dist2(pts[i], pts[j])));
                                }
                            }
                        }
                    }
                }
            }
            if (collected.len() >= CANDIDATES * 2 && r >= 1) || r >= max_ring {
                break;
            }
            r += 1;
        }
        if collected.len() < CANDIDATES {
            // Sparse tail: complete from a full scan so every endpoint has K candidates
            // whenever the geometry has K other-stroke endpoints.
            for j in 0..m {
                if j != i && stroke[j] != stroke[i] {
                    collected.push((j, dist2(pts[i], pts[j])));
                }
            }
        }
        collected.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
        collected.truncate(CANDIDATES);
        for (j, d2) in collected {
            slot.push((j, d2.sqrt()));
        }
    }
    out
}

/// A tour being improved: visit order, orientations and the derived per-position points
/// and edge costs.
#[derive(Clone)]
struct State {
    ord: Vec<usize>,
    rev: Vec<bool>,
    entry: Vec<P3>,
    exit: Vec<P3>,
    pos: Vec<usize>,
    /// `edge[p]` = distance from position `p`'s exit to `(p+1)%n`'s entry.
    edge: Vec<f64>,
    total: f64,
}

impl State {
    fn new(ord: Vec<usize>, rev: Vec<bool>, starts: &[P3], ends: &[P3]) -> Self {
        let n = ord.len();
        let mut st = Self {
            ord,
            rev,
            entry: vec![[0.0; 3]; n],
            exit: vec![[0.0; 3]; n],
            pos: vec![0; n],
            edge: vec![0.0; n],
            total: 0.0,
        };
        st.rebuild(starts, ends);
        st
    }

    fn rebuild(&mut self, starts: &[P3], ends: &[P3]) {
        let n = self.ord.len();
        if n == 0 {
            self.total = 0.0;
            return;
        }
        for p in 0..n {
            let s = self.ord[p];
            self.pos[s] = p;
            if self.rev[p] && starts[s] != ends[s] {
                self.entry[p] = ends[s];
                self.exit[p] = starts[s];
            } else {
                self.entry[p] = starts[s];
                self.exit[p] = ends[s];
            }
        }
        let mut total = 0.0;
        for p in 0..n {
            let e = dist(self.exit[p], self.entry[(p + 1) % n]);
            self.edge[p] = e;
            total += e;
        }
        self.total = total;
    }

    fn next(&self, p: usize) -> usize {
        if p + 1 == self.ord.len() {
            0
        } else {
            p + 1
        }
    }

    fn prev(&self, p: usize) -> usize {
        if p == 0 {
            self.ord.len() - 1
        } else {
            p - 1
        }
    }
}

enum Move {
    TwoOpt {
        anchor: usize,
        cut: usize,
        gain: f64,
    },
    OrOpt {
        start: usize,
        len: usize,
        cut: usize,
        reverse: bool,
        gain: f64,
    },
}

impl Move {
    fn gain(&self) -> f64 {
        match self {
            Move::TwoOpt { gain, .. } | Move::OrOpt { gain, .. } => *gain,
        }
    }
}

struct ThreeOptMove {
    a: usize,
    b: usize,
    c: usize,
    order: [u8; 3],
    flip: [bool; 3],
    gain: f64,
}

struct Solver<'a> {
    starts: &'a [P3],
    ends: &'a [P3],
    can_rev: &'a [bool],
    eps: EndpointSet,
}

/// Is position `pos` inside the cyclic chain starting at `start` of length `len`?
fn in_chain(pos: usize, start: usize, len: usize, n: usize) -> bool {
    (pos + n - start) % n < len
}

/// The three cut indices in ascending order.
fn sort3(a: usize, b: usize, c: usize) -> (usize, usize, usize) {
    let (mut x, mut y, mut z) = (a, b, c);
    if x > y {
        std::mem::swap(&mut x, &mut y);
    }
    if y > z {
        std::mem::swap(&mut y, &mut z);
    }
    if x > y {
        std::mem::swap(&mut x, &mut y);
    }
    (x, y, z)
}

impl<'a> Solver<'a> {
    fn exit_ep(&self, st: &State, p: usize) -> usize {
        let s = st.ord[p];
        self.eps.exit_ep(s, st.rev[p])
    }

    fn entry_ep(&self, st: &State, p: usize) -> usize {
        let s = st.ord[p];
        self.eps.entry_ep(s, st.rev[p])
    }

    /// Best improving move anchored at position `p`: a reversal of the stroke at `p`,
    /// a 2-opt cut after `p`, and (when `allow_or`) Or-opt chains 1–3 starting at `p`.
    /// Ties keep the first move found (reversal, then candidate order, then Or-opt).
    fn best_move_at(&self, st: &State, p: usize, allow_or: bool) -> Option<Move> {
        let n = st.ord.len();
        if n < 2 {
            return None;
        }
        let eps = REL_EPS * st.total.max(1.0);
        let mut best: Option<Move> = None;

        // Single-stroke reversal: the length-1 2-opt case.
        if self.can_rev[st.ord[p]] {
            let prv = st.prev(p);
            let nxt = st.next(p);
            let old = dist(st.exit[prv], st.entry[p]) + dist(st.exit[p], st.entry[nxt]);
            let new = dist(st.exit[prv], st.exit[p]) + dist(st.entry[p], st.entry[nxt]);
            let gain = old - new;
            if gain > eps {
                best = Some(Move::TwoOpt {
                    anchor: prv,
                    cut: p,
                    gain,
                });
            }
        }

        // 2-opt: cut the edge after `p` and the edge after a candidate endpoint's cut.
        let p_next = st.next(p);
        let pe = self.exit_ep(st, p);
        let pp = st.exit[p];
        let q = st.entry[p_next];
        let old_e = st.edge[p];
        for &(ep, _) in &self.eps.cand[pe] {
            let (cuts, cnt) = self.eps.cuts_of_ep(ep, st);
            for ci in 0..cnt {
                let j = cuts[ci];
                if j == p {
                    continue;
                }
                let b = st.exit[j];
                let c = st.entry[st.next(j)];
                let gain = old_e + st.edge[j] - dist(pp, b) - dist(q, c);
                if gain > eps && best.as_ref().map_or(true, |m| gain > m.gain()) {
                    best = Some(Move::TwoOpt {
                        anchor: p,
                        cut: j,
                        gain,
                    });
                }
            }
        }

        if allow_or {
            for l in 1..=3usize {
                if l >= n {
                    continue;
                }
                let prev = st.prev(p);
                let last = (p + l - 1) % n;
                let next = st.next(last);
                let p_pt = st.exit[prev];
                let a = st.entry[p];
                let b = st.exit[last];
                let n_pt = st.entry[next];
                let removal = dist(p_pt, a) + dist(b, n_pt) - dist(p_pt, n_pt);
                let a_ep = self.entry_ep(st, p);
                let b_ep = self.exit_ep(st, last);
                for ep in [a_ep, b_ep] {
                    for &(ep2, _) in &self.eps.cand[ep] {
                        let (cuts, cnt) = self.eps.cuts_of_ep(ep2, st);
                        for ci in 0..cnt {
                            let j = cuts[ci];
                            let (j_pt, k_pt) = if j == prev {
                                // Inserting back into the removal gap: the new edges are
                                // priced against the post-removal edge P -> N (the
                                // forward placement is the identity, gain 0).
                                (p_pt, n_pt)
                            } else {
                                if in_chain(j, p, l, n) || in_chain(st.next(j), p, l, n) {
                                    continue;
                                }
                                (st.exit[j], st.entry[st.next(j)])
                            };
                            let base = removal
                                + if j == prev {
                                    dist(p_pt, n_pt)
                                } else {
                                    st.edge[j]
                                };
                            let gain_fwd = base - dist(j_pt, a) - dist(b, k_pt);
                            if gain_fwd > eps && best.as_ref().map_or(true, |m| gain_fwd > m.gain())
                            {
                                best = Some(Move::OrOpt {
                                    start: p,
                                    len: l,
                                    cut: j,
                                    reverse: false,
                                    gain: gain_fwd,
                                });
                            }
                            let gain_rev = base - dist(j_pt, b) - dist(a, k_pt);
                            if gain_rev > eps && best.as_ref().map_or(true, |m| gain_rev > m.gain())
                            {
                                best = Some(Move::OrOpt {
                                    start: p,
                                    len: l,
                                    cut: j,
                                    reverse: true,
                                    gain: gain_rev,
                                });
                            }
                        }
                    }
                }
            }
        }

        best
    }

    fn apply(&self, st: &mut State, mv: Move) {
        match mv {
            Move::TwoOpt { anchor, cut, .. } => self.apply_two_opt(st, anchor, cut),
            Move::OrOpt {
                start,
                len,
                cut,
                reverse,
                ..
            } => self.apply_or_opt(st, start, len, cut, reverse),
        }
    }

    /// Reverse the cyclic arc `(anchor, cut]` and flip the orientation of every stroke
    /// inside it (internal edges keep their cost; only the two boundary edges change).
    fn apply_two_opt(&self, st: &mut State, anchor: usize, cut: usize) {
        let n = st.ord.len();
        let len = (cut + n - anchor) % n;
        if len == 0 || len >= n {
            return;
        }
        let start = (anchor + 1) % n;
        for k in 0..len / 2 {
            let a = (start + k) % n;
            let b = (start + len - 1 - k) % n;
            st.ord.swap(a, b);
            st.rev.swap(a, b);
        }
        for k in 0..len {
            let a = (start + k) % n;
            let s = st.ord[a];
            if self.can_rev[s] {
                st.rev[a] = !st.rev[a];
            } else {
                st.rev[a] = false;
            }
        }
        st.rebuild(self.starts, self.ends);
    }

    /// Relocate the cyclic chain `start..start+len` to after `cut` (the cut position in
    /// the pre-move tour, `cut == prev(start)` being the removal gap), optionally
    /// reversing the chain (order reversed, every reversible stroke flipped).
    fn apply_or_opt(&self, st: &mut State, start: usize, len: usize, cut: usize, reverse: bool) {
        let n = st.ord.len();
        if len == 0 || len >= n {
            return;
        }
        let prev = st.prev(start);
        let next = (start + len) % n;
        let chain: Vec<usize> = (0..len).map(|k| (start + k) % n).collect();
        let mut order = Vec::with_capacity(n);
        let mut rev = Vec::with_capacity(n);
        let push_chain = |order: &mut Vec<usize>, rev: &mut Vec<bool>, st: &State| {
            if reverse {
                for &pos in chain.iter().rev() {
                    let s = st.ord[pos];
                    order.push(s);
                    rev.push(if self.can_rev[s] { !st.rev[pos] } else { false });
                }
            } else {
                for &pos in &chain {
                    let s = st.ord[pos];
                    order.push(s);
                    rev.push(if self.can_rev[s] { st.rev[pos] } else { false });
                }
            }
        };
        // Walk the remainder (from `next`, n - len positions, ending at `prev`),
        // inserting the chain after the position `cut`.
        let mut cur = next;
        for _ in 0..n - len {
            let s = st.ord[cur];
            order.push(s);
            rev.push(if self.can_rev[s] { st.rev[cur] } else { false });
            if cur == cut && cut != prev {
                push_chain(&mut order, &mut rev, st);
            }
            cur = (cur + 1) % n;
        }
        if cut == prev {
            push_chain(&mut order, &mut rev, st);
        }
        st.ord = order;
        st.rev = rev;
        st.rebuild(self.starts, self.ends);
    }

    /// The strokes whose boundary edges `mv` touches (captured before the move is
    /// applied), so the work queue re-examines exactly the neighbourhood that changed.
    fn boundary_strokes(&self, st: &State, mv: &Move) -> Vec<usize> {
        let n = st.ord.len();
        let mut v = match mv {
            Move::TwoOpt { anchor, cut, .. } => vec![
                st.ord[*anchor],
                st.ord[st.next(*anchor)],
                st.ord[*cut],
                st.ord[st.next(*cut)],
            ],
            Move::OrOpt {
                start, len, cut, ..
            } => {
                let last = (start + len - 1) % n;
                vec![
                    st.ord[st.prev(*start)],
                    st.ord[*start],
                    st.ord[last],
                    st.ord[st.next(last)],
                    st.ord[*cut],
                    st.ord[st.next(*cut)],
                ]
            }
        };
        v.sort_unstable();
        v.dedup();
        v
    }

    /// Queue-driven first-improvement local search over all strokes.
    fn local_search(&self, st: &mut State, allow_or: bool) {
        let seeds: Vec<usize> = (0..st.ord.len()).collect();
        self.local_search_from(st, allow_or, &seeds);
    }

    /// Local search seeded with `seeds` (stroke ids): only the seeded strokes and the
    /// neighbourhoods of every applied move are examined. A move can only create new
    /// improving moves at its changed boundary edges, so re-queueing the touched
    /// strokes and their positional neighbours converges to the same local optimum a
    /// full sweep would reach.
    fn local_search_from(&self, st: &mut State, allow_or: bool, seeds: &[usize]) {
        let n = st.ord.len();
        if n < 2 {
            return;
        }
        let mut queued = vec![false; n];
        let mut queue: VecDeque<usize> = VecDeque::new();
        for &s in seeds {
            if s < n && !queued[s] {
                queued[s] = true;
                queue.push_back(s);
            }
        }
        let cap = MAX_SWEEPS.saturating_mul(n).max(1);
        let mut moves = 0usize;
        while let Some(s) = queue.pop_front() {
            queued[s] = false;
            let p = st.pos[s];
            if let Some(mv) = self.best_move_at(st, p, allow_or) {
                let affected = self.boundary_strokes(st, &mv);
                self.apply(st, mv);
                for a in affected {
                    let pa = st.pos[a];
                    for d in 0..=2 {
                        let left = st.ord[(pa + n - d) % n];
                        if !queued[left] {
                            queued[left] = true;
                            queue.push_back(left);
                        }
                        let right = st.ord[(pa + d) % n];
                        if !queued[right] {
                            queued[right] = true;
                            queue.push_back(right);
                        }
                    }
                }
                moves += 1;
                if moves > cap {
                    break;
                }
            }
        }
    }

    // --------------------------------------------------------------- 3-opt

    /// Evaluate the 3-opt reconnection of the three segments split by cut edges
    /// `a`, `b`, `c` (edge `k` connects position `k` to `(k+1)%n`). Returns the best
    /// improving `(gain, segment order, flip flags)`.
    fn eval_three_opt(
        &self,
        st: &State,
        a: usize,
        b: usize,
        c: usize,
        old: f64,
    ) -> Option<(f64, [u8; 3], [bool; 3])> {
        let n = st.ord.len();
        // Cuts are unordered from the candidate scan; the segment split needs them in
        // cyclic order (a < b < c) so the three gaps tile the tour exactly once.
        let (a, b, c) = sort3(a, b, c);
        let s1 = (a + 1) % n;
        let s2 = (b + 1) % n;
        let s3 = (c + 1) % n;
        let l1 = b - a;
        let l2 = c - b;
        let l3 = (a + n) - c;
        if l1 == 0 || l2 == 0 || l3 == 0 {
            return None;
        }
        // Segment i endpoints: start `e[i]`, end `x[i]`.
        let e = [st.entry[s1], st.entry[s2], st.entry[s3]];
        let x = [st.exit[b], st.exit[c], st.exit[a]];
        // dd[i][si][j][sj] = dist(pt(i, si), pt(j, sj)) with pt(i, 1) = e[i] (start),
        // pt(i, 0) = x[i] (end). 12 distances cover all 15 reconnections.
        let pt = |i: usize, start: bool| if start { e[i] } else { x[i] };
        let mut dd = [[[[0.0f64; 2]; 3]; 2]; 3];
        for i in 0..3 {
            for j in i + 1..3 {
                for si in 0..2 {
                    for sj in 0..2 {
                        let d = dist(pt(i, si == 1), pt(j, sj == 1));
                        dd[i][si][j][sj] = d;
                        dd[j][sj][i][si] = d;
                    }
                }
            }
        }
        // Reversal of a segment flips its orientation flags: with flip `f`, the exit is
        // `pt(i, f)` (start when flipped) and the entry is `pt(j, !f)`.
        let edge = |dd: &[[[[f64; 2]; 3]; 2]; 3], k: usize, fk: bool, m: usize, fm: bool| {
            dd[k][fk as usize][m][(!fm) as usize]
        };
        let orders: [[u8; 3]; 2] = [[0, 1, 2], [0, 2, 1]];
        let mut best: Option<(f64, [u8; 3], [bool; 3])> = None;
        for order in orders {
            let o = [order[0] as usize, order[1] as usize, order[2] as usize];
            for mask in 0..8u8 {
                let flip = [mask & 1 != 0, mask & 2 != 0, mask & 4 != 0];
                if order == [0, 1, 2] && !flip[0] && !flip[1] && !flip[2] {
                    continue;
                }
                let cost = edge(&dd, o[0], flip[o[0]], o[1], flip[o[1]])
                    + edge(&dd, o[1], flip[o[1]], o[2], flip[o[2]])
                    + edge(&dd, o[2], flip[o[2]], o[0], flip[o[0]]);
                if best.as_ref().map_or(true, |(bc, _, _)| cost < *bc) {
                    best = Some((cost, order, flip));
                }
            }
        }
        let (cost, order, flip) = best?;
        let gain = old - cost;
        if gain > 0.0 {
            Some((gain, order, flip))
        } else {
            None
        }
    }

    /// Best improving 3-opt move whose first cut edge is after position `a`.
    fn best_three_opt_at(&self, st: &State, a: usize) -> Option<ThreeOptMove> {
        let n = st.ord.len();
        if n < 5 {
            return None;
        }
        let eps = REL_EPS * st.total.max(1.0);
        let a_next = st.next(a);
        let a_ep = self.exit_ep(st, a);
        let q_ep = self.entry_ep(st, a_next);
        let ea = st.edge[a];
        let mut best: Option<ThreeOptMove> = None;
        for &(ep1, d1) in &self.eps.cand[a_ep] {
            let (bcuts, bcnt) = self.eps.cuts_of_ep(ep1, st);
            for bi in 0..bcnt {
                let b = bcuts[bi];
                if b == a {
                    continue;
                }
                let eb = st.edge[b];
                for &(ep2, d2) in &self.eps.cand[q_ep] {
                    let (ccuts, ccnt) = self.eps.cuts_of_ep(ep2, st);
                    for ci in 0..ccnt {
                        let c = ccuts[ci];
                        if c == a || c == b {
                            continue;
                        }
                        let old = ea + eb + st.edge[c];
                        // The two candidate edges are two of the three new edges; if they
                        // already cost as much as the old boundary, no reconnection wins.
                        if d1 + d2 >= old {
                            continue;
                        }
                        if let Some((gain, order, flip)) = self.eval_three_opt(st, a, b, c, old) {
                            if gain > eps && best.as_ref().map_or(true, |m| gain > m.gain) {
                                best = Some(ThreeOptMove {
                                    a,
                                    b,
                                    c,
                                    order,
                                    flip,
                                    gain,
                                });
                            }
                        }
                    }
                }
            }
        }
        best
    }

    /// Reassemble the tour from the three segments in `mv.order`, reversing the segments
    /// whose flag is set (reversing flips every reversible stroke inside).
    fn apply_three_opt(&self, st: &mut State, mv: &ThreeOptMove) {
        let n = st.ord.len();
        let (a, b, c) = sort3(mv.a, mv.b, mv.c);
        let starts = [(a + 1) % n, (b + 1) % n, (c + 1) % n];
        let lens = [b - a, c - b, (a + n) - c];
        let mut order = Vec::with_capacity(n);
        let mut rev = Vec::with_capacity(n);
        for &seg in &mv.order {
            let seg = seg as usize;
            let start = starts[seg];
            let len = lens[seg];
            if mv.flip[seg] {
                for k in (0..len).rev() {
                    let pos = (start + k) % n;
                    let s = st.ord[pos];
                    order.push(s);
                    rev.push(if self.can_rev[s] { !st.rev[pos] } else { false });
                }
            } else {
                for k in 0..len {
                    let pos = (start + k) % n;
                    let s = st.ord[pos];
                    order.push(s);
                    rev.push(if self.can_rev[s] { st.rev[pos] } else { false });
                }
            }
        }
        st.ord = order;
        st.rev = rev;
        st.rebuild(self.starts, self.ends);
    }

    fn sweep_three_opt(&self, st: &mut State) -> bool {
        let n = st.ord.len();
        let mut changed = false;
        for s in 0..n {
            let p = st.pos[s];
            if let Some(mv) = self.best_three_opt_at(st, p) {
                self.apply_three_opt(st, &mv);
                changed = true;
            }
        }
        changed
    }

    fn three_opt_stage(&self, st: &mut State) {
        for _ in 0..MAX_SWEEPS {
            if !self.sweep_three_opt(st) {
                break;
            }
            self.local_search(st, true);
        }
        self.local_search(st, true);
    }

    // ---------------------------------------------------------------- ILS

    /// Classic double bridge: cut the linearised tour at `a < b < c` into A B C D and
    /// reconnect as A C B D (four boundary edges change; internal order and directions
    /// are preserved).
    /// Returns the boundary strokes whose edges changed (for the local search seeds).
    fn double_bridge(&self, st: &mut State, kick: u64) -> Vec<usize> {
        let n = st.ord.len();
        if n < 8 {
            return Vec::new();
        }
        let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ kick.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let mut rnd = |m: usize| -> usize {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 33) as usize) % m
        };
        let a = 1 + rnd(n - 3);
        let b = a + 1 + rnd(n - 2 - a);
        let c = b + 1 + rnd(n - 1 - b);
        let mut seeds = Vec::with_capacity(9);
        for k in [a, b, c] {
            seeds.push(st.ord[k - 1]);
            seeds.push(st.ord[k]);
        }
        seeds.push(st.ord[n - 1]);
        seeds.push(st.ord[0]);
        seeds.sort_unstable();
        seeds.dedup();
        let mut order = Vec::with_capacity(n);
        let mut rev = Vec::with_capacity(n);
        for (lo, hi) in [(0, a), (b, c), (a, b), (c, n)] {
            for p in lo..hi {
                order.push(st.ord[p]);
                rev.push(st.rev[p]);
            }
        }
        st.ord = order;
        st.rev = rev;
        st.rebuild(self.starts, self.ends);
        seeds
    }

    fn ils(&self, st: &mut State) {
        let n = st.ord.len();
        if n < 8 {
            return;
        }
        let eps = REL_EPS * st.total.max(1.0);
        let mut best = st.clone();
        for kick in 0..ILS_KICKS as u64 {
            let mut trial = best.clone();
            let seeds = self.double_bridge(&mut trial, kick);
            self.local_search_from(&mut trial, true, &seeds);
            if trial.total < best.total - eps {
                best = trial;
            }
        }
        *st = best;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use owb_core::geo::GeoBuilder;

    fn assert_tour(tour: &Tour, n: usize) {
        assert_eq!(tour.order.len(), n, "tour length");
        assert_eq!(tour.reversed.len(), n, "direction length");
        let mut seen = vec![false; n];
        for &i in &tour.order {
            assert!(i < n, "index {i} out of range for {n} strokes");
            assert!(!seen[i], "index {i} visited twice");
            seen[i] = true;
        }
    }

    /// 4x6 grid of short vertical strokes (length 0.1, unit spacing),
    /// index = row * cols + col.
    fn grid_geo(cols: usize, rows: usize) -> Geo {
        let mut b = GeoBuilder::new();
        for r in 0..rows {
            for c in 0..cols {
                let (x, y) = (c as f64, r as f64);
                b.polyline(&[(x, y), (x, y + 0.1)], 1.0, 0);
            }
        }
        b.build()
    }

    fn prng_unit(state: &mut u64) -> f64 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((*state >> 33) as f64) / 4_294_967_296.0
    }

    /// Deterministic scatter of `n` short strokes: fixed LCG seed, no wall clock.
    fn scatter_geo(n: usize) -> Geo {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut b = GeoBuilder::new();
        for _ in 0..n {
            let x = prng_unit(&mut state) * 20.0 - 10.0;
            let y = prng_unit(&mut state) * 20.0 - 10.0;
            let a = prng_unit(&mut state) * std::f64::consts::TAU;
            let len = 0.05 + prng_unit(&mut state) * 0.25;
            b.polyline(&[(x, y), (x + len * a.cos(), y + len * a.sin())], 1.0, 0);
        }
        b.build()
    }

    /// `chars` glyphs of three strokes each (~3 strokes per character), 40 glyphs per
    /// line, with a deterministic little jitter in the ink.
    fn text_like_geo(chars: usize) -> Geo {
        const PER_LINE: usize = 40;
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut b = GeoBuilder::new();
        for i in 0..chars {
            let (col, row) = (i % PER_LINE, i / PER_LINE);
            let x = col as f64 * 1.2;
            let y = -(row as f64) * 2.0;
            let (wide, tall, bar) = (
                0.6 + 0.6 * prng_unit(&mut state),
                0.8 + 0.5 * prng_unit(&mut state),
                0.25 + 0.4 * prng_unit(&mut state),
            );
            b.polyline(&[(x, y), (x + wide * 0.5, y + tall)], 1.0, 0);
            b.polyline(&[(x + wide * 0.5, y + tall), (x + wide, y)], 1.0, 0);
            b.polyline(
                &[
                    (x + wide * 0.2, y + tall * bar),
                    (x + wide * 0.8, y + tall * bar),
                ],
                1.0,
                0,
            );
        }
        b.build()
    }

    #[test]
    fn order_empty_geo_is_empty() {
        let geo = Geo::new();
        assert!(geo.is_empty());
        let tour = solve(&geo);
        assert!(tour.is_empty());
        assert_eq!(travel(&geo, &[]), 0.0);
    }

    #[test]
    fn order_single_stroke_is_index_zero() {
        let mut b = GeoBuilder::new();
        b.polyline(&[(1.0, 2.0), (3.0, 4.0)], 1.0, 0);
        let tour = solve(&b.build());
        assert_eq!(tour.order, vec![0]);
        assert_eq!(tour.reversed, vec![false]);
        // A single-point stroke is still one stroke.
        let mut c = GeoBuilder::new();
        c.stroke(vec![[0.0, 0.0, 0.0]], 1.0, 0);
        assert_eq!(solve(&c.build()).order, vec![0]);
    }

    #[test]
    fn order_two_strokes_visits_both() {
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (1.0, 0.0)], 1.0, 0);
        b.polyline(&[(3.0, 0.0), (4.0, 0.0)], 1.0, 0);
        let tour = solve(&b.build());
        assert_tour(&tour, 2);
        assert_eq!(tour.order, vec![0, 1]);
    }

    #[test]
    fn order_is_a_permutation_of_all_strokes() {
        for n in [2usize, 3, 7, 40, 120] {
            let geo = scatter_geo(n);
            assert_tour(&solve(&geo), n);
        }
        assert_tour(&solve(&grid_geo(4, 6)), 24);
    }

    #[test]
    fn order_grid_4x6_beats_naive_travel() {
        let geo = grid_geo(4, 6);
        assert_eq!(geo.strokes.len(), 24);
        let naive: Vec<usize> = (0..24).collect();
        let tour = solve(&geo);
        assert_tour(&tour, 24);

        let t_naive = travel(&geo, &naive);
        let t_solved = travel_tour(&geo, &tour);
        assert!(t_naive > 0.0);
        assert!(
            t_solved <= 0.7 * t_naive,
            "solved travel {t_solved} > 0.7 * naive travel {t_naive} (ratio {})",
            t_solved / t_naive
        );
    }

    #[test]
    fn order_two_calls_are_identical() {
        let geo = grid_geo(4, 6);
        assert_eq!(solve(&geo), solve(&geo));
        let scattered = scatter_geo(60);
        assert_eq!(solve(&scattered), solve(&scattered));
    }

    #[test]
    fn order_travel_is_a_closed_tour() {
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (1.0, 0.0)], 1.0, 0);
        b.polyline(&[(3.0, 0.0), (4.0, 0.0)], 1.0, 0);
        let geo = b.build();

        // hop 0->1 is 2.0, the closing hop 1->0 (end of 1 to start of 0) is 4.0.
        assert!((travel(&geo, &[0, 1]) - 6.0).abs() < 1e-12);
        // Cyclic: reversing the visit sequence keeps the same closed tour cost.
        assert!((travel(&geo, &[1, 0]) - 6.0).abs() < 1e-12);
        // A single stroke pays its end -> start closing edge.
        assert!((travel(&geo, &[0]) - 1.0).abs() < 1e-12);
        assert_eq!(travel(&geo, &[]), 0.0);
    }

    #[test]
    fn order_beats_import_order_on_scattered_sets() {
        for n in [8usize, 25, 60, 150] {
            let geo = scatter_geo(n);
            let identity: Vec<usize> = (0..n).collect();
            let tour = solve(&geo);
            let t_identity = travel(&geo, &identity);
            let t_solved = travel_tour(&geo, &tour);
            assert!(
                t_solved <= t_identity + 1e-9,
                "n={n}: solved {t_solved} worse than import order {t_identity}"
            );
            assert!(
                t_solved < t_identity,
                "n={n}: solved {t_solved} did not improve on import order {t_identity}"
            );
        }
    }

    #[test]
    fn order_nearest_neighbour_breaks_ties_by_lower_index() {
        // Stroke 0 ends at the origin; strokes 1 and 2 start exactly 1.0 away
        // on opposite sides, so the tie must pick index 1.
        let starts = vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [-1.0, 0.0, 0.0]];
        let ends = vec![[0.0, 0.0, 0.0], [5.0, 5.0, 0.0], [-5.0, -5.0, 0.0]];
        let (order, reversed) = nearest_neighbour(&starts, &ends, &[false, false, false]);
        assert_eq!(order, vec![0, 1, 2]);
        assert_eq!(reversed, vec![false, false, false]);
    }

    #[test]
    fn order_solve_is_stable_when_every_hop_ties() {
        // Four coincident zero-length strokes: every order costs 0.0, so the
        // deterministic answer is the index order and no move applies.
        let mut b = GeoBuilder::new();
        for _ in 0..4 {
            b.polyline(&[(1.0, 1.0), (1.0, 1.0)], 1.0, 0);
        }
        let geo = b.build();
        let tour = solve(&geo);
        assert_eq!(tour.order, vec![0, 1, 2, 3]);
        assert_eq!(travel(&geo, &tour.order), 0.0);
    }

    #[test]
    fn order_survives_degenerate_strokes() {
        let mut b = GeoBuilder::new();
        b.stroke(vec![], 1.0, 0); // no points at all
        b.stroke(vec![[0.0, 0.0, 0.0]], 1.0, 0); // single point
        b.polyline(&[(2.0, 0.0), (2.0, 0.0)], 1.0, 0); // zero length
        b.polyline(&[(-1.0, 3.0), (-1.0, 4.0)], 1.0, 0); // normal
        let geo = b.build();

        let tour = solve(&geo);
        assert_tour(&tour, 4);
        let t = travel_tour(&geo, &tour);
        assert!(t.is_finite(), "travel {t}");
        // Out-of-range indices in a caller-supplied order must not panic.
        assert_eq!(travel(&geo, &[0, 99]), 0.0);
        assert!(travel(&geo, &[99, 0]).is_finite());
    }

    #[test]
    fn order_closed_stroke_enters_and_leaves_at_first_point() {
        let mut b = GeoBuilder::new();
        b.stroke_closed(
            vec![[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [2.0, 2.0, 0.0]],
            1.0,
            0,
        );
        b.polyline(&[(5.0, 5.0), (6.0, 5.0)], 1.0, 0);
        let geo = b.build();

        // The closed loop is entered and left at pts[0] = (0,0): hop 0->1 is
        // |(5,5)-(0,0)| = sqrt(50), the closing hop 1->0 is |(0,0)-(6,5)| = sqrt(61).
        assert!((travel(&geo, &[0, 1]) - (50.0f64.sqrt() + 61.0f64.sqrt())).abs() < 1e-12);
        let tour = solve(&geo);
        assert_tour(&tour, 2);
        assert_eq!(
            tour.reversed,
            vec![false, false],
            "closed strokes stay forward"
        );
    }

    /// A comb of long strokes, alternating the direction of the ink: a fixed-direction
    /// tour must jump the length of every stroke; allowing reversal draws them back and
    /// forth with short hops (#38).
    fn comb_geo(n: usize) -> Geo {
        let mut b = GeoBuilder::new();
        for i in 0..n {
            let x = i as f64;
            let y = if i % 2 == 0 { 0.0 } else { 1.0 };
            let dir = if i % 2 == 0 { 1.0 } else { -1.0 };
            // Each stroke is 8 units long, alternating left->right / right->left.
            b.polyline(&[(x, y), (x + 8.0 * dir, y)], 1.0, 0);
        }
        b.build()
    }

    #[test]
    fn issue_38_reversal_shortens_an_alternating_comb() {
        let geo = comb_geo(12);
        let tour = solve(&geo);
        assert_tour(&tour, 12);
        let t = travel_tour(&geo, &tour);
        // Forward-only import order pays an 8-unit jump per stroke pair; with reversal
        // the tour pays only the ~1-unit hop between the comb's teeth.
        let forward: Vec<usize> = (0..12).collect();
        let t_forward = travel(&geo, &forward);
        assert!(
            t < 0.35 * t_forward,
            "reversal-aware tour {t} not much shorter than forward-only {t_forward}"
        );
        assert!(
            tour.reversed.iter().any(|&r| r),
            "the comb needs reversed strokes: {:?}",
            tour.reversed
        );
    }

    #[test]
    fn issue_38_stage_report_is_monotone_and_improves() {
        let geo = scatter_geo(80);
        let r = solve_report(&geo);
        assert!(r.naive > 0.0);
        assert!(r.nearest_neighbour <= r.naive + 1e-9);
        assert!(r.two_opt <= r.nearest_neighbour + 1e-9);
        assert!(r.or_opt <= r.two_opt + 1e-9);
        assert!(r.three_opt <= r.or_opt + 1e-9);
        assert!(r.ils <= r.three_opt + 1e-9);
        // The full solver must beat nearest-neighbour by a clear margin.
        assert!(
            r.ils < 0.8 * r.nearest_neighbour,
            "solver {:.3} vs nn {:.3}",
            r.ils,
            r.nearest_neighbour
        );
        assert!((travel_tour(&geo, &r.tour) - r.ils).abs() < 1e-6);
    }

    #[test]
    fn issue_38_or_opt_and_three_opt_fire_somewhere() {
        // Across a few fixture families, at least one stage beyond 2-opt must improve.
        let mut improved = false;
        for geo in [scatter_geo(60), text_like_geo(40), grid_geo(8, 8)] {
            let r = solve_report(&geo);
            if r.or_opt < r.two_opt - 1e-9 || r.three_opt < r.or_opt - 1e-9 {
                improved = true;
            }
        }
        assert!(improved, "Or-opt/3-opt never improved on 2-opt");
    }

    /// #61 kept honest: ordering a text-sized stroke set (~1200 strokes, 3 per
    /// character) must stay off the quadratic path. Debug-build budget.
    #[test]
    fn issue_61_text_sized_geometry_orders_in_bounded_time() {
        let geo = text_like_geo(400);
        assert_eq!(geo.strokes.len(), 1200);

        let started = std::time::Instant::now();
        let tour = solve(&geo);
        let took = started.elapsed();

        assert_tour(&tour, 1200);
        eprintln!("#61: ordered {} strokes in {took:?}", geo.strokes.len());
        assert!(
            took < std::time::Duration::from_secs(4),
            "ordering {} strokes took {took:?}",
            geo.strokes.len()
        );
        let naive: Vec<usize> = (0..1200).collect();
        assert!(
            travel_tour(&geo, &tour) < 0.65 * travel(&geo, &naive),
            "solver {:.1} vs naive {:.1}",
            travel_tour(&geo, &tour),
            travel(&geo, &naive)
        );
    }

    #[test]
    fn issue_38_closed_loop_never_reversed() {
        let mut b = GeoBuilder::new();
        for i in 0..6 {
            let x = i as f64;
            b.stroke_closed(
                vec![[x, 0.0, 0.0], [x + 0.5, 0.0, 0.0], [x + 0.5, 0.5, 0.0]],
                1.0,
                0,
            );
        }
        let geo = b.build();
        let tour = solve(&geo);
        assert_tour(&tour, 6);
        assert!(tour.reversed.iter().all(|&r| !r));
    }
}
