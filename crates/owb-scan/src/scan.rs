//! The scanner: order -> allocate -> arc-length resample ->
//! transitions -> filter -> Frame.
//!
//! A frame is a closed loop (sample `n-1` links back to sample 0), so `k` strokes
//! need `k` transitions: after every stroke, including the closing one from the
//! last stroke back to the first.
//!
//! Budget arithmetic — `n = p.n` samples, `k` strokes, `g_i` samples on the transition
//! after the `i`-th stroke (issue #38: distance-sized, see [`gaps_for`]):
//!
//! - `net = n - Σ g_i` samples are left for the strokes and split by
//! [`crate::allocate::allocate`] with `min_each = 2`.
//! - Every `g_i` is `max(p.blank_samples, ceil(d_i · net0 / (RETRACE_FACTOR · L)))` —
//!   `ceil(d·fs/v_max)` with `v_max = RETRACE_FACTOR · L·fs/net0` — capped at
//!   `(n - 2k) / k` so the budget can always afford two samples per stroke. With
//!   `n < 2k` the gaps collapse to 0 and `allocate` lowers its own floor: the frame
//!   still has exactly `n` samples, but some strokes then get fewer than two samples
//!   (possibly none) and resample to a single point / contribute nothing.
//! - **Orientation:** the visit order may reverse a stroke (issue #38, behind
//!   [`OrderMode::Solve`]); a reversed stroke is resampled from its last point to its
//!   first. Closed strokes are entered and left at `pts[0]` and are never reversed.
//!
//! Degenerate input never panics: an empty geo yields `n` zero samples, a stroke
//! with no points parks the beam on the origin for its share of the budget, a
//! zero-length stroke repeats its first point.
//!
//! The slew limiter runs over the closed loop ([`crate::filter::slew_limit_closed`]),
//! so the closing step `n-1 -> 0` obeys the same `p.slew_limit` bound as every
//! interior step, closed out of the frame's own slack — the limiter never rescales
//! the frame (issue #43). See that function for the policy when the loop cannot meet
//! the bound at its requested size.
//!
//! Sampling is along the stroke's **XY** arc length (the scanner reads XY only and
//! emits `z = 0`), while the allocation weight uses [`Stroke::length`] (3D) —
//! identical for the 2D geometry the scanner is fed. Both ends of a stroke are
//! included in its block, so a closed stroke closes: its last sample lands on its
//! start and the loop's final arc is drawn (issue #43).
//!
//! The **plan** (visit order, gap, per-stroke counts) is the frame-independent half of a
//! scan: [`scan_plan`] resolves it from the geometry content and the budget params alone,
//! and [`scan_with_plan`] turns one plan into any frame of that cue. [`scan`] builds the
//! plan on every call; a renderer that draws one cue for many frames should build it once
//! and reuse it (issue #50).

use crate::allocate::allocate;
use crate::filter::{prefilter, slew_limit_closed};
use crate::order;
use crate::{Allocation, Blanking, OrderMode, ScanParams};
use owb_core::frame::Frame;
use owb_core::geo::{Geo, Stroke};

/// Samples every stroke is guaranteed when the budget allows it (`min_each`).
const MIN_PER_STROKE: u32 = 2;

/// Emit exactly `p.n` samples: closed loop (sample n-1 links back to 0).
///
/// Builds the plan and emits one frame: `scan_with_plan(geo, p, &scan_plan(geo, p), …)`.
/// A renderer drawing the same cue frame after frame should build the plan once instead —
/// see [`scan_plan`] and [`scan_with_plan`].
pub fn scan(geo: &Geo, p: &ScanParams, index: u64, generation: u32) -> Frame {
    let plan = scan_plan(geo, p);
    scan_with_plan(geo, p, &plan, index, generation)
}

/// Emit exactly `p.n` samples from a plan the caller already has.
///
/// `plan` should come from [`scan_plan`] for *this* geometry and these params; it is used
/// as-is, which is the point — the plan is the frame-independent, expensive half of a scan.
/// A plan that no longer fits `geo`/`p` (another stroke set, an index out of range, counts
/// for another budget) is rebuilt here rather than trusted, so a stale plan costs a rebuild
/// instead of a panic or a malformed frame.
pub fn scan_with_plan(
    geo: &Geo,
    p: &ScanParams,
    plan: &ScanPlan,
    index: u64,
    generation: u32,
) -> Frame {
    // O(k) sanity check, far below the O(points + n) work below; see the doc above.
    let rebuilt;
    let plan = if plan.fits(geo, p) {
        plan
    } else {
        rebuilt = scan_plan(geo, p);
        &rebuilt
    };
    let n = p.n as usize;

    // Path buffer in f64: the filter stages (`slew_limit`, `prefilter`) work in
    // f64, so the single narrowing to `f32` happens once, at the very end.
    let mut xy: Vec<f64> = Vec::with_capacity(2 * n);
    // True on the samples of a stroke-to-stroke transition (the blanks).
    let mut blank = vec![false; n];

    if plan.order.is_empty() {
        // No geometry: a silent frame of `n` zero samples.
        xy.resize(2 * n, 0.0);
    } else {
        let k = plan.order.len();
        for (pos, &si) in plan.order.iter().enumerate() {
            let stroke = &geo.strokes[si];
            let rev = plan.reversed[pos] && order::reversible(stroke);
            let first = xy.len() / 2;
            resample_stroke(stroke, plan.counts[pos], rev, &mut xy);
            let last = xy.len() / 2;

            // The beam leaves from the last emitted sample; a stroke the budget
            // starved of samples contributes no beam position, so the jump
            // starts (and ends) on the stroke's nominal exit point instead (its
            // start when traversed in reverse).
            let from = if last > first {
                (xy[2 * (last - 1)], xy[2 * (last - 1) + 1])
            } else {
                exit_xy(stroke, rev)
            };
            let next_pos = (pos + 1) % k;
            let next = &geo.strokes[plan.order[next_pos]];
            let next_rev = plan.reversed[next_pos] && order::reversible(next);
            push_transition(from, entry_xy(next, next_rev), plan.gaps[pos], &mut xy);
            for flag in &mut blank[last..xy.len() / 2] {
                *flag = true;
            }
        }
    }

    debug_assert_eq!(xy.len(), 2 * n, "frame must hold exactly p.n samples");
    debug_assert_eq!(blank.len(), n);

    let z = match p.blanking {
        Blanking::HardJump => None,
        Blanking::ZBlank => Some(blank.iter().map(|&b| if b { 0.0 } else { 1.0 }).collect()),
    };

    if let Some(max_step) = p.slew_limit {
        // A Frame is a closed loop: bound the closing step as well as the interior
        // ones (issue #15).
        slew_limit_closed(&mut xy, max_step);
    }
    if let Some(cutoff_hz) = p.prefilter_hz {
        prefilter(&mut xy, cutoff_hz, p.fs);
    }

    Frame {
        index,
        n: p.n,
        xy: xy.into_iter().map(|v| v as f32).collect(),
        z,
        generation,
    }
}

/// A resolved scan plan for one `(geometry, params)` pair: what a scan of that cue will
/// emit — the visit order with directions, the per-transition gaps and the per-stroke
/// sample counts.
///
/// It depends only on the geometry **content** and on the four plan inputs `n`,
/// `allocation`, `order` and `blank_samples`. `fs`, `slew_limit`, `prefilter_hz` and
/// `blanking` are applied *after* the plan, so they neither shape it nor invalidate one
/// (issue #50). Build it with [`scan_plan`], emit with [`scan_with_plan`]: one plan, many
/// frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanPlan {
    /// Visit order, indices into `geo.strokes`.
    order: Vec<usize>,
    /// Traversal direction per visit, aligned with `order` (`true` = reversed). Always
    /// `false` for [`OrderMode::Preserve`] and for closed strokes.
    reversed: Vec<bool>,
    /// Samples per transition, aligned with `order`: `gaps[i]` is the transition after
    /// position `i` (to position `(i + 1) % k`).
    gaps: Vec<u32>,
    /// Samples per stroke, aligned with `order` (sums to `p.n - gaps().iter().sum()`).
    counts: Vec<u32>,
}

impl ScanPlan {
    /// Samples per stroke, aligned with [`ScanPlan::order`] (sums to
    /// `p.n - gaps().iter().sum::<u32>()`).
    pub fn counts(&self) -> &[u32] {
        &self.counts
    }

    /// Visit order: indices into the geometry's `strokes`, one entry per stroke.
    pub fn order(&self) -> &[usize] {
        &self.order
    }

    /// Traversal direction per visit, aligned with [`ScanPlan::order`] (`true` = the
    /// stroke is drawn from its last point to its first; issue #38).
    pub fn reversed(&self) -> &[bool] {
        &self.reversed
    }

    /// Samples spent on each stroke-to-stroke transition, aligned with
    /// [`ScanPlan::order`]: `gaps()[i]` is the transition after position `i`.
    pub fn gaps(&self) -> &[u32] {
        &self.gaps
    }

    /// `true` when this plan structurally describes `(geo, p)`: one order entry, one
    /// direction flag and one count per stroke, every index in range, the distance-sized
    /// gaps for this order, and blocks + gaps tiling `p.n` exactly.
    ///
    /// This cannot tell two different stroke sets of the same shape apart (that is the
    /// caller's fingerprint, in `owb-graph`); it exists to keep [`scan_with_plan`] from
    /// indexing out of bounds on a plan it must not trust.
    fn fits(&self, geo: &Geo, p: &ScanParams) -> bool {
        let k = geo.strokes.len();
        if self.order.len() != k
            || self.reversed.len() != k
            || self.gaps.len() != k
            || self.counts.len() != k
        {
            return false;
        }
        if k == 0 {
            // An empty geometry is a frame of zeros: nothing to tile, nothing to check.
            return true;
        }
        if !self.order.iter().all(|&si| si < k) {
            return false;
        }
        let expected = gaps_for(geo, &self.order, &self.reversed, p.n, p.blank_samples);
        self.gaps == expected
            && self.gaps.iter().map(|&g| u64::from(g)).sum::<u64>()
                + self.counts.iter().map(|&c| u64::from(c)).sum::<u64>()
                == u64::from(p.n)
    }
}

/// Resolve the plan for `(geo, p)`: order the strokes, size the transitions, split the
/// remaining budget.
///
/// Deterministic and content-only — the same geometry content and the same `n`,
/// `allocation`, `order` and `blank_samples` give the same plan, whatever `fs`,
/// `slew_limit`, `prefilter_hz` or `blanking` say, and however the geometry was built.
pub fn scan_plan(geo: &Geo, p: &ScanParams) -> ScanPlan {
    let tour = match p.order {
        OrderMode::Solve => order::solve(geo),
        // Trajectories (G-code): the import order already encodes the travel.
        OrderMode::Preserve => order::Tour {
            order: (0..geo.strokes.len()).collect(),
            reversed: vec![false; geo.strokes.len()],
        },
    };

    let gaps = gaps_for(geo, &tour.order, &tour.reversed, p.n, p.blank_samples);
    let gap_total: u64 = gaps.iter().map(|&g| u64::from(g)).sum();
    // `gap_total <= n` by construction, so the subtraction cannot wrap.
    let net = u64::from(p.n) - gap_total;

    let weights: Vec<f64> = tour
        .order
        .iter()
        .map(|&i| weight_of(&geo.strokes[i], p.allocation))
        .collect();

    ScanPlan {
        order: tour.order,
        reversed: tour.reversed,
        gaps,
        counts: allocate(&weights, net as u32, MIN_PER_STROKE),
    }
}

/// How much faster than the nominal ink speed a transition is drawn (issue #38): at
/// `RETRACE_FACTOR` x the ink speed a retrace deposits `1 / RETRACE_FACTOR` of the ink's
/// energy per unit length, so every retrace is uniformly dim relative to the ink.
///
/// This is the one knob behind the `v_max` of `ceil(d·fs/v_max)`: the transition of
/// length `d` gets `ceil(d · fs / v_max)` interior samples with
/// `v_max = RETRACE_FACTOR · L · fs / net0` (`L` = total XY stroke length, `net0` = the
/// budget after every transition's minimum gap), so `fs` cancels and the plan stays
/// independent of the post-plan params. Flip this constant to make retraces
/// brighter/dimmer; a transition is never given fewer than `p.blank_samples` samples.
pub const RETRACE_FACTOR: f64 = 4.0;

/// Samples per transition, one per visit position (aligned with `order`): `gaps[i]` is
/// the transition from the exit of position `i` to the entry of position `(i+1) % k`.
///
/// Each gap is `max(blank_samples, ceil(d · net0 / (RETRACE_FACTOR · L)))`, capped at
/// `(n - 2k) / k` so the budget can always afford `MIN_PER_STROKE` samples per stroke
/// (every gap <= the cap implies `Σ gaps <= k · cap <= n - 2k`). `L` is the total XY
/// stroke length; with `L == 0` (points only) or `net0 == 0` the distance term is 0 and
/// the gap is the floor. When `n < 2k` the cap is 0 and every gap is 0 — `allocate`
/// lowers its own floor and the frame still holds exactly `n` samples.
fn gaps_for(geo: &Geo, order: &[usize], reversed: &[bool], n: u32, blank_samples: u32) -> Vec<u32> {
    let k = order.len();
    if k == 0 {
        return Vec::new();
    }
    let affordable = u64::from(n)
        .saturating_sub(u64::from(MIN_PER_STROKE) * k as u64)
        .checked_div(k as u64)
        .unwrap_or(0);
    let cap = affordable.min(u64::from(u32::MAX)) as u64;
    let min_gap = u64::from(blank_samples);
    let total_len: f64 = geo.strokes.iter().map(xy_length).sum();
    let net0 = u64::from(n).saturating_sub(min_gap * k as u64) as f64;
    let scale = if total_len > 0.0
        && total_len.is_finite()
        && net0 > 0.0
        && RETRACE_FACTOR.is_finite()
        && RETRACE_FACTOR > 0.0
    {
        net0 / (RETRACE_FACTOR * total_len)
    } else {
        0.0
    };

    let mut gaps = Vec::with_capacity(k);
    for pos in 0..k {
        let a = &geo.strokes[order[pos]];
        let b = &geo.strokes[order[(pos + 1) % k]];
        let ra = reversed.get(pos).copied().unwrap_or(false) && order::reversible(a);
        let rb = reversed.get((pos + 1) % k).copied().unwrap_or(false) && order::reversible(b);
        let exit = if ra {
            order::entry_of(a)
        } else {
            order::exit_of(a)
        };
        let entry = if rb {
            order::exit_of(b)
        } else {
            order::entry_of(b)
        };
        let d = xy_dist(exit, entry);
        let sized = if scale > 0.0 && d.is_finite() && d > 0.0 {
            // Cap before the integer cast: a huge jump cannot overflow the u64.
            (d * scale).ceil().min(cap as f64) as u64
        } else {
            0
        };
        let g = sized.max(min_gap).min(cap);
        gaps.push(g as u32);
    }
    gaps
}

/// XY arc length of a stroke as the scanner samples it: the closing segment is included
/// for a closed stroke with more than two points, mirroring [`Stroke::length`] in 2D.
fn xy_length(stroke: &Stroke) -> f64 {
    let mut l = 0.0;
    for w in stroke.pts.windows(2) {
        l += xy_dist(w[0], w[1]);
    }
    if stroke.closed && stroke.pts.len() > 2 {
        l += xy_dist(*stroke.pts.last().unwrap(), stroke.pts[0]);
    }
    l
}

/// Allocation weight of one stroke for the active [`Allocation`] mode.
fn weight_of(stroke: &Stroke, mode: Allocation) -> f64 {
    match mode {
        Allocation::Length => stroke.length(),
        // `weight` is a time weight (`1/feed`): length x weight keeps the real
        // machine timing when a G-code rapid has to be replayed dim.
        Allocation::TimeWeight => stroke.length() * f64::from(stroke.weight),
        Allocation::Uniform => 1.0,
    }
}

/// Beam entry point of a stroke in the XY plane: `pts[0]` when traversed forward, its
/// last point when reversed; the origin for a stroke with no points.
fn entry_xy(stroke: &Stroke, reversed: bool) -> (f64, f64) {
    let p = if reversed && order::reversible(stroke) {
        order::exit_of(stroke)
    } else {
        order::entry_of(stroke)
    };
    (p[0], p[1])
}

/// Beam exit point of a stroke in the XY plane: its last point when traversed forward,
/// its first when reversed; the origin for a stroke with no points. A closed stroke
/// enters and leaves at `pts[0]`.
fn exit_xy(stroke: &Stroke, reversed: bool) -> (f64, f64) {
    let p = if reversed && order::reversible(stroke) {
        order::entry_of(stroke)
    } else {
        order::exit_of(stroke)
    };
    (p[0], p[1])
}

/// Append the `gap` interior samples of the straight jump `from` -> `to`.
///
/// The endpoints are not re-emitted (the stroke samples already carry them), so
/// the beam path reads `..., from, t=1/(g+1), ..., t=g/(g+1), to, ...`: exactly
/// `g` samples per transition, no duplicated point at either end.
fn push_transition(from: (f64, f64), to: (f64, f64), gap: u32, out: &mut Vec<f64>) {
    let span = f64::from(gap) + 1.0;
    for j in 0..gap {
        let t = (f64::from(j) + 1.0) / span;
        out.push(from.0 + (to.0 - from.0) * t);
        out.push(from.1 + (to.1 - from.1) * t);
    }
}

/// Append `count` arc-length samples of `stroke` to `out` (interleaved xy, `z = 0`).
///
/// The samples span the stroke's whole length with both ends included:
/// `s = j/(count-1) * L`. An open stroke therefore hits both of its ends exactly, and
/// a **closed stroke closes**: its last sample lands on its own start, so the loop is
/// traversed inside the block and the final arc — the piece the following transition
/// used to jump over — is drawn (issue #43).
///
/// A closed loop needs at least three samples to close (two points cannot both cover
/// the loop and return to the start). Below that floor — a closed stroke the budget
/// starved to `count == 2` — the two samples split the loop (`s = j/count * L`) rather
/// than collapse onto the start, which would draw nothing at all.
///
/// Sampling used to be `s = j/count * L` for every closed stroke, which left the last
/// sample one step short of the start; the transition then jumped to the *next*
/// stroke's start and the loop's final arc (length `L/count`) was never emitted.
///
/// `reversed` (issue #38) draws an open stroke from its last point to its first; the
/// same `s = j/(count-1) * L` runs over the reversed traversal, so both ends are still
/// hit exactly. A closed stroke is symmetric (entry == exit == `pts[0]`) and ignores
/// `reversed`; a single-point or single-sample stroke lands on its point either way.
fn resample_stroke(stroke: &Stroke, count: u32, reversed: bool, out: &mut Vec<f64>) {
    let count = count as usize;
    if count == 0 {
        return;
    }
    let pts = &stroke.pts;
    if pts.is_empty() {
        // Degenerate stroke (no points): park the beam on the origin for its share
        // of the budget so the frame stays exactly `p.n` samples long.
        for _ in 0..count {
            out.push(0.0);
            out.push(0.0);
        }
        return;
    }
    if pts.len() == 1 || count == 1 {
        // A single point, or a single sample: both land on the stroke's start.
        for _ in 0..count {
            out.push(pts[0][0]);
            out.push(pts[0][1]);
        }
        return;
    }

    // Traversal index k maps to the original point index (reversed open strokes walk
    // pts from the end back to the start; a closed loop always walks forward).
    let m = pts.len();
    let rev = reversed && !stroke.closed;
    let idx = |k: usize| if rev { m - 1 - k } else { k };

    // Arc-length table over the XY polyline. The closing segment is included for
    // closed strokes with more than two points, mirroring `Stroke::length`.
    let mut cum: Vec<f64> = Vec::with_capacity(pts.len() + 1);
    cum.push(0.0);
    for k in 0..pts.len() - 1 {
        let seg = xy_dist(pts[idx(k)], pts[idx(k + 1)]);
        cum.push(cum[cum.len() - 1] + seg);
    }
    if stroke.closed && pts.len() > 2 {
        let seg = xy_dist(pts[pts.len() - 1], pts[0]);
        cum.push(cum[cum.len() - 1] + seg);
    }
    let total = cum[cum.len() - 1];

    // Both ends included: j/(count-1). A closed stroke needs three samples to close
    // (two points cannot cover the loop and return to the start), so a starved
    // closed stroke (count == 2) splits the loop instead of collapsing onto its start.
    let denom = if stroke.closed && count == 2 {
        count as f64
    } else {
        (count - 1) as f64
    };
    // Sample positions increase monotonically, so the segment cursor only ever
    // moves forward: one pass over the polyline for the whole stroke.
    let mut seg = 0usize;
    for j in 0..count {
        let s = (j as f64 / denom) * total;
        let (x, y) = point_at(pts, &cum, s, &mut seg, rev);
        out.push(x);
        out.push(y);
    }
}

/// Point at XY arc length `s` along the traversal of `pts` (forward, or reversed when
/// `rev`), with cumulative lengths `cum`.
///
/// `seg` is a forward-only cursor into the segment list (see [`resample_stroke`]).
/// A zero-length segment has no direction to interpolate, so it yields its start.
fn point_at(pts: &[[f64; 3]], cum: &[f64], s: f64, seg: &mut usize, rev: bool) -> (f64, f64) {
    let m = pts.len();
    let segs = cum.len() - 1; // >= 1: `resample_stroke` handles `m < 2` itself
    while *seg + 1 < segs && cum[*seg + 1] <= s {
        *seg += 1;
    }
    let idx = |k: usize| if rev { m - 1 - k } else { k };
    let a = pts[idx(*seg)];
    // The closing segment runs from the last point back to the first (closed strokes
    // are never reversed, so `idx` is the identity on that path).
    let b = if *seg + 1 == m {
        pts[0]
    } else {
        pts[idx(*seg + 1)]
    };
    let span = cum[*seg + 1] - cum[*seg];
    let t = if span > 0.0 {
        ((s - cum[*seg]) / span).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t)
}

/// Distance between two points in the XY plane (the scanner's output plane).
fn xy_dist(a: [f64; 3], b: [f64; 3]) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    (dx * dx + dy * dy).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seam;
    use owb_core::geo::GeoBuilder;

    fn params(n: u32) -> ScanParams {
        ScanParams::new(n, 96_000.0)
    }

    /// `k` horizontal strokes at increasing y with distinct, deterministic
    /// lengths (1.0, 1.5, 2.0, 2.5, 1.0, ...): stroke index is unambiguous.
    fn spread_geo(k: usize) -> Geo {
        let mut b = GeoBuilder::new();
        for i in 0..k {
            let y = i as f64;
            let len = 1.0 + 0.5 * (i % 5) as f64;
            b.polyline(&[(y, y), (y + len, y)], 1.0, (i % 3) as u16);
        }
        b.build()
    }

    /// Every planned stroke block must start on that stroke's entry point (its first
    /// point, or its last when the plan reverses it), and the blocks + gaps must tile
    /// the frame exactly.
    fn check_block_starts(geo: &Geo, p: &ScanParams, frame: &Frame) {
        let plan = scan_plan(geo, p);
        assert_eq!(frame.n, p.n);
        assert_eq!(plan.counts.len(), plan.gaps.len());
        let mut off = 0usize;
        for (i, &cnt) in plan.counts.iter().enumerate() {
            let cnt = cnt as usize;
            if cnt > 0 {
                let s = &geo.strokes[plan.order[i]];
                let rev = plan.reversed[i] && order::reversible(s);
                let (ex, ey) = entry_xy(s, rev);
                let (x, y) = (
                    f64::from(frame.xy[2 * off]),
                    f64::from(frame.xy[2 * off + 1]),
                );
                assert!(
                    (x - ex).abs() < 1e-9 && (y - ey).abs() < 1e-9,
                    "block {i} (stroke {}) starts at ({x}, {y}), not ({ex}, {ey})",
                    plan.order[i],
                );
            }
            off += cnt + plan.gaps[i] as usize;
        }
        assert_eq!(off, frame.n as usize);
    }

    #[test]
    fn scan_frame_has_exactly_the_budget() {
        for &n in &[0u32, 1, 2, 5, 7, 100, 735, 800, 1600, 100_000] {
            for &(k, blank) in &[(0usize, 0u32), (1, 0), (1, 40), (3, 2), (8, 5), (24, 40)] {
                let geo = spread_geo(k);
                let mut p = params(n);
                p.blank_samples = blank;
                let frame = scan(&geo, &p, 7, 3);

                assert_eq!(frame.n, n, "n={n} k={k} blank={blank}");
                assert_eq!(frame.xy.len(), 2 * n as usize, "n={n} k={k} blank={blank}");
                assert!(
                    frame.xy.iter().all(|v| v.is_finite()),
                    "non-finite sample at n={n} k={k} blank={blank}"
                );
                assert_eq!(frame.index, 7);
                assert_eq!(frame.generation, 3);
            }
        }
    }

    #[test]
    fn scan_stroke_sample_counts_match_allocate() {
        let geo = spread_geo(4);
        let mut p = params(400);
        p.order = OrderMode::Preserve;
        p.blank_samples = 5;

        let plan = scan_plan(&geo, &p);
        assert_eq!(plan.order, vec![0, 1, 2, 3]);
        assert!(plan.gaps.iter().all(|&g| g >= 5), "{:?}", plan.gaps);

        let weights: Vec<f64> = geo.strokes.iter().map(Stroke::length).collect();
        let net = 400u32 - plan.gaps.iter().sum::<u32>();
        assert_eq!(plan.counts, allocate(&weights, net, 2));
        assert_eq!(plan.counts.iter().sum::<u32>(), net);

        // ... and the emitted frame is laid out exactly that way.
        let frame = scan(&geo, &p, 0, 0);
        check_block_starts(&geo, &p, &frame);
    }

    #[test]
    fn scan_allocation_modes_use_the_documented_weights() {
        // Lengths 1, 2, 4 with time weights 1.0, 0.5, 2.0.
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (1.0, 0.0)], 1.0, 0);
        b.polyline(&[(0.0, 1.0), (2.0, 1.0)], 0.5, 0);
        b.polyline(&[(0.0, 2.0), (4.0, 2.0)], 2.0, 0);
        let geo = b.build();

        let mut p = params(200);
        p.order = OrderMode::Preserve;
        p.blank_samples = 4;
        let net = 200 - scan_plan(&geo, &p).gaps.iter().sum::<u32>();

        // Length: proportional to the stroke length.
        p.allocation = Allocation::Length;
        assert_eq!(
            scan_plan(&geo, &p).counts,
            allocate(&[1.0, 2.0, 4.0], net, 2)
        );

        // TimeWeight: length x weight (1x1.0, 2x0.5, 4x2.0).
        p.allocation = Allocation::TimeWeight;
        assert_eq!(
            scan_plan(&geo, &p).counts,
            allocate(&[1.0, 1.0, 8.0], net, 2)
        );

        // Uniform: equal share, whatever the lengths are.
        p.allocation = Allocation::Uniform;
        assert_eq!(
            scan_plan(&geo, &p).counts,
            allocate(&[1.0, 1.0, 1.0], net, 2)
        );
        assert!(scan_plan(&geo, &p).counts.iter().all(|&c| c >= 2));
    }

    #[test]
    fn scan_resamples_arc_length_on_open_strokes() {
        // Single L-shaped stroke (0,0) -> (3,0) -> (3,4), L = 7. The closing jump back
        // to the start is distance-sized (#38), so the stroke's block is `count` samples
        // and the remaining `gap` samples retrace (3,4) -> (0,0); both ends of the
        // stroke are still hit exactly at s = j/(count-1) * 7.
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (3.0, 0.0), (3.0, 4.0)], 1.0, 0);
        let geo = b.build();
        let mut p = params(701);
        p.blank_samples = 0;
        let plan = scan_plan(&geo, &p);
        let count = plan.counts[0] as usize;
        let gap = plan.gaps[0] as usize;
        assert_eq!(count + gap, 701);
        assert!(gap > 0, "the far-end closing jump must be sized");
        let frame = scan(&geo, &p, 0, 0);

        let at = |i: usize| (f64::from(frame.xy[2 * i]), f64::from(frame.xy[2 * i + 1]));
        let near =
            |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6;
        assert_eq!(frame.n, 701);
        assert!(near(at(0), (0.0, 0.0)), "start {:?}", at(0));
        // s = 3 is the corner: j = 3/7 * (count - 1).
        let corner = (3.0 / 7.0 * (count - 1) as f64).round() as usize;
        assert!(near(at(corner), (3.0, 0.0)), "corner {:?}", at(corner));
        // s = 5 is half way up the vertical leg.
        let mid = (5.0 / 7.0 * (count - 1) as f64).round() as usize;
        assert!(near(at(mid), (3.0, 2.0)), "{:?}", at(mid));
        // s = 7 is the far end, included exactly; the stroke block ends there.
        assert!(near(at(count - 1), (3.0, 4.0)), "{:?}", at(count - 1));
    }

    #[test]
    fn issue_38_reversed_stroke_draws_backwards() {
        // Two strokes whose near ends coincide: stroke 0 runs (0,0)->(1,0); stroke 1
        // is written (2,0)->(1,0), so the solver enters it at (1,0) and draws it back
        // to (2,0) (reversed). The emitted block must start at its last point.
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (1.0, 0.0)], 1.0, 0);
        b.polyline(&[(2.0, 0.0), (1.0, 0.0)], 1.0, 0);
        let geo = b.build();
        let mut p = params(201);
        p.blank_samples = 2;
        let plan = scan_plan(&geo, &p);
        assert_eq!(plan.order, vec![0, 1]);
        assert_eq!(plan.reversed, vec![false, true]);

        let frame = scan(&geo, &p, 0, 0);
        check_block_starts(&geo, &p, &frame);
        let c0 = plan.counts[0] as usize;
        let g0 = plan.gaps[0] as usize;
        let c1 = plan.counts[1] as usize;
        let at = |i: usize| (f64::from(frame.xy[2 * i]), f64::from(frame.xy[2 * i + 1]));
        let near =
            |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6;
        // Block 0: (0,0) -> (1,0). Block 1 starts at (1,0) and ends at (2,0).
        assert!(near(at(0), (0.0, 0.0)), "{:?}", at(0));
        assert!(near(at(c0 - 1), (1.0, 0.0)), "{:?}", at(c0 - 1));
        assert!(
            near(at(c0 + g0), (1.0, 0.0)),
            "reversed entry {:?}",
            at(c0 + g0)
        );
        assert!(
            near(at(c0 + g0 + c1 - 1), (2.0, 0.0)),
            "reversed exit {:?}",
            at(c0 + g0 + c1 - 1)
        );
    }

    /// A closed square of side 1: perimeter 4, corners at (0,0), (1,0), (1,1), (0,1).
    fn closed_square() -> Geo {
        let mut b = GeoBuilder::new();
        b.stroke_closed(
            vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
                [0.0, 1.0, 0.0],
            ],
            1.0,
            0,
        );
        b.build()
    }

    #[test]
    fn scan_closed_stroke_closes_the_loop() {
        // Issue #43: a closed stroke spans its whole loop, both ends included, so the
        // loop's final arc is drawn inside the block instead of being jumped over by the
        // transition. 401 samples over L = 4 put s = j/400 * 4: one sample per 0.01.
        let geo = closed_square();
        let mut p = params(401);
        p.blank_samples = 0;
        let frame = scan(&geo, &p, 0, 0);

        let at = |i: usize| (f64::from(frame.xy[2 * i]), f64::from(frame.xy[2 * i + 1]));
        let near =
            |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6;
        assert!(near(at(0), (0.0, 0.0)), "start {:?}", at(0));
        assert!(near(at(100), (1.0, 0.0)), "{:?}", at(100));
        assert!(near(at(200), (1.0, 1.0)), "{:?}", at(200));
        assert!(near(at(300), (0.0, 1.0)), "{:?}", at(300));
        // The last sample lands on the stroke's own start: the loop is closed.
        assert!(near(at(400), (0.0, 0.0)), "closure {:?}", at(400));
        // ... and the block's drawn length is the whole perimeter, not 399/400 of it.
        let drawn: f64 = (1..=400)
            .map(|i| {
                let (a, b) = (at(i - 1), at(i));
                ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
            })
            .sum();
        assert!((drawn - 4.0).abs() < 1e-5, "drawn length {drawn}");
    }

    #[test]
    fn scan_closed_stroke_draws_its_final_arc_at_low_budget() {
        // Five samples on the closed square: s = 0, 1, 2, 3, 4 — the four corners and back
        // to the start, so the whole perimeter is drawn. The old j/count sampling stopped at
        // s = 3.2 and lost the closing edge entirely.
        let geo = closed_square();
        let mut p = params(5);
        p.blank_samples = 0;
        let frame = scan(&geo, &p, 0, 0);

        let at = |i: usize| (f64::from(frame.xy[2 * i]), f64::from(frame.xy[2 * i + 1]));
        let drawn: f64 = (1..5)
            .map(|i| {
                let (a, b) = (at(i - 1), at(i));
                ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
            })
            .sum();
        assert!((drawn - 4.0).abs() < 1e-5, "drawn length {drawn}");
        assert!(
            at(4).0.abs() < 1e-6 && at(4).1.abs() < 1e-6,
            "last sample {:?} is not the start",
            at(4)
        );

        // Starved to two samples a closed stroke cannot both cover the loop and return to
        // the start: the two samples split the loop instead of collapsing onto the start.
        let mut p = params(2);
        p.blank_samples = 0;
        let frame = scan(&geo, &p, 0, 0);
        let (x0, y0) = (f64::from(frame.xy[0]), f64::from(frame.xy[1]));
        let (x1, y1) = (f64::from(frame.xy[2]), f64::from(frame.xy[3]));
        let d = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
        assert!(d > 0.5, "a two-sample closed stroke collapsed (step {d})");
    }

    #[test]
    fn scan_single_closed_circle_has_a_clean_seam() {
        let pts: Vec<[f64; 3]> = (0..64)
            .map(|i| {
                let a = std::f64::consts::TAU * i as f64 / 64.0;
                [a.cos(), a.sin(), 0.0]
            })
            .collect();
        let mut b = GeoBuilder::new();
        b.stroke_closed(pts, 1.0, 0);
        let geo = b.build();

        for &blank in &[2u32, 8] {
            let mut p = params(1600);
            p.blank_samples = blank;
            let frame = scan(&geo, &p, 0, 0);
            let report = seam::probe(&frame);
            assert!(report.ok, "blank={blank}: {report:?}");
            assert!(
                report.ratio <= 1.5,
                "blank={blank}: seam ratio {} above 1.5",
                report.ratio
            );
        }
    }

    #[test]
    fn scan_zblank_marks_exactly_the_transition_samples() {
        let geo = spread_geo(5);
        let mut p = params(600);
        p.blank_samples = 7;
        p.blanking = Blanking::ZBlank;
        let plan = scan_plan(&geo, &p);
        assert!(plan.gaps.iter().all(|&g| g >= 7), "{:?}", plan.gaps);
        let total_gap: usize = plan.gaps.iter().map(|&g| g as usize).sum();
        let z = scan(&geo, &p, 0, 0).z.expect("ZBlank emits a Z channel");
        assert_eq!(z.len(), 600);
        assert!(z.iter().all(|&v| v == 0.0 || v == 1.0));
        assert_eq!(z.iter().filter(|&&v| v == 0.0).count(), total_gap);

        // HardJump: same path, no Z channel at all (a dim retrace instead).
        p.blanking = Blanking::HardJump;
        assert!(scan(&geo, &p, 0, 0).z.is_none());

        // A blank larger than the budget is lowered to the affordable cap for every
        // transition; the gap count follows it.
        p.blanking = Blanking::ZBlank;
        p.blank_samples = 1000;
        let plan = scan_plan(&geo, &p);
        let cap = (600u32 - 2 * 5) / 5;
        assert!(plan.gaps.iter().all(|&g| g == cap), "{:?}", plan.gaps);
        let z = scan(&geo, &p, 0, 0).z.expect("ZBlank emits a Z channel");
        assert_eq!(z.iter().filter(|&&v| v == 0.0).count(), 5 * cap as usize);
    }

    #[test]
    fn scan_two_calls_are_identical() {
        let geo = spread_geo(9);
        let mut p = params(1600);
        p.blanking = Blanking::ZBlank;
        p.blank_samples = 3;
        p.slew_limit = Some(0.05);
        p.prefilter_hz = Some(20_000.0);

        let a = scan(&geo, &p, 12, 4);
        let b = scan(&geo, &p, 12, 4);
        assert_eq!(a, b);
        // Same bytes from an independently built copy of the geometry too.
        assert_eq!(a, scan(&spread_geo(9), &p, 12, 4));
    }

    #[test]
    fn scan_empty_geo_is_a_silent_frame() {
        let geo = Geo::new();
        for &n in &[0u32, 1, 64, 1600] {
            let p = params(n);
            let frame = scan(&geo, &p, 3, 0);
            assert_eq!(frame.n, n);
            assert_eq!(frame.xy.len(), 2 * n as usize);
            assert!(frame.xy.iter().all(|&v| v == 0.0), "n={n}");
            assert!(frame.z.is_none());
        }
        // ZBlank on an empty geo has no transitions to blank, so z stays all-on.
        let mut p = params(16);
        p.blanking = Blanking::ZBlank;
        assert_eq!(scan(&geo, &p, 0, 0).z.unwrap(), vec![1.0f32; 16]);
    }

    #[test]
    fn scan_preserve_keeps_import_order() {
        // Stroke 0 at x=0, stroke 1 far away at x=10, stroke 2 at x=1: the solver
        // visits 0, 2, 1; Preserve must keep 0, 1, 2.
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (0.5, 0.0)], 1.0, 0);
        b.polyline(&[(10.0, 5.0), (10.5, 5.0)], 1.0, 0);
        b.polyline(&[(1.0, 2.0), (1.5, 2.0)], 1.0, 0);
        let geo = b.build();

        let mut p = params(300);
        p.blank_samples = 2;
        p.order = OrderMode::Preserve;
        let preserve = scan_plan(&geo, &p);
        assert_eq!(preserve.order, vec![0, 1, 2]);
        let frame = scan(&geo, &p, 0, 0);
        check_block_starts(&geo, &p, &frame);

        p.order = OrderMode::Solve;
        let solved = scan_plan(&geo, &p);
        assert_eq!(solved.order, vec![0, 2, 1]);
        assert_ne!(preserve.order, solved.order);
        let solved_frame = scan(&geo, &p, 0, 0);
        check_block_starts(&geo, &p, &solved_frame);
        assert_ne!(frame.xy, solved_frame.xy);
    }

    #[test]
    fn scan_shrinks_gaps_when_the_budget_is_small() {
        let geo = spread_geo(4);

        // A blank larger than the whole budget: every gap is lowered to the affordable
        // cap so every stroke still gets its two samples.
        let mut p = params(64);
        p.blank_samples = 1000;
        let shrunk = scan_plan(&geo, &p);
        let cap = (64 - 8) / 4;
        assert!(shrunk.gaps.iter().all(|&g| g == cap), "{:?}", shrunk.gaps);
        assert!(shrunk.counts.iter().all(|&c| c >= 2), "{:?}", shrunk.counts);
        assert_eq!(
            shrunk.counts.iter().sum::<u32>() + shrunk.gaps.iter().sum::<u32>(),
            64
        );

        // Budget below 2 samples per stroke: gaps collapse to 0, `allocate` lowers
        // its floor, and the frame is still exactly `p.n` samples.
        let mut p = params(5);
        p.blank_samples = 1000;
        let frame = scan(&geo, &p, 0, 0);
        let tiny = scan_plan(&geo, &p);
        assert!(tiny.gaps.iter().all(|&g| g == 0), "{:?}", tiny.gaps);
        assert_eq!(tiny.counts.iter().sum::<u32>(), 5);
        assert_eq!(frame.n, 5);
        assert_eq!(frame.xy.len(), 10);

        // A zero floor no longer forces zero gaps: they are still sized by distance
        // (#38) and still tile the budget with the stroke counts.
        let mut p = params(400);
        p.blank_samples = 0;
        let flat = scan_plan(&geo, &p);
        assert!(flat.gaps.iter().any(|&g| g > 0), "{:?}", flat.gaps);
        assert_eq!(
            flat.counts.iter().sum::<u32>() + flat.gaps.iter().sum::<u32>(),
            400
        );
    }

    #[test]
    fn issue_38_gaps_are_sized_by_jump_distance() {
        // Three 10-unit strokes at 0 / 10.1 / 30: transitions 0->1 jump 0.1, 1->2 jump
        // 9.9, 2->0 (closing) jump 40. Total stroke length L = 30 sets the nominal ink
        // step, so the 9.9 jump gets far more samples than the 0.1 one, the 40 jump hits
        // the affordable cap, and there is a floor of `blank_samples` below the rule.
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (10.0, 0.0)], 1.0, 0);
        b.polyline(&[(10.1, 0.0), (20.1, 0.0)], 1.0, 0);
        b.polyline(&[(30.0, 0.0), (40.0, 0.0)], 1.0, 0);
        let geo = b.build();
        let mut p = params(1000);
        p.order = OrderMode::Preserve;
        p.blank_samples = 2;
        let plan = scan_plan(&geo, &p);
        assert_eq!(plan.order, vec![0, 1, 2]);
        let g = &plan.gaps;
        let cap = (1000u32 - 6) / 3;
        assert_eq!(g.len(), 3);
        assert!(g.iter().all(|&v| v >= 2), "floor {g:?}");
        assert_eq!(g[0], 2, "the 0.1 jump is below the floor: {g:?}");
        assert!(g[1] > g[0] * 5, "long jump {} vs short {}", g[1], g[0]);
        // The 40-unit closing jump is capped at the affordable per-gap budget.
        assert_eq!(g[2], cap, "{g:?}");
        assert_eq!(
            plan.counts.iter().sum::<u32>() + g.iter().sum::<u32>(),
            1000
        );
        // The size rule itself: max(blank, ceil(d * net0 / (F * L))).
        let total_len = 30.0f64;
        let net0 = 1000.0 - 2.0 * 3.0;
        let scale = net0 / (RETRACE_FACTOR * total_len);
        let d01 = xy_dist([20.1, 0.0, 0.0], [30.0, 0.0, 0.0]);
        assert_eq!(g[1], ((d01 * scale).ceil() as u32).max(2));
    }

    #[test]
    fn issue_38_gap_floor_is_blank_samples_for_zero_distance() {
        // A single closed square: the loop is entered and left at its first point, so
        // the closing transition distance is 0 and the gap is the blanket floor.
        let geo = closed_square();
        let mut p = params(400);
        p.order = OrderMode::Preserve;
        p.blank_samples = 6;
        let plan = scan_plan(&geo, &p);
        assert_eq!(plan.gaps, vec![6]);
    }

    #[test]
    fn scan_survives_degenerate_strokes() {
        let mut b = GeoBuilder::new();
        b.stroke(vec![], 1.0, 0); // no points at all
        b.stroke(vec![[0.0, 0.0, 0.0]], 1.0, 0); // single point
        b.polyline(&[(2.0, 0.0), (2.0, 0.0)], 1.0, 0); // zero length
        b.polyline(&[(-1.0, 3.0), (-1.0, 4.0)], 1.0, 0); // normal
        b.stroke_closed(vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]], 1.0, 0); // closed, 2 pts
        let geo = b.build();

        for &n in &[0u32, 1, 3, 9, 1600] {
            let p = params(n);
            let frame = scan(&geo, &p, 0, 0);
            assert_eq!(frame.n, n);
            assert_eq!(frame.xy.len(), 2 * n as usize, "n={n}");
            assert!(frame.xy.iter().all(|v| v.is_finite()), "n={n}");
        }
        assert!(scan(&geo, &params(0), 0, 0).xy.is_empty());
    }

    #[test]
    fn scan_applies_the_slew_limit_and_the_prefilter() {
        // Two short strokes far apart, a hard slew limit and a few blank samples:
        // every step in the emitted frame must respect the limit (f32 storage
        // costs the last fraction of an ulp, hence the tiny tolerance).
        let mut b = GeoBuilder::new();
        b.polyline(&[(0.0, 0.0), (0.1, 0.0)], 1.0, 0);
        b.polyline(&[(5.0, 5.0), (5.1, 5.0)], 1.0, 0);
        let geo = b.build();

        let mut p = params(400);
        p.order = OrderMode::Preserve;
        p.blank_samples = 4;
        p.slew_limit = Some(0.01);
        let frame = scan(&geo, &p, 0, 0);
        assert_eq!(frame.n, 400);
        let mut worst = 0.0f64;
        for i in 1..frame.n as usize {
            let dx = f64::from(frame.xy[2 * i]) - f64::from(frame.xy[2 * i - 2]);
            let dy = f64::from(frame.xy[2 * i + 1]) - f64::from(frame.xy[2 * i - 1]);
            worst = worst.max((dx * dx + dy * dy).sqrt());
        }
        assert!(worst <= 0.01 + 1e-6, "worst step {worst} above the limit");

        // Prefilter: same budget, finite output, length untouched.
        let mut p = params(400);
        p.prefilter_hz = Some(20_000.0);
        let frame = scan(&geo, &p, 0, 0);
        assert_eq!(frame.n, 400);
        assert_eq!(frame.xy.len(), 800);
        assert!(frame.xy.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn issue_43_slew_limit_keeps_the_figure_and_reports_the_seam() {
        // #43, superseding the whole-frame rescale #15 used: one stroke spanning the frame
        // with no blanking leaves `n-1 -> 0` as the only un-blanked link, and at this bound
        // the loop cannot close at the frame's size — the open pass has already spent the
        // cap on all 99 interior steps. The limiter bounds the interior, leaves the frame's
        // geometry exactly as that pass produced it (span 0.099, never rescaled to a dot)
        // and leaves the residual seam for `seam_jump` / `seam::probe` to report.
        let mut b = GeoBuilder::new();
        b.stroke(vec![[-0.5, 0.0, 0.0], [0.5, 0.0, 0.0]], 1.0, 0);
        let geo = b.build();
        let mut p = params(100);
        p.order = OrderMode::Preserve;
        p.blank_samples = 0;
        p.slew_limit = Some(0.001);
        let limit = 0.001f64;
        let frame = crate::scan_frame(&geo, &p, 0, 0);

        assert_eq!(frame.n, 100);
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        let mut worst_interior = 0.0f64;
        for i in 0..frame.n as usize {
            let x = f64::from(frame.xy[2 * i]);
            lo = lo.min(x);
            hi = hi.max(x);
            if i > 0 {
                let dx = x - f64::from(frame.xy[2 * i - 2]);
                let dy = f64::from(frame.xy[2 * i + 1]) - f64::from(frame.xy[2 * i - 1]);
                worst_interior = worst_interior.max((dx * dx + dy * dy).sqrt());
            }
        }
        // Interior steps obey the cap (f32 storage costs the last fraction of an ulp) ...
        assert!(
            worst_interior <= limit + 1e-6,
            "worst interior step {worst_interior} above {limit}"
        );
        // ... and the figure keeps its size. Since #38 the closing 1.0 jump is sized at
        // 25 samples, leaving 75 stroke samples: the slew pass spends 97 steps at the
        // cap (creeping right, then one step back), span 0.097. A whole-frame rescale to
        // close the residual seam would have collapsed this to 0.001.
        let span = hi - lo;
        assert!(
            (span - 0.097).abs() < 1e-5,
            "frame span {span}: the limiter rescaled the figure"
        );
        // The residual seam is left standing rather than paid for out of the figure.
        assert!(
            frame.seam_jump() > limit,
            "seam {} — this fixture cannot close at the frame's size",
            frame.seam_jump()
        );
        assert!(
            (frame.seam_jump() - 0.095).abs() < 1e-5,
            "{}",
            frame.seam_jump()
        );
    }

    // ------------------------------------------------------- scan_plan / #50

    /// The plan is the whole frame-independent half of the scan: a frame emitted from a
    /// prebuilt plan must be the same bytes as one that built its own.
    #[test]
    fn scan_with_plan_matches_scan_byte_for_byte() {
        let empty = Geo::new();
        let mut one = GeoBuilder::new();
        one.polyline(&[(0.0, 0.0), (1.0, 0.5)], 1.0, 0);
        let one = one.build();
        let many = spread_geo(24);

        for (name, geo) in [("empty", &empty), ("single", &one), ("many", &many)] {
            for &n in &[0u32, 1, 5, 64, 735, 1600] {
                for &order in &[OrderMode::Solve, OrderMode::Preserve] {
                    for &allocation in &[
                        Allocation::Length,
                        Allocation::TimeWeight,
                        Allocation::Uniform,
                    ] {
                        for &(blank, blanking) in &[
                            (0u32, Blanking::HardJump),
                            (2, Blanking::ZBlank),
                            (1000, Blanking::HardJump),
                        ] {
                            let mut p = params(n);
                            p.order = order;
                            p.allocation = allocation;
                            p.blank_samples = blank;
                            p.blanking = blanking;

                            let plan = scan_plan(geo, &p);
                            let planned = scan_with_plan(geo, &p, &plan, 9, 2);
                            let direct = scan(geo, &p, 9, 2);
                            assert_eq!(
                                planned, direct,
                                "{name} n={n} {order:?} {allocation:?} blank={blank} {blanking:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// `fs`, `slew_limit`, `prefilter_hz` and `blanking` run *after* the plan: they cannot
    /// change it, and a plan built under one set of them stays valid for another.
    #[test]
    fn scan_plan_ignores_the_post_plan_params() {
        let geo = spread_geo(5);
        let mut base = params(800);
        base.blank_samples = 3;
        let plan = scan_plan(&geo, &base);

        let mut other = base.clone();
        other.fs = 48_000.0;
        other.slew_limit = Some(0.02);
        other.prefilter_hz = Some(10_000.0);
        other.blanking = Blanking::ZBlank;
        assert_eq!(
            scan_plan(&geo, &other),
            plan,
            "fs/slew_limit/prefilter_hz/blanking must not shape the plan"
        );

        // ... and the one plan serves both: the post-plan stages differ, the layout does not.
        let quiet = scan_with_plan(&geo, &base, &plan, 0, 0);
        let shaped = scan_with_plan(&geo, &other, &plan, 0, 0);
        assert!(quiet.z.is_none(), "HardJump has no Z channel");
        assert!(shaped.z.is_some(), "ZBlank has one");
        assert_eq!(
            shaped,
            scan(&geo, &other, 0, 0),
            "the plan built under other post-plan params still emits the right frame"
        );
    }

    #[test]
    fn scan_plan_is_deterministic_and_describes_the_frame() {
        let geo = spread_geo(6);
        let mut p = params(500);
        p.blank_samples = 5;

        // Same input, same plan — twice, and from an independently built copy.
        let plan = scan_plan(&geo, &p);
        assert_eq!(scan_plan(&geo, &p), plan);
        assert_eq!(scan_plan(&spread_geo(6), &p), plan);

        // The accessors are the layout the frame was emitted with: block starts and tiling.
        let frame = scan_with_plan(&geo, &p, &plan, 3, 1);
        assert_eq!(frame.n, p.n);
        assert_eq!(frame.index, 3);
        assert_eq!(frame.generation, 1);
        assert_eq!(plan.counts().len(), geo.strokes.len());
        assert_eq!(plan.order().len(), geo.strokes.len());
        assert_eq!(plan.reversed().len(), geo.strokes.len());
        assert_eq!(
            plan.counts().iter().sum::<u32>() + plan.gaps().iter().sum::<u32>(),
            p.n
        );

        let mut off = 0usize;
        for (i, &cnt) in plan.counts().iter().enumerate() {
            if cnt > 0 {
                let s = &geo.strokes[plan.order()[i]];
                let rev = plan.reversed()[i] && order::reversible(s);
                let (ex, ey) = entry_xy(s, rev);
                let (x, y) = (
                    f64::from(frame.xy[2 * off]),
                    f64::from(frame.xy[2 * off + 1]),
                );
                assert!(
                    (x - ex).abs() < 1e-9 && (y - ey).abs() < 1e-9,
                    "block {i} (stroke {}) starts at ({x}, {y}), not ({ex}, {ey})",
                    plan.order()[i],
                );
            }
            off += cnt as usize + plan.gaps()[i] as usize;
        }
        assert_eq!(off, frame.n as usize);
    }

    /// A plan that no longer fits the geometry or the budget is rebuilt, not trusted:
    /// no out-of-bounds index, no malformed frame.
    #[test]
    fn scan_with_plan_rebuilds_a_stale_plan_instead_of_panicking() {
        let geo = spread_geo(4);
        let mut small = params(64);
        small.blank_samples = 1000;

        // Plan for a budget of 1600 samples, frame of 64.
        let big = scan_plan(&geo, &params(1600));
        assert_eq!(
            scan_with_plan(&geo, &small, &big, 0, 0),
            scan(&geo, &small, 0, 0)
        );

        // Plan built for 9 strokes, frame of 4 (indices past the end).
        let wide = scan_plan(&spread_geo(9), &small);
        assert_eq!(
            scan_with_plan(&geo, &small, &wide, 0, 0),
            scan(&geo, &small, 0, 0)
        );

        // Plan built for another gap.
        let mut other_gap = small.clone();
        other_gap.blank_samples = 0;
        let gap_plan = scan_plan(&geo, &other_gap);
        assert_eq!(
            scan_with_plan(&geo, &small, &gap_plan, 0, 0),
            scan(&geo, &small, 0, 0)
        );

        // The empty frame is the one plan that has nothing to tile: still reused as-is.
        let empty = Geo::new();
        assert_eq!(
            scan_with_plan(&empty, &params(16), &scan_plan(&empty, &params(16)), 0, 0),
            scan(&empty, &params(16), 0, 0)
        );
    }
}
